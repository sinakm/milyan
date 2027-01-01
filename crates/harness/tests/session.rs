//! The session loop, driven by a scripted model and the real local sandbox.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use serde_json::json;
use tempfile::TempDir;

use common::ctx;
use milyan::Error;
use milyan::context::store::InMemoryContextStore;
use milyan::engine::session::{Approver, NoApprover, Observer, RunOutcome, Session, Silent, Stop};
use milyan::engine::{
    CallContext, ContentBlock, Role, SessionId, StopReason, TenantId, ToolCall, ToolResult, Usage,
};
use milyan::guardrails::pipeline::Pipeline;
use milyan::guardrails::policy::Policy;
use milyan::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};
use milyan::providers::limiter::{LimiterConfig, RateLimiter};
use milyan::providers::pricing::PriceTable;
use milyan::providers::{ModelEvent, ModelProvider, ModelRequest, ModelStream};
use milyan::sandbox::local::LocalDriver;
use milyan::sandbox::{Sandbox, SandboxDriver, SandboxSpec};
use milyan::telemetry::tracer::NoopTracer;
use milyan::tools::builtin::BuiltinTools;
use milyan::tools::end::EndTools;
use milyan::tools::router::ToolRouter;

const USAGE: Usage = Usage {
    input_tokens: 100,
    cached_input_tokens: 0,
    cache_write_input_tokens: 0,
    output_tokens: 10,
};

/// A model that plays back fixed replies, one per call, and records every
/// request it was sent.
#[derive(Default)]
struct Scripted {
    replies: Mutex<VecDeque<Vec<ModelEvent>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Scripted {
    fn new(replies: Vec<Vec<ModelEvent>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::default(),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("lock").clone()
    }
}

#[async_trait]
impl ModelProvider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, request: ModelRequest) -> milyan::Result<ModelStream> {
        self.requests.lock().expect("lock").push(request);
        let reply = self
            .replies
            .lock()
            .expect("lock")
            .pop_front()
            .ok_or_else(|| Error::Model("the script has no more replies".into()))?;
        Ok(Box::pin(stream::iter(reply.into_iter().map(Ok))))
    }
}

/// A reply that says something and ends the turn.
fn says(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: USAGE,
        },
    ]
}

/// A reply that asks for one tool call.
fn asks(id: &str, name: &str, input: serde_json::Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            input,
        }),
        ModelEvent::Done {
            stop_reason: StopReason::ToolUse,
            usage: USAGE,
        },
    ]
}

/// A check with a fixed verdict for events that contain a given word.
struct Fixed {
    hook: HookPoint,
    word: &'static str,
    verdict: Verdict,
}

#[async_trait]
impl Guardrail for Fixed {
    fn name(&self) -> &str {
        "fixed"
    }

    fn hook(&self) -> HookPoint {
        self.hook
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        let text = match event {
            GuardEvent::Input(text) | GuardEvent::Output(text) => text.to_string(),
            GuardEvent::ToolCall(call) => call.input.to_string(),
            GuardEvent::ToolResult { result, .. } => result.content.clone(),
            GuardEvent::ModelCall(request) => request.model.clone(),
        };
        if text.contains(self.word) {
            self.verdict.clone()
        } else {
            Verdict::Allow
        }
    }
}

/// Records what the observer is told.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Observer for Recorder {
    fn text(&self, delta: &str) {
        self.0.lock().expect("lock").push(format!("text {delta}"));
    }
    fn tool_started(&self, call: &ToolCall) {
        self.0
            .lock()
            .expect("lock")
            .push(format!("start {}", call.name));
    }
    fn tool_finished(&self, call: &ToolCall, result: &ToolResult) {
        self.0
            .lock()
            .expect("lock")
            .push(format!("finish {} error={}", call.name, result.is_error));
    }
    fn guardrail(&self, check: &str, _verdict: &Verdict) {
        self.0
            .lock()
            .expect("lock")
            .push(format!("guardrail {check}"));
    }
}

struct Setup {
    model: Arc<Scripted>,
    session: Session,
    dir: TempDir,
}

async fn setup(replies: Vec<Vec<ModelEvent>>, guardrails: Pipeline) -> Setup {
    let dir = TempDir::new().expect("temp dir");
    let spec = SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        image: "none".into(),
    };
    let sandbox: Arc<dyn Sandbox> = Arc::from(
        LocalDriver::new(dir.path())
            .create(&spec)
            .await
            .expect("creates"),
    );
    let model = Scripted::new(replies);
    let session = Session {
        ctx: ctx(),
        model: "test-model".into(),
        system: Some("system prompt".into()),
        provider: model.clone(),
        limiter: RateLimiter::new(LimiterConfig::default()),
        tools: ToolRouter::new(vec![Arc::new(BuiltinTools::new(sandbox))]),
        context: Arc::new(InMemoryContextStore::new()),
        context_limits: None,
        tokens: milyan::context::budget::TokenCounter::new(),
        subagents: None,
        workspaces: None,
        guardrails,
        telemetry: Arc::new(NoopTracer::new()),
        prices: PriceTable::new(),
        observer: Arc::new(Silent),
        approver: Arc::new(NoApprover),
        max_steps: 10,
        max_wall_time: None,
        labels: Vec::new(),
        end_tools: None,
        max_output_tokens: None,
    };
    Setup {
        model,
        session,
        dir,
    }
}

const DEVELOPMENT: &str = include_str!("../policies/development.yaml");

/// The shipped checks under the policy in `yaml`.
fn shipped(yaml: &str) -> Pipeline {
    Pipeline::from_policy(
        &Policy::from_yaml(yaml).expect("parses"),
        &PriceTable::new(),
    )
}

/// Answers every request for approval the same way and keeps what it was
/// asked.
struct Answers {
    answer: bool,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Approver for Answers {
    async fn approve(&self, check: &str, prompt: &str) -> bool {
        self.asked
            .lock()
            .expect("lock")
            .push(format!("{check}: {prompt}"));
        self.answer
    }
}

fn only(check: Fixed) -> Pipeline {
    Pipeline::new(vec![Arc::new(check)])
}

/// The tool results in the last message of a request.
fn results_sent(request: &ModelRequest) -> Vec<&ToolResult> {
    let last = request.messages.last().expect("has messages");
    assert_eq!(last.role, Role::User);
    last.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn model_edits_a_file_then_answers() {
    let replies = vec![
        asks(
            "call-1",
            "edit",
            json!({"path": "hello.txt", "old_text": "", "new_text": "hi\n"}),
        ),
        asks("call-2", "shell", json!({"command": "cat hello.txt"})),
        says("Created hello.txt."),
    ];
    // The shipped checks, under a policy that allows every tool, run at
    // every hook point.
    let Setup {
        model,
        session,
        dir,
    } = setup(replies, shipped(DEVELOPMENT)).await;

    let outcome = session.run("create hello.txt").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.final_text, "Created hello.txt.");
    assert_eq!(outcome.steps, 3);
    assert_eq!(outcome.metrics.model_calls, 3);
    assert_eq!(outcome.metrics.tool_calls, 2);
    assert_eq!(outcome.metrics.tool_errors, 0);
    assert_eq!(outcome.metrics.usage.input_tokens, 300);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).expect("file exists"),
        "hi\n"
    );

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    // Every request carries the system prompt, the model id and the tools.
    assert_eq!(requests[0].system.as_deref(), Some("system prompt"));
    assert_eq!(requests[0].model, "test-model");
    assert_eq!(requests[0].tools.len(), 4);
    // The history grows by two messages a step: the reply and its results.
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(requests[2].messages.len(), 5);
    let first = results_sent(&requests[1]);
    assert_eq!(
        (first[0].call_id.as_str(), first[0].content.as_str()),
        ("call-1", "created hello.txt")
    );
    let second = results_sent(&requests[2]);
    assert_eq!(second[0].content, "exit code: 0\n--- stdout ---\nhi");
}

#[tokio::test]
async fn failed_tool_call_goes_back_to_the_model() {
    let replies = vec![
        asks("call-1", "read", json!({"path": "missing.txt"})),
        says("The file does not exist."),
    ];
    let Setup { model, session, .. } = setup(replies, Pipeline::new(vec![])).await;

    let outcome = session.run("read missing.txt").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.metrics.tool_errors, 1);
    let results = model.requests()[1].clone();
    let results = results_sent(&results);
    assert!(results[0].is_error);
    assert!(results[0].content.contains("cannot read missing.txt"));
}

#[tokio::test]
async fn two_tool_calls_in_one_reply_both_run_in_order() {
    let mut reply = asks(
        "call-1",
        "edit",
        json!({"path": "a.txt", "old_text": "", "new_text": "a"}),
    );
    reply.insert(
        1,
        ModelEvent::ToolCall(ToolCall {
            id: "call-2".into(),
            name: "read".into(),
            input: json!({"path": "a.txt"}),
        }),
    );
    let Setup { model, session, .. } = setup(vec![reply, says("ok")], Pipeline::new(vec![])).await;

    session.run("write then read").await.expect("runs");

    let request = model.requests()[1].clone();
    let results = results_sent(&request);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].call_id, "call-1");
    // The read saw the file the edit before it created.
    assert_eq!(
        (results[1].call_id.as_str(), results[1].content.as_str()),
        ("call-2", "a")
    );
}

#[tokio::test]
async fn reply_goes_into_the_history_in_the_order_it_arrived() {
    let thinking = json!({"type": "thinking", "thinking": "Read first.", "signature": "sig"});
    let reply = vec![
        ModelEvent::Opaque(thinking.clone()),
        ModelEvent::TextDelta("Read".into()),
        ModelEvent::TextDelta("ing.".into()),
        ModelEvent::ToolCall(ToolCall {
            id: "call-1".into(),
            name: "read".into(),
            input: json!({"path": "missing.txt"}),
        }),
        ModelEvent::Done {
            stop_reason: StopReason::ToolUse,
            usage: USAGE,
        },
    ];
    let Setup { model, session, .. } = setup(vec![reply, says("ok")], Pipeline::new(vec![])).await;

    session.run("read it").await.expect("runs");

    let request = model.requests()[1].clone();
    let assistant = &request.messages[1];
    assert_eq!(assistant.role, Role::Assistant);
    assert_eq!(assistant.content.len(), 3);
    assert_eq!(assistant.content[0], ContentBlock::Opaque(thinking));
    // The two pieces of text are one block again.
    assert_eq!(assistant.content[1], ContentBlock::Text("Reading.".into()));
    assert!(matches!(&assistant.content[2], ContentBlock::ToolCall(call) if call.id == "call-1"));
}

#[tokio::test]
async fn time_held_back_by_the_rate_limit_is_counted_apart_from_model_time() {
    let Setup {
        mut session,
        dir: _dir,
        ..
    } = setup(
        vec![
            asks("call-1", "shell", json!({"command": "true"})),
            says("done"),
        ],
        Pipeline::new(vec![]),
    )
    .await;
    // One call per 300 ms: the second model call has to wait for the first
    // to leave the window.
    let window = Duration::from_millis(300);
    session.limiter = RateLimiter::with_window(
        LimiterConfig {
            requests_per_minute: Some(1),
            ..LimiterConfig::default()
        },
        window,
    );

    let started = std::time::Instant::now();
    let outcome = session.run("go").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.metrics.model_calls, 2);
    assert!(started.elapsed() >= window);
    let waited = outcome.metrics.rate_limit_wait;
    assert!(waited > Duration::from_millis(100), "{waited:?}");
    // The scripted model answers at once: the wait is not model time.
    assert!(outcome.metrics.model_time < Duration::from_millis(100));
}

#[tokio::test]
async fn step_limit_ends_a_model_that_never_stops() {
    let replies = (0..5)
        .map(|n| asks(&format!("call-{n}"), "shell", json!({"command": "true"})))
        .collect();
    let Setup {
        model, mut session, ..
    } = setup(replies, Pipeline::new(vec![])).await;
    session.max_steps = 3;

    let outcome = session.run("loop forever").await.expect("runs");

    assert_eq!(outcome.stop, Stop::StepLimit);
    assert_eq!(outcome.steps, 3);
    assert_eq!(model.requests().len(), 3);
}

#[tokio::test]
async fn time_limit_ends_a_session_in_the_middle_of_a_step() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "sleep 20"})),
        says("Done."),
    ];
    // `_dir` keeps the workspace alive while the session runs.
    let Setup {
        model,
        mut session,
        dir: _dir,
    } = setup(replies, Pipeline::new(vec![])).await;
    session.max_wall_time = Some(std::time::Duration::from_millis(300));

    let started = std::time::Instant::now();
    let outcome = session.run("wait a long time").await.expect("runs");

    assert_eq!(
        outcome.stop,
        Stop::TimeLimit,
        "{:?}",
        model
            .requests()
            .last()
            .map(|request| request.messages.clone())
    );
    assert_eq!(outcome.stop.label(), "time limit");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    // The step that was cut counts, and so do the tokens of its model call.
    assert_eq!(outcome.steps, 1);
    assert_eq!(outcome.metrics.usage.input_tokens, USAGE.input_tokens);
}

#[tokio::test]
async fn blocked_tool_call_does_not_run_and_the_model_is_told_why() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch forbidden.txt"})),
        says("I could not do that."),
    ];
    let check = Fixed {
        hook: HookPoint::ToolCall,
        word: "forbidden",
        verdict: Verdict::Block {
            reason: "not allowed here".into(),
        },
    };
    let Setup {
        model,
        mut session,
        dir,
    } = setup(replies, only(check)).await;
    let recorder = Arc::new(Recorder::default());
    session.observer = recorder.clone();

    let outcome = session.run("touch a file").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert!(!dir.path().join("forbidden.txt").exists());
    assert_eq!(outcome.metrics.tool_calls, 0);
    let request = model.requests()[1].clone();
    let results = results_sent(&request);
    assert!(results[0].is_error);
    assert_eq!(
        results[0].content,
        "Blocked by check fixed: not allowed here"
    );
    assert_eq!(
        *recorder.0.lock().expect("lock"),
        ["guardrail fixed", "text I could not do that."]
    );
}

/// A policy under which the `shell` tool needs a person's approval.
fn shell_needs_approval() -> Pipeline {
    shipped(&DEVELOPMENT.replace(
        r#"allow: ["*"]"#,
        "allow: [\"*\"]\n  requireApproval: [shell]",
    ))
}

#[tokio::test]
async fn a_call_that_needs_approval_runs_when_a_person_says_yes() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch risky.txt"})),
        says("Done."),
    ];
    let Setup {
        model,
        mut session,
        dir,
    } = setup(replies, shell_needs_approval()).await;
    let approver = Arc::new(Answers {
        answer: true,
        asked: Mutex::default(),
    });
    session.approver = approver.clone();

    let outcome = session.run("touch a file").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert!(dir.path().join("risky.txt").exists());
    assert_eq!(
        *approver.asked.lock().expect("lock"),
        [r#"approval_gate: run the tool shell with input {"command":"touch risky.txt"}"#]
    );
    assert!(!results_sent(&model.requests()[1])[0].is_error);
}

#[tokio::test]
async fn a_call_that_needs_approval_does_not_run_when_a_person_says_no() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch risky.txt"})),
        says("Understood."),
    ];
    let Setup {
        model,
        mut session,
        dir,
    } = setup(replies, shell_needs_approval()).await;
    session.approver = Arc::new(Answers {
        answer: false,
        asked: Mutex::default(),
    });

    let outcome = session.run("touch a file").await.expect("runs");

    // The session goes on; the model is told and can do something else.
    assert_eq!(outcome.stop, Stop::Completed);
    assert!(!dir.path().join("risky.txt").exists());
    let result = results_sent(&model.requests()[1])[0].clone();
    assert!(result.is_error);
    assert!(
        result.content.starts_with(
            "Refused by check approval_gate: a person's approval is needed to run the tool shell"
        ) && result.content.ends_with("Do not try this call again."),
        "{}",
        result.content
    );
    assert_eq!(outcome.metrics.tool_calls, 0);
}

#[tokio::test]
async fn where_nobody_can_be_asked_a_call_that_needs_approval_is_refused() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch risky.txt"})),
        says("Understood."),
    ];
    // The session as `setup` builds it has nobody to ask.
    let Setup {
        model,
        session,
        dir,
    } = setup(replies, shell_needs_approval()).await;

    session.run("touch a file").await.expect("runs");

    assert!(!dir.path().join("risky.txt").exists());
    assert!(results_sent(&model.requests()[1])[0].is_error);
}

#[tokio::test]
async fn a_tool_the_policy_does_not_allow_is_not_run_and_the_model_is_told() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch made.txt"})),
        asks("call-2", "read", json!({"path": "notes.txt"})),
        says("I could only read."),
    ];
    let policy = DEVELOPMENT.replace(r#"allow: ["*"]"#, "allow: [read, search]");
    let Setup {
        model,
        session,
        dir,
    } = setup(replies, shipped(&policy)).await;
    std::fs::write(dir.path().join("notes.txt"), "hello").expect("writes");

    let outcome = session.run("make a file").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert!(!dir.path().join("made.txt").exists());
    let requests = model.requests();
    assert_eq!(
        results_sent(&requests[1])[0].content,
        "Blocked by check tool_policy: the policy does not allow the tool shell"
    );
    assert_eq!(results_sent(&requests[2])[0].content, "hello");
}

#[tokio::test]
async fn an_agent_stuck_on_one_failing_call_is_blocked_and_then_stopped() {
    // The model makes the same failing call for as long as it is asked.
    let replies = (0..20)
        .map(|n| asks(&format!("call-{n}"), "shell", json!({"command": "exit 1"})))
        .collect();
    let Setup {
        model, mut session, ..
    } = setup(replies, shipped(DEVELOPMENT)).await;
    session.max_steps = 20;

    let outcome = session.run("run the tests").await.expect("runs");

    // 4 runs, 3 blocked tries, and the 8th try ends the session.
    assert!(
        matches!(&outcome.stop, Stop::Guardrail { check, .. } if check == "loop_detector"),
        "{:?}",
        outcome.stop
    );
    assert_eq!(outcome.steps, 8);
    assert_eq!(outcome.metrics.tool_calls, 4);
    let blocked = results_sent(&model.requests()[5])[0].content.clone();
    assert!(
        blocked.starts_with("Blocked by check loop_detector: this exact call failed 4 times"),
        "{blocked}"
    );
}

#[tokio::test]
async fn a_session_out_of_tokens_ends_before_the_call_that_would_pass_the_limit() {
    let replies = (0..10)
        .map(|n| {
            asks(
                &format!("call-{n}"),
                "shell",
                json!({"command": format!("echo {n}")}),
            )
        })
        .collect();
    // Each scripted call reports 110 tokens. The limit leaves room for 3.
    let policy = DEVELOPMENT.replace("maxTokens: 2000000", "maxTokens: 700");
    let Setup { model, session, .. } = setup(replies, shipped(&policy)).await;

    let outcome = session.run("count").await.expect("runs");

    let Stop::Guardrail { check, reason } = &outcome.stop else {
        panic!("{:?}", outcome.stop);
    };
    assert_eq!(check, "budget_manager");
    assert!(reason.starts_with("tokens: "), "{reason}");
    // The call that was refused never reached the model.
    assert_eq!(model.requests().len() as u64, outcome.metrics.model_calls);
    let used = outcome.metrics.usage.input_tokens + outcome.metrics.usage.output_tokens;
    assert!(used <= 700, "{used} tokens used");
    assert_eq!(
        outcome.stop.detail().as_deref(),
        Some(format!("budget_manager: {reason}").as_str())
    );
}

#[tokio::test]
async fn a_reply_may_be_no_longer_than_what_the_budget_has_left() {
    let cut = vec![
        ModelEvent::TextDelta("The answer is".into()),
        ModelEvent::Done {
            stop_reason: StopReason::MaxTokens,
            usage: USAGE,
        },
    ];
    let policy = DEVELOPMENT.replace("maxTokens: 2000000", "maxTokens: 5000");
    let Setup { model, session, .. } = setup(vec![cut], shipped(&policy)).await;

    let outcome = session.run("explain").await.expect("runs");

    let request = model.requests().pop().expect("a request");
    let limit = u64::from(request.max_output_tokens.expect("a limit"));
    assert_eq!(request.estimated_input_tokens() + limit, 5_000);
    // It was the budget that cut the reply off, and the outcome says so.
    assert_eq!(
        outcome.stop,
        Stop::Guardrail {
            check: "budget_manager".into(),
            reason: format!(
                "the budget had room for a reply of {limit} tokens, and the reply was cut off \
                 there"
            ),
        }
    );
}

#[tokio::test]
async fn far_from_the_budget_a_request_has_the_limit_of_the_config_or_none() {
    for limit in [None, Some(8_000)] {
        let Setup {
            model, mut session, ..
        } = setup(vec![says("Done.")], shipped(DEVELOPMENT)).await;
        session.max_output_tokens = limit;
        // Enough text for the counter to learn from.
        session.run(&"word ".repeat(1_000)).await.expect("runs");
        assert_eq!(model.requests()[0].max_output_tokens, limit);
        // The endpoint counted fewer tokens than the rough count, and the
        // counter has learned that with a limit too.
        assert!(session.tokens.scale(1_000) < 1_000, "{limit:?}");
    }
}

/// A model that never answers.
struct Hangs;

#[async_trait]
impl ModelProvider for Hangs {
    fn name(&self) -> &str {
        "hangs"
    }

    async fn stream(&self, _request: ModelRequest) -> milyan::Result<ModelStream> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_model_call_that_is_dropped_gives_its_estimate_back() {
    let Setup { mut session, .. } = setup(vec![], shipped(DEVELOPMENT)).await;
    session.provider = Arc::new(Hangs);
    session.max_wall_time = Some(Duration::from_millis(100));
    let request = ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![],
        tools: vec![],
        max_output_tokens: None,
    };
    let before = session.guardrails.output_room(&request);

    let outcome = session.run("wait").await.expect("runs");

    assert_eq!(outcome.stop, Stop::TimeLimit);
    assert_eq!(session.guardrails.output_room(&request), before);
}

#[tokio::test]
async fn terminate_on_a_tool_call_ends_the_session_at_once() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "touch danger.txt"})),
        says("never reached"),
    ];
    let check = Fixed {
        hook: HookPoint::ToolCall,
        word: "danger",
        verdict: Verdict::Terminate {
            reason: "stop now".into(),
        },
    };
    let Setup {
        model,
        session,
        dir,
    } = setup(replies, only(check)).await;

    let outcome = session.run("do it").await.expect("runs");

    assert_eq!(
        outcome.stop,
        Stop::Guardrail {
            check: "fixed".into(),
            reason: "stop now".into()
        }
    );
    assert!(!dir.path().join("danger.txt").exists());
    assert_eq!(model.requests().len(), 1);
}

#[tokio::test]
async fn refused_task_never_reaches_the_model() {
    let check = Fixed {
        hook: HookPoint::Input,
        word: "secret",
        verdict: Verdict::Block {
            reason: "task holds sensitive data".into(),
        },
    };
    let Setup { model, session, .. } = setup(vec![says("never sent")], only(check)).await;

    let outcome = session.run("my secret is 1234").await.expect("runs");

    assert_eq!(
        outcome,
        RunOutcome {
            stop: Stop::Guardrail {
                check: "fixed".into(),
                reason: "task holds sensitive data".into()
            },
            final_text: String::new(),
            steps: 0,
            metrics: Default::default(),
        }
    );
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn refused_answer_is_sent_back_for_another_try() {
    let check = Fixed {
        hook: HookPoint::Output,
        word: "all tests pass",
        verdict: Verdict::Block {
            reason: "no test was run".into(),
        },
    };
    let replies = vec![says("Done, all tests pass."), says("Done. Tests not run.")];
    let Setup { model, session, .. } = setup(replies, only(check)).await;

    let outcome = session.run("fix it").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.final_text, "Done. Tests not run.");
    let second = model.requests()[1].clone();
    assert_eq!(
        second.messages.last().expect("has messages").content,
        [ContentBlock::Text(
            "Your answer was not accepted by check fixed: no test was run".into()
        )]
    );
}

#[tokio::test]
async fn cut_off_reply_and_model_failure_are_reported() {
    let cut = vec![
        ModelEvent::TextDelta("The answer is".into()),
        ModelEvent::Done {
            stop_reason: StopReason::MaxTokens,
            usage: USAGE,
        },
    ];
    let Setup { session, .. } = setup(vec![cut], Pipeline::new(vec![])).await;
    let outcome = session.run("explain").await.expect("runs");
    assert_eq!(outcome.stop, Stop::MaxTokens);
    assert_eq!(outcome.final_text, "The answer is");

    // A stream that ends without `Done`, then an empty script.
    let no_done = vec![ModelEvent::TextDelta("half".into())];
    let Setup { session, .. } = setup(vec![no_done], Pipeline::new(vec![])).await;
    assert_eq!(
        session.run("explain").await,
        Err(Error::Model(
            "the reply stream ended without a result".into()
        ))
    );
    let Setup { session, .. } = setup(vec![], Pipeline::new(vec![])).await;
    assert_eq!(
        session.run("explain").await,
        Err(Error::Model("the script has no more replies".into()))
    );
}

#[tokio::test]
async fn a_reply_the_model_did_not_choose_to_end_is_not_a_completed_task() {
    let ends_with = |stop_reason: StopReason| {
        vec![
            ModelEvent::TextDelta("I cannot help with that.".into()),
            ModelEvent::Done {
                stop_reason,
                usage: USAGE,
            },
        ]
    };
    let Setup { session, .. } =
        setup(vec![ends_with(StopReason::Refusal)], Pipeline::new(vec![])).await;
    let outcome = session.run("task").await.expect("runs");
    assert_eq!(outcome.stop, Stop::Refused);
    assert_eq!(outcome.final_text, "I cannot help with that.");

    let Setup { session, .. } = setup(
        vec![ends_with(StopReason::Other("pause_turn".into()))],
        Pipeline::new(vec![]),
    )
    .await;
    let outcome = session.run("task").await.expect("runs");
    assert_eq!(
        outcome.stop,
        Stop::ModelStopped {
            reason: "pause_turn".into()
        }
    );
    assert_eq!(outcome.stop.label(), "model stopped");
}

#[tokio::test]
async fn observer_sees_text_and_tool_calls_in_order() {
    let replies = vec![
        asks("call-1", "shell", json!({"command": "exit 1"})),
        says("It failed."),
    ];
    let Setup { mut session, .. } = setup(replies, Pipeline::new(vec![])).await;
    let recorder = Arc::new(Recorder::default());
    session.observer = recorder.clone();

    session.run("run it").await.expect("runs");

    assert_eq!(
        *recorder.0.lock().expect("lock"),
        ["start shell", "finish shell error=true", "text It failed."]
    );
}

// ---- tools that run other tools ----

/// A session whose only tools are two MCP upstreams in deferred mode,
/// under the policy in `policy`.
async fn deferred_session(
    replies: Vec<Vec<ModelEvent>>,
    policy: &str,
) -> (Arc<Scripted>, Session, common::mcp::Seen) {
    use common::mcp::{Answer, serve, text, tool};
    let Setup {
        model, mut session, ..
    } = setup(replies, shipped(policy)).await;
    let (github, seen) = serve(
        "github",
        vec![
            tool("read_issue", "Reads an issue."),
            tool("merge_pull_request", "Merges a pull request."),
        ],
        |name, arguments| Answer::Result(text(&format!("{name} ran with {arguments}"))),
    )
    .await;
    let upstreams = Arc::new(milyan::mcp::Upstreams::new(vec![github]));
    session.tools = ToolRouter::new(vec![Arc::new(milyan::mcp::modes::Deferred::new(upstreams))]);
    (model, session, seen)
}

fn upstream_calls(seen: &common::mcp::Seen) -> Vec<String> {
    seen.lock()
        .expect("lock")
        .iter()
        .filter(|message| message["method"] == "tools/call")
        .map(|message| {
            message["params"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn a_tool_the_policy_refuses_cannot_be_reached_through_a_tool_that_forwards() {
    let replies = vec![
        asks(
            "call-1",
            "mcp_call_tool",
            json!({"name": "github__merge_pull_request", "arguments": {"id": 42}}),
        ),
        asks(
            "call-2",
            "mcp_call_tool",
            json!({"name": "github__read_issue", "arguments": {"id": 7}}),
        ),
        says("I could only read."),
    ];
    // `mcp_call_tool` is not in the list and does not have to be: the tool
    // it runs is what counts.
    let policy = DEVELOPMENT.replace(
        r#"allow: ["*"]"#,
        "allow: [mcp_find_tools, github__read_issue]",
    );
    let (model, session, seen) = deferred_session(replies, &policy).await;

    let outcome = session.run("merge it").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    let requests = model.requests();
    assert_eq!(
        results_sent(&requests[1])[0].content,
        "Blocked by check tool_policy: the policy does not allow the tool \
         github__merge_pull_request"
    );
    assert_eq!(
        results_sent(&requests[2])[0].content,
        r#"read_issue ran with {"id":7}"#
    );
    // The server never saw the merge.
    assert_eq!(upstream_calls(&seen), ["read_issue"]);
}

#[tokio::test]
async fn approval_for_a_forwarded_call_names_the_tool_that_will_run() {
    let replies = vec![
        asks(
            "call-1",
            "mcp_call_tool",
            json!({"name": "github__merge_pull_request", "arguments": {"id": 42}}),
        ),
        says("Merged."),
    ];
    let policy = DEVELOPMENT.replace(
        r#"allow: ["*"]"#,
        "allow: [\"*\"]\n  requireApproval: [github__merge_pull_request]",
    );
    let (_, mut session, seen) = deferred_session(replies, &policy).await;
    let approver = Arc::new(Answers {
        answer: true,
        asked: Mutex::default(),
    });
    session.approver = approver.clone();

    session.run("merge it").await.expect("runs");

    assert_eq!(
        *approver.asked.lock().expect("lock"),
        [r#"approval_gate: run the tool github__merge_pull_request with input {"id":42}"#]
    );
    assert_eq!(upstream_calls(&seen), ["merge_pull_request"]);
}

// ---- scripts ----

/// A session whose only tools are one MCP upstream in code mode, under the
/// policy in `policy`. The tool `flaky` of the upstream always fails.
async fn code_session(
    replies: Vec<Vec<ModelEvent>>,
    policy: &str,
) -> (Arc<Scripted>, Session, common::mcp::Seen) {
    use common::mcp::{Answer, acting_tool, failure, reading_tool, serve, text};
    let Setup {
        model, mut session, ..
    } = setup(replies, shipped(policy)).await;
    let (github, seen) = serve(
        "github",
        vec![
            reading_tool("read_issue", "Reads an issue."),
            acting_tool("merge_pull_request", "Merges a pull request."),
            reading_tool("flaky", "Fails."),
        ],
        |name, arguments| match name {
            "flaky" => Answer::Result(failure("the service is down")),
            _ => Answer::Result(text(&format!("{name} ran with {arguments}"))),
        },
    )
    .await;
    let upstreams = Arc::new(milyan::mcp::Upstreams::new(vec![github]));
    session.tools = ToolRouter::new(vec![Arc::new(milyan::mcp::modes::CodeMode::new(upstreams))]);
    (model, session, seen)
}

fn script(id: &str, body: &str) -> Vec<ModelEvent> {
    asks(id, "mcp_run_script", json!({"script": body}))
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_of_a_script_is_checked_like_a_call_of_the_model() {
    let replies = vec![
        script(
            "call-1",
            r#"
            const issue = tool("github__read_issue", {id: 7});
            let merge;
            try { merge = tool("github__merge_pull_request", {id: 42}); }
            catch (problem) { merge = "not merged: " + problem.message; }
            return issue + "\n" + merge;
            "#,
        ),
        says("Read, not merged."),
    ];
    let policy = DEVELOPMENT.replace(
        r#"allow: ["*"]"#,
        "allow: [mcp_find_tools, mcp_run_script, github__read_issue]",
    );
    let (model, session, seen) = code_session(replies, &policy).await;

    let outcome = session.run("read and merge").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    let result = results_sent(&model.requests()[1])[0].clone();
    assert!(!result.is_error);
    assert_eq!(
        result.content,
        "read_issue ran with {\"id\":7}\nnot merged: Blocked by check tool_policy: the policy \
         does not allow the tool github__merge_pull_request"
    );
    // The server saw the read and never the merge.
    assert_eq!(upstream_calls(&seen), ["read_issue"]);
    // The script and the one call that ran inside it.
    assert_eq!(outcome.metrics.tool_calls, 2);
    assert_eq!(outcome.steps, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_asks_a_person_before_a_call_that_needs_approval() {
    let replies = vec![
        script(
            "call-1",
            r#"return tool("github__merge_pull_request", {id: 42});"#,
        ),
        says("Merged."),
    ];
    let policy = DEVELOPMENT.replace(
        r#"allow: ["*"]"#,
        "allow: [\"*\"]\n  requireApproval: [github__merge_pull_request]",
    );
    let (model, mut session, seen) = code_session(replies, &policy).await;
    let approver = Arc::new(Answers {
        answer: true,
        asked: Mutex::default(),
    });
    session.approver = approver.clone();

    session.run("merge it").await.expect("runs");

    assert_eq!(
        *approver.asked.lock().expect("lock"),
        [r#"approval_gate: run the tool github__merge_pull_request with input {"id":42}"#]
    );
    assert_eq!(upstream_calls(&seen), ["merge_pull_request"]);
    assert_eq!(
        results_sent(&model.requests()[1])[0].content,
        r#"merge_pull_request ran with {"id":42}"#
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_cannot_hide_a_loop_from_the_checks() {
    // The script makes one failing call for ever and swallows every error.
    let replies = vec![
        script(
            "call-1",
            r#"while (true) { try { tool("github__flaky", {}); } catch (ignored) {} }"#,
        ),
        says("never said"),
    ];
    let (model, session, seen) = code_session(replies, DEVELOPMENT).await;

    let outcome = session.run("try the flaky tool").await.expect("runs");

    // 4 runs, 3 blocked tries, and the 8th try ends the session: the same
    // as when the model makes the calls itself.
    assert!(
        matches!(&outcome.stop, Stop::Guardrail { check, .. } if check == "loop_detector"),
        "{:?}",
        outcome.stop
    );
    assert_eq!(upstream_calls(&seen).len(), 4);
    assert_eq!(model.requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_repeats_a_call_that_acted_is_stopped_at_the_repeat() {
    let replies = vec![
        script(
            "call-1",
            r#"
            tool("github__merge_pull_request", {id: 42});
            return tool("github__merge_pull_request", {id: 42});
            "#,
        ),
        says("Merged once."),
    ];
    let (model, session, seen) = code_session(replies, DEVELOPMENT).await;
    // What wiring tells the checks when it has connected to the servers.
    session
        .guardrails
        .record(&milyan::guardrails::Record::Tool {
            name: "github__merge_pull_request",
            acts_each_time: true,
        });

    session.run("merge it").await.expect("runs");

    assert_eq!(upstream_calls(&seen), ["merge_pull_request"]);
    let result = results_sent(&model.requests()[1])[0].clone();
    assert!(result.is_error);
    assert!(
        result.content.contains(
            "Blocked by check idempotency: this exact call to github__merge_pull_request \
             already succeeded in this session"
        ),
        "{}",
        result.content
    );
}

// ---- the context window ----

use milyan::context::ContextLimits;
use milyan::context::compaction::{Compaction, SUMMARY_MARKER, SUMMARY_SYSTEM, Strategy};

/// Usage with no input count, so that the session's token estimate stays
/// at four bytes a token and the tests can do the sums.
const UNCOUNTED: Usage = Usage {
    input_tokens: 0,
    cached_input_tokens: 0,
    cache_write_input_tokens: 0,
    output_tokens: 10,
};

fn uncounted(mut reply: Vec<ModelEvent>) -> Vec<ModelEvent> {
    if let Some(ModelEvent::Done { usage, .. }) = reply.last_mut() {
        *usage = UNCOUNTED;
    }
    reply
}

/// A call that prints this many `x`.
fn prints(id: &str, bytes: usize) -> Vec<ModelEvent> {
    uncounted(asks(
        id,
        "shell",
        json!({"command": format!("head -c {bytes} /dev/zero | tr '\\0' x")}),
    ))
}

/// Keeps what the session says about shrinking its history.
#[derive(Default)]
struct Compactions(Mutex<Vec<Compaction>>);

impl Observer for Compactions {
    fn compacted(&self, compaction: &Compaction) {
        self.0.lock().expect("lock").push(*compaction);
    }

    fn text(&self, delta: &str) {
        assert!(!delta.contains("SUMMARY"), "a summary is not an answer");
    }
}

/// All tool results in a request, oldest first.
fn all_results(request: &ModelRequest) -> Vec<&ToolResult> {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect()
}

fn was_cleared(result: &ToolResult) -> bool {
    result
        .content
        .starts_with("[This result was removed to save context:")
}

#[tokio::test]
async fn a_history_that_nears_the_window_loses_its_old_tool_results() {
    // Each result is about 2000 tokens. The history may take half of a
    // window of 20,000 tokens, less the tool definitions.
    let mut replies: Vec<_> = (1..=7)
        .map(|n| prints(&format!("call-{n}"), 8000))
        .collect();
    replies.push(uncounted(says("Done.")));
    let Setup {
        model,
        mut session,
        dir: _dir,
    } = setup(replies, shipped(DEVELOPMENT)).await;
    session.context_limits = Some(ContextLimits {
        window_tokens: 20_000,
        compact_at_percent: 50,
        summarise: false,
    });
    let seen = Arc::new(Compactions::default());
    session.observer = seen.clone();

    let outcome = session.run("print a lot").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    let requests = model.requests();
    let cleared_in = |request: &ModelRequest| {
        all_results(request)
            .iter()
            .map(|result| was_cleared(result))
            .collect::<Vec<_>>()
    };
    // Four results fit. The fifth takes the history over the limit: the
    // two oldest go, and the history is then well under it.
    assert_eq!(cleared_in(&requests[4]), [false; 4]);
    assert_eq!(cleared_in(&requests[5]), [true, true, false, false, false]);
    // The next step changes nothing that was sent before, so a prompt
    // cache of the earlier messages holds.
    assert_eq!(
        requests[6].messages[..requests[5].messages.len()],
        requests[5].messages[..]
    );
    // The model still sees every call it made.
    assert_eq!(requests[7].messages.len(), 1 + 2 * 7);

    let seen = seen.0.lock().expect("lock");
    assert_eq!(seen[0].strategy, Strategy::DropOldToolResults);
    assert_eq!(seen[0].changed, 2);
    assert!(seen[0].tokens_before > 10_000, "{:?}", seen[0]);
    assert!(seen[0].tokens_after < 8_000, "{:?}", seen[0]);
    // Seven results in all: a second clearing came later.
    assert_eq!(seen.len(), 2);
    // No model call was spent on this.
    assert_eq!(outcome.metrics.model_calls, 8);
}

#[tokio::test]
async fn a_history_that_clearing_cannot_shrink_is_summarised_by_the_model() {
    // Three results of 3500 tokens. None is old enough to clear.
    let replies = vec![
        prints("call-1", 14_000),
        prints("call-2", 14_000),
        prints("call-3", 14_000),
        uncounted(says("SUMMARY: printed x three times; nothing failed.")),
        uncounted(says("All printed.")),
    ];
    let Setup {
        model,
        mut session,
        dir: _dir,
    } = setup(replies, shipped(DEVELOPMENT)).await;
    session.context_limits = Some(ContextLimits {
        window_tokens: 20_000,
        compact_at_percent: 50,
        summarise: true,
    });
    let seen = Arc::new(Compactions::default());
    session.observer = seen.clone();

    let outcome = session.run("print a lot").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.final_text, "All printed.");
    let requests = model.requests();
    assert_eq!(requests.len(), 5);

    // The fourth request asks for the summary: no tools, the old messages
    // as text, long results cut.
    let asked = &requests[3];
    assert_eq!(asked.system.as_deref(), Some(SUMMARY_SYSTEM));
    assert!(asked.tools.is_empty());
    assert!(asked.max_output_tokens.is_some());
    let [ContentBlock::Text(text)] = &asked.messages[0].content[..] else {
        panic!("one text block");
    };
    assert!(
        text.starts_with("USER:\nprint a lot\n\nAGENT CALLS TOOL shell:"),
        "{text}"
    );
    assert!(text.contains("characters left out ...]"));
    assert!(text.len() < 6000, "{}", text.len());

    // The fifth request is the step itself: the task word for word, the
    // summary, and the newest call with its whole result.
    let next = &requests[4];
    assert_eq!(
        next.messages[0].content,
        [ContentBlock::Text(format!(
            "print a lot{SUMMARY_MARKER}SUMMARY: printed x three times; nothing failed."
        ))]
    );
    assert_eq!(next.messages.len(), 3);
    assert_eq!(next.messages[1].role, Role::Assistant);
    let results = all_results(next);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].call_id, "call-3");
    assert!(results[0].content.len() >= 14_000);

    let seen = seen.0.lock().expect("lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].strategy, Strategy::Summarise);
    // The summary cost a model call, and it is counted; it is not a step.
    assert_eq!(outcome.metrics.model_calls, 5);
    assert_eq!(outcome.steps, 4);
}

#[tokio::test]
async fn without_a_window_the_history_is_sent_whole() {
    let mut replies: Vec<_> = (1..=6)
        .map(|n| prints(&format!("call-{n}"), 8000))
        .collect();
    replies.push(says("Done."));
    let Setup {
        model,
        session,
        dir: _dir,
    } = setup(replies, shipped(DEVELOPMENT)).await;

    session.run("print a lot").await.expect("runs");

    let last = model.requests().pop().expect("a request");
    assert_eq!(all_results(&last).len(), 6);
    assert!(all_results(&last).iter().all(|result| !was_cleared(result)));
}

#[tokio::test]
async fn the_budget_check_can_refuse_the_call_for_a_summary() {
    let replies = vec![
        prints("call-1", 14_000),
        prints("call-2", 14_000),
        prints("call-3", 14_000),
        says("never asked for"),
    ];
    let Setup {
        model,
        mut session,
        dir: _dir,
    } = setup(replies, Pipeline::new(vec![Arc::new(RefusesSummaries)])).await;
    session.context_limits = Some(ContextLimits {
        window_tokens: 20_000,
        compact_at_percent: 50,
        summarise: true,
    });

    let outcome = session.run("print a lot").await.expect("runs");

    assert!(
        matches!(&outcome.stop, Stop::Guardrail { check, .. } if check == "no_summaries"),
        "{:?}",
        outcome.stop
    );
    assert_eq!(model.requests().len(), 3);
}

/// Refuses a model call that asks for a summary.
struct RefusesSummaries;

#[async_trait]
impl Guardrail for RefusesSummaries {
    fn name(&self) -> &str {
        "no_summaries"
    }

    fn hook(&self) -> HookPoint {
        HookPoint::ModelCall
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        match event {
            GuardEvent::ModelCall(request) if request.tools.is_empty() => Verdict::Block {
                reason: "no summaries".into(),
            },
            _ => Verdict::Allow,
        }
    }
}

// ---- subagents ----

use milyan::engine::session::{SUBAGENT_TOOL, Subagents};

type Decide = Box<dyn Fn(&ModelRequest) -> Vec<ModelEvent> + Send + Sync>;

/// A model whose reply depends on the request, since subagents that run at
/// the same time ask in no fixed order. Each reply takes a moment, and the
/// model notes how many requests it had at once.
struct Routed {
    decide: Decide,
    requests: Mutex<Vec<ModelRequest>>,
    in_flight: Mutex<(u32, u32)>,
}

impl Routed {
    fn new(decide: impl Fn(&ModelRequest) -> Vec<ModelEvent> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            decide: Box::new(decide),
            requests: Mutex::default(),
            in_flight: Mutex::default(),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("lock").clone()
    }

    /// The most requests that were open at the same time.
    fn most_at_once(&self) -> u32 {
        self.in_flight.lock().expect("lock").1
    }
}

#[async_trait]
impl ModelProvider for Routed {
    fn name(&self) -> &str {
        "routed"
    }

    async fn stream(&self, request: ModelRequest) -> milyan::Result<ModelStream> {
        {
            let mut in_flight = self.in_flight.lock().expect("lock");
            in_flight.0 += 1;
            in_flight.1 = in_flight.1.max(in_flight.0);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        self.in_flight.lock().expect("lock").0 -= 1;
        let reply = (self.decide)(&request);
        self.requests.lock().expect("lock").push(request);
        Ok(Box::pin(stream::iter(reply.into_iter().map(Ok))))
    }
}

fn is_subagent(request: &ModelRequest) -> bool {
    request
        .system
        .as_deref()
        .is_some_and(|system| system.contains("You are a subagent."))
}

/// The text of the first message: the task.
fn task_of(request: &ModelRequest) -> String {
    match &request.messages[0].content[0] {
        ContentBlock::Text(text) => text.clone(),
        other => panic!("the task is text, not {other:?}"),
    }
}

fn delegates(id: &str, task: &str) -> ModelEvent {
    ModelEvent::ToolCall(ToolCall {
        id: id.into(),
        name: SUBAGENT_TOOL.into(),
        input: json!({"task": task}),
    })
}

fn tool_use(calls: Vec<ModelEvent>) -> Vec<ModelEvent> {
    let mut reply = calls;
    reply.push(ModelEvent::Done {
        stop_reason: StopReason::ToolUse,
        usage: USAGE,
    });
    reply
}

/// A session with subagents, on the routed model.
async fn with_subagents(
    model: Arc<Routed>,
    policy: &str,
    subagents: Subagents,
) -> (Session, TempDir) {
    let Setup {
        mut session, dir, ..
    } = setup(Vec::new(), shipped(policy)).await;
    session.provider = model;
    session.subagents = Some(subagents);
    (session, dir)
}

#[tokio::test]
async fn a_subagent_does_the_work_and_the_main_agent_gets_only_its_answer() {
    let model = Routed::new(
        |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(vec![delegates("call-1", "Count the files named *.txt.")]),
            (true, 1) => asks("sub-call-1", "shell", json!({"command": "echo 3 files"})),
            (true, _) => says("There are 3 files."),
            (false, _) => says("Three."),
        },
    );
    let (session, _dir) = with_subagents(model.clone(), DEVELOPMENT, Subagents::new(1, 4)).await;
    let seen = Arc::new(Recorder::default());
    let mut session = session;
    session.observer = seen.clone();

    let outcome = session.run("how many text files?").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.final_text, "Three.");
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    let names = |request: &ModelRequest| -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    };

    // The main agent is offered the tool. The subagent is not: depth 1.
    assert!(names(&requests[0]).contains(&SUBAGENT_TOOL.to_string()));
    assert!(!names(&requests[1]).contains(&SUBAGENT_TOOL.to_string()));
    assert_eq!(names(&requests[1]).len(), names(&requests[0]).len() - 1);

    // The subagent starts from the task alone, under the same system
    // prompt with a note on what it is.
    assert_eq!(task_of(&requests[1]), "Count the files named *.txt.");
    assert_eq!(requests[1].messages.len(), 1);
    assert!(
        requests[1]
            .system
            .as_deref()
            .expect("set")
            .starts_with("system prompt\n\n")
    );

    // The main agent's history has its own task, its call and the answer.
    // The subagent's tool call and result are not in it.
    let last = &requests[3];
    assert_eq!(last.messages.len(), 3);
    let result = results_sent(last)[0];
    assert_eq!(
        (
            result.call_id.as_str(),
            result.content.as_str(),
            result.is_error
        ),
        ("call-1", "There are 3 files.", false)
    );

    // Everything the subagent used is counted in the session.
    assert_eq!(outcome.metrics.subagents, 1);
    assert_eq!(outcome.metrics.model_calls, 4);
    assert_eq!(outcome.metrics.tool_calls, 2);
    assert_eq!(outcome.metrics.usage.input_tokens, 400);
    // Steps are the main agent's.
    assert_eq!(outcome.steps, 2);
    // The watcher sees the subagent's tool calls, and none of its text.
    assert_eq!(
        *seen.0.lock().expect("lock"),
        [
            "start run_subagent",
            "start shell",
            "finish shell error=false",
            "finish run_subagent error=false",
            "text Three."
        ]
    );
}

#[tokio::test]
async fn tasks_given_in_one_reply_run_at_the_same_time_up_to_the_limit() {
    let model = Routed::new(
        |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(vec![
                delegates("call-1", "look at A"),
                delegates("call-2", "look at B"),
                delegates("call-3", "look at C"),
            ]),
            (true, _) => says(&format!("done: {}", task_of(request))),
            (false, _) => says("All three looked at."),
        },
    );
    let (session, _dir) = with_subagents(model.clone(), DEVELOPMENT, Subagents::new(1, 2)).await;

    let outcome = session.run("look at A, B and C").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    // Two at a time, never three.
    assert_eq!(model.most_at_once(), 2);
    // The answers come back in the order of the calls.
    let last = model.requests().pop().expect("a request");
    let answers: Vec<(&str, &str)> = results_sent(&last)
        .iter()
        .map(|result| (result.call_id.as_str(), result.content.as_str()))
        .collect();
    assert_eq!(
        answers,
        [
            ("call-1", "done: look at A"),
            ("call-2", "done: look at B"),
            ("call-3", "done: look at C")
        ]
    );
    assert_eq!(outcome.metrics.subagents, 3);
    assert_eq!(outcome.metrics.model_calls, 5);
}

#[tokio::test]
async fn a_subagent_is_held_to_the_policy_of_the_session() {
    let model = Routed::new(
        |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(vec![delegates("call-1", "remove the build directory")]),
            (true, 1) => asks("sub-call-1", "shell", json!({"command": "rm -rf build"})),
            (true, _) => {
                let refused = results_sent(request)[0].content.clone();
                says(&format!("I could not: {refused}"))
            }
            (false, _) => says("Not removed."),
        },
    );
    let policy = DEVELOPMENT.replace(r#"allow: ["*"]"#, "allow: [read, run_subagent]");
    let (session, _dir) = with_subagents(model.clone(), &policy, Subagents::new(1, 4)).await;

    session.run("clean up").await.expect("runs");

    let last = model.requests().pop().expect("a request");
    assert_eq!(
        results_sent(&last)[0].content,
        "I could not: Blocked by check tool_policy: the policy does not allow the tool shell"
    );
}

#[tokio::test]
async fn a_subagent_that_does_not_finish_is_a_failed_call_with_the_reason() {
    // The subagent asks for a tool at every step and never answers.
    let model = Routed::new(
        |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(vec![delegates("call-1", "go on for ever")]),
            (true, n) => asks(
                &format!("sub-call-{n}"),
                "shell",
                json!({"command": format!("echo {n}")}),
            ),
            (false, _) => says("It did not finish."),
        },
    );
    let (mut session, _dir) =
        with_subagents(model.clone(), DEVELOPMENT, Subagents::new(1, 4)).await;
    session.max_steps = 3;

    let outcome = session.run("try").await.expect("runs");

    // The main agent goes on, and knows what happened.
    assert_eq!(outcome.stop, Stop::Completed);
    let last = model.requests().pop().expect("a request");
    let result = results_sent(&last)[0];
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "The subagent stopped before it finished: step limit."
    );
    assert_eq!(outcome.metrics.tool_errors, 1);
}

#[tokio::test]
async fn what_a_subagent_used_is_counted_however_the_session_ends() {
    // The subagent's first call is answered. Its second one fails in one
    // session, and in the other the time runs out while its tool runs.
    for time_limit in [false, true] {
        let model = Routed::new(move |request| {
            match (is_subagent(request), request.messages.len()) {
                (false, _) => tool_use(vec![delegates("call-1", "look around")]),
                (true, 1) if time_limit => {
                    asks("sub-call-1", "shell", json!({"command": "sleep 20"}))
                }
                (true, 1) => asks("sub-call-1", "shell", json!({"command": "echo 1"})),
                // A stream that ends without a result.
                (true, _) => Vec::new(),
            }
        });
        let (mut session, _dir) =
            with_subagents(model.clone(), DEVELOPMENT, Subagents::new(1, 4)).await;
        if time_limit {
            session.max_wall_time = Some(Duration::from_millis(600));
        }

        let measured = session.run_measured("try").await;

        match measured.ended {
            Ok(stop) => assert_eq!((time_limit, stop), (true, Stop::TimeLimit)),
            Err(error) => assert!(!time_limit, "{error}"),
        }
        assert_eq!(measured.steps, 1);
        assert_eq!(measured.metrics.model_calls, 2);
        assert_eq!(
            measured.metrics.usage.input_tokens,
            2 * USAGE.input_tokens,
            "time limit: {time_limit}"
        );
        assert_eq!(measured.metrics.subagents, 1);
    }
}

#[tokio::test]
async fn subagents_nest_as_deep_as_the_policy_says_and_no_deeper() {
    // Every agent that is offered the tool passes the task on.
    let model = Routed::new(|request| {
        let offered = request.tools.iter().any(|tool| tool.name == SUBAGENT_TOOL);
        match (offered, request.messages.len()) {
            (true, 1) => tool_use(vec![delegates("call-1", "pass it on")]),
            // The deepest agent is not offered the tool. It calls it all
            // the same.
            (false, 1) => tool_use(vec![delegates("call-1", "pass it on")]),
            (false, _) => says(&format!("deepest: {}", results_sent(request)[0].content)),
            (true, _) => says(&results_sent(request)[0].content),
        }
    });
    let (session, _dir) = with_subagents(model.clone(), DEVELOPMENT, Subagents::new(2, 4)).await;

    let outcome = session.run("pass it on").await.expect("runs");

    assert_eq!(
        outcome.final_text,
        "deepest: a subagent at this depth may not start another. Do the work yourself."
    );
    // The main agent, its subagent, and that one's subagent.
    assert_eq!(outcome.metrics.subagents, 2);
    assert_eq!(outcome.metrics.model_calls, 6);
}

#[tokio::test]
async fn without_subagents_the_tool_is_not_offered() {
    let Setup {
        model,
        session,
        dir: _dir,
    } = setup(vec![says("Done.")], shipped(DEVELOPMENT)).await;

    session.run("anything").await.expect("runs");

    assert!(
        model.requests()[0]
            .tools
            .iter()
            .all(|tool| tool.name != SUBAGENT_TOOL)
    );
}

// ---- a workspace for each subagent that runs beside others ----

use milyan::sandbox::worktree::{GitWorktrees, WORKTREES_DIR};

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A session with subagents whose workspace is a directory with these
/// files. With `repository`, the directory is a git repository and the
/// files are committed.
async fn in_workspace(
    model: Arc<Routed>,
    files: &[(&str, &str)],
    repository: bool,
) -> (Session, TempDir) {
    let Setup {
        mut session, dir, ..
    } = setup(Vec::new(), shipped(DEVELOPMENT)).await;
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).expect("writes");
    }
    if repository {
        git(dir.path(), &["init", "--quiet"]);
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "start"]);
    }
    let sandbox: Arc<dyn Sandbox> = Arc::from(
        LocalDriver::new(dir.path())
            .create(&SandboxSpec {
                tenant: TenantId::new("tenant-a"),
                session: SessionId::new("session-1"),
                image: "none".into(),
            })
            .await
            .expect("creates"),
    );
    session.provider = model;
    session.subagents = Some(Subagents::new(1, 4));
    session.tools = ToolRouter::new(vec![Arc::new(BuiltinTools::new(sandbox.clone()))]);
    session.workspaces = Some(Arc::new(GitWorktrees::new(sandbox, Vec::new())));
    (session, dir)
}

/// A model whose main agent gives out `tasks` in one reply, and whose
/// subagents each run the task they got as a shell command, then say
/// what it printed.
fn runs_tasks_as_commands(tasks: &'static [&'static str]) -> Arc<Routed> {
    Routed::new(
        move |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(
                tasks
                    .iter()
                    .enumerate()
                    .map(|(n, task)| delegates(&format!("call-{}", n + 1), task))
                    .collect(),
            ),
            (true, 1) => asks("sub-call", "shell", json!({"command": task_of(request)})),
            (true, _) => says(&format!("ran: {}", results_sent(request)[0].content.trim())),
            (false, _) => says("All done."),
        },
    )
}

fn read(dir: &TempDir, name: &str) -> String {
    std::fs::read_to_string(dir.path().join(name)).unwrap_or_else(|_| format!("<no {name}>"))
}

#[tokio::test]
async fn subagents_that_run_together_each_work_in_a_copy_and_their_changes_come_back() {
    // Each waits a moment, then looks for the other's file. In one
    // directory, one of them would see it.
    let model = runs_tasks_as_commands(&[
        "echo from-a > a.txt; sleep 0.3; ls b.txt 2>/dev/null; cat draft.txt; pwd",
        "echo from-b > b.txt; sleep 0.3; ls a.txt 2>/dev/null; echo more >> shared.txt; pwd",
    ]);
    let (session, dir) = in_workspace(model.clone(), &[("shared.txt", "start\n")], true).await;
    // Not committed, and not even known to git: the copies have it too.
    std::fs::write(dir.path().join("draft.txt"), "a draft\n").expect("writes");

    let outcome = session.run("do both").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    let last = model.requests().pop().expect("a request");
    let results = results_sent(&last);
    // Neither saw the other's file. Each was in a directory of its own.
    let a = &results[0].content;
    let b = &results[1].content;
    assert!(a.contains("--- stdout ---\na draft\n/"), "{a}");
    assert!(a.contains(&format!("{WORKTREES_DIR}/sub-")), "{a}");
    assert!(b.contains("--- stdout ---\n/"), "{b}");
    assert!(!a.contains("b.txt") && !b.contains("a.txt"));
    // Both are told that their changes arrived.
    assert!(
        a.ends_with("Its changes to 1 file(s) are now in the workspace.]"),
        "{a}"
    );
    assert!(
        b.ends_with("Its changes to 2 file(s) are now in the workspace.]"),
        "{b}"
    );
    assert!(!results[0].is_error && !results[1].is_error);

    // The workspace has all of it, and nothing of the copies is left.
    assert_eq!(read(&dir, "a.txt"), "from-a\n");
    assert_eq!(read(&dir, "b.txt"), "from-b\n");
    assert_eq!(read(&dir, "shared.txt"), "start\nmore\n");
    assert_eq!(read(&dir, "draft.txt"), "a draft\n");
    assert_eq!(git(dir.path(), &["worktree", "list"]).lines().count(), 1);
    let left: Vec<_> = std::fs::read_dir(dir.path().join(WORKTREES_DIR))
        .expect("the directory")
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // git does not see the directory of the copies, and nothing was
    // committed or staged for the user.
    let status = git(dir.path(), &["status", "--porcelain"]);
    assert_eq!(status, " M shared.txt\n?? a.txt\n?? b.txt\n?? draft.txt\n");
    assert_eq!(git(dir.path(), &["log", "--oneline"]).lines().count(), 1);
}

#[tokio::test]
async fn changes_that_do_not_fit_are_kept_as_a_patch_and_not_half_applied() {
    // Both change the same line.
    let model = runs_tasks_as_commands(&[
        "echo from-a > shared.txt; echo a > a.txt",
        "echo from-b > shared.txt; echo b > b.txt",
    ]);
    let (session, dir) = in_workspace(model.clone(), &[("shared.txt", "start\n")], true).await;

    session.run("do both").await.expect("runs");

    let last = model.requests().pop().expect("a request");
    let results = results_sent(&last);
    let (won, lost): (Vec<&ToolResult>, Vec<&ToolResult>) =
        results.iter().copied().partition(|result| !result.is_error);
    assert_eq!((won.len(), lost.len()), (1, 1));
    assert!(
        won[0]
            .content
            .contains("Its changes to 2 file(s) are now in the workspace.")
    );
    assert!(
        lost[0]
            .content
            .contains("Its file changes were NOT applied")
            && lost[0].content.contains("shared.txt"),
        "{}",
        lost[0].content
    );

    // The one that lost left nothing in the workspace: not the line, and
    // not its other file either.
    let winner = read(&dir, "shared.txt");
    assert!(winner == "from-a\n" || winner == "from-b\n", "{winner}");
    let (kept, dropped, loser) = if winner == "from-a\n" {
        ("a.txt", "b.txt", "from-b")
    } else {
        ("b.txt", "a.txt", "from-a")
    };
    assert!(dir.path().join(kept).exists());
    assert!(!dir.path().join(dropped).exists());
    // Its work is not lost: the patch is where the result says.
    let patch_path = lost[0]
        .content
        .split("in the file ")
        .nth(1)
        .and_then(|rest| rest.split(". Read it").next())
        .expect("names the patch");
    let patch = read(&dir, patch_path);
    assert!(patch.contains(&format!("+{loser}")), "{patch}");
    assert!(patch.contains(dropped));
    assert_eq!(git(dir.path(), &["worktree", "list"]).lines().count(), 1);
}

#[tokio::test]
async fn one_subagent_alone_and_a_directory_without_git_use_the_workspace_itself() {
    // Alone: nobody to collide with, so no copy.
    let model = runs_tasks_as_commands(&["echo alone > a.txt; pwd"]);
    let (session, dir) = in_workspace(model.clone(), &[("shared.txt", "start\n")], true).await;
    session.run("do it").await.expect("runs");
    let last = model.requests().pop().expect("a request");
    let said = &results_sent(&last)[0].content;
    assert!(
        !said.contains(".milyan") && !said.contains("copy of the workspace"),
        "{said}"
    );
    assert_eq!(read(&dir, "a.txt"), "alone\n");
    assert!(!dir.path().join(".milyan").exists());

    // No repository: together in the one directory, as before this step.
    let model = runs_tasks_as_commands(&["echo a > a.txt; pwd", "echo b > b.txt; pwd"]);
    let (session, dir) = in_workspace(model.clone(), &[], false).await;
    session.run("do both").await.expect("runs");
    let last = model.requests().pop().expect("a request");
    for result in results_sent(&last) {
        assert!(!result.is_error);
        assert!(!result.content.contains(".milyan"), "{}", result.content);
    }
    assert_eq!(
        (read(&dir, "a.txt"), read(&dir, "b.txt")),
        ("a\n".into(), "b\n".into())
    );
    assert!(!dir.path().join(".git").exists());
}

#[tokio::test]
async fn a_subagent_that_does_not_finish_still_brings_its_changes_back() {
    // Each subagent writes a file and then never answers.
    let model = Routed::new(
        |request| match (is_subagent(request), request.messages.len()) {
            (false, 1) => tool_use(vec![
                delegates("call-1", "one.txt"),
                delegates("call-2", "two.txt"),
            ]),
            (true, n) => asks(
                &format!("sub-call-{n}"),
                "shell",
                json!({"command": format!("echo {n} >> {}", task_of(request))}),
            ),
            (false, _) => says("Neither finished."),
        },
    );
    let (mut session, dir) = in_workspace(model.clone(), &[("shared.txt", "start\n")], true).await;
    session.max_steps = 2;

    session.run("do both").await.expect("runs");

    let last = model.requests().pop().expect("a request");
    for result in results_sent(&last) {
        assert!(result.is_error);
        assert!(
            result
                .content
                .starts_with("The subagent stopped before it finished: step limit.")
                && result
                    .content
                    .ends_with("Its changes to 1 file(s) are now in the workspace.]"),
            "{}",
            result.content
        );
    }
    assert_eq!(read(&dir, "one.txt"), "1\n3\n");
    assert_eq!(read(&dir, "two.txt"), "1\n3\n");
    assert_eq!(git(dir.path(), &["worktree", "list"]).lines().count(), 1);
}

// End tools.

/// A session whose model can say that it is done, or that it cannot do the
/// task.
async fn with_end_tools(
    replies: Vec<Vec<ModelEvent>>,
    guardrails: Pipeline,
) -> (Setup, Arc<EndTools>) {
    let list = json!([
        {"name": "all_done", "description": "The task is complete.", "means": "completed"},
        {"name": "cannot_do", "description": "The task cannot be done.", "means": "failed"}
    ]);
    let end = Arc::new(
        EndTools::new(serde_json::from_value(list).expect("end tools")).expect("end tools"),
    );
    let mut setup = setup(replies, guardrails).await;
    setup.session.tools = setup.session.tools.clone().with_source(end.clone());
    setup.session.end_tools = Some(end.clone());
    (setup, end)
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ModelEvent {
    ModelEvent::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        input,
    })
}

fn refuses(word: &'static str) -> Pipeline {
    only(Fixed {
        hook: HookPoint::Output,
        word,
        verdict: Verdict::Block {
            reason: "not true".into(),
        },
    })
}

/// A reply of one text in two pieces, as an endpoint streams it.
fn says_in_pieces(first: &str, second: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(first.into()),
        ModelEvent::TextDelta(second.into()),
        ModelEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: USAGE,
        },
    ]
}

fn text_shown(seen: &Recorder) -> Vec<String> {
    seen.0
        .lock()
        .expect("lock")
        .iter()
        .filter_map(|line| line.strip_prefix("text ").map(String::from))
        .collect()
}

#[tokio::test]
async fn a_refused_answer_is_never_shown() {
    let mut looks = vec![ModelEvent::TextDelta("I look first.".into())];
    looks.extend(asks("call-1", "shell", json!({"command": "true"})));
    let replies = vec![
        looks,
        says_in_pieces("All tests", " pass."),
        says("No test was run."),
    ];
    let Setup {
        mut session,
        dir: _dir,
        ..
    } = setup(replies, refuses("All tests pass")).await;
    let seen = Arc::new(Recorder::default());
    session.observer = seen.clone();

    let outcome = session.run("fix it").await.expect("runs");

    assert_eq!(outcome.final_text, "No test was run.");
    assert_eq!(
        *seen.0.lock().expect("lock"),
        [
            // What the agent says while it works comes before the work.
            "text I look first.",
            "start shell",
            "finish shell error=false",
            "guardrail fixed",
            "text No test was run.",
        ]
    );
}

#[tokio::test]
async fn a_refused_answer_is_not_the_result_of_a_session_that_ends_there() {
    let Setup { mut session, .. } =
        setup(vec![says("All tests pass.")], refuses("All tests pass")).await;
    session.max_steps = 1;
    let outcome = session.run("fix it").await.expect("runs");
    assert_eq!(outcome.stop, Stop::StepLimit);
    assert_eq!(outcome.final_text, "");
}

#[tokio::test]
async fn a_reply_that_was_cut_off_is_checked_before_it_is_shown() {
    for (text, shown) in [("All tests pass, and", false), ("I changed", true)] {
        let cut = vec![
            ModelEvent::TextDelta(text.into()),
            ModelEvent::Done {
                stop_reason: StopReason::MaxTokens,
                usage: USAGE,
            },
        ];
        let Setup { mut session, .. } = setup(vec![cut], refuses("All tests pass")).await;
        let seen = Arc::new(Recorder::default());
        session.observer = seen.clone();

        let outcome = session.run("fix it").await.expect("runs");

        assert_eq!(outcome.stop, Stop::MaxTokens);
        assert_eq!(text_shown(&seen).len(), usize::from(shown), "{text}");
        assert_eq!(outcome.final_text, if shown { text } else { "" });
    }
}

#[tokio::test]
async fn the_text_beside_a_refused_end_tool_call_is_never_shown() {
    let ends = |text: &str, id| {
        let mut reply = vec![ModelEvent::TextDelta(text.into())];
        reply.extend(tool_use(vec![call(id, "all_done", json!({}))]));
        reply
    };
    let replies = vec![
        ends("All tests pass.", "call-1"),
        ends("No test was run.", "call-2"),
    ];
    let (Setup { mut session, .. }, _end) =
        with_end_tools(replies, refuses("All tests pass")).await;
    let seen = Arc::new(Recorder::default());
    session.observer = seen.clone();

    let outcome = session.run("fix it").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(text_shown(&seen), ["No test was run."]);
    assert_eq!(outcome.final_text, "No test was run.");
}

#[tokio::test]
async fn text_is_streamed_as_it_comes_when_no_check_can_refuse_it() {
    // The shipped checks on the answer are on, and without a judge none of
    // them can refuse one.
    let yaml = DEVELOPMENT.replace(": false", ": true");
    let replies = vec![says_in_pieces("All tests", " pass.")];
    let Setup { mut session, .. } = setup(replies, shipped(&yaml)).await;
    let seen = Arc::new(Recorder::default());
    session.observer = seen.clone();

    session.run("fix it").await.expect("runs");

    assert_eq!(text_shown(&seen), ["All tests", " pass."]);
}

#[tokio::test]
async fn nothing_runs_after_the_call_that_ends_the_session() {
    let writes = |id, path| {
        call(
            id,
            "edit",
            json!({"path": path, "old_text": "", "new_text": "x"}),
        )
    };
    let reply = tool_use(vec![
        writes("call-1", "before.txt"),
        call("call-2", "all_done", json!({})),
        writes("call-3", "after.txt"),
    ]);
    let (Setup { session, dir, .. }, end) =
        with_end_tools(vec![reply], Pipeline::new(vec![])).await;

    let outcome = session.run("write").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert!(end.ended().is_some());
    assert!(dir.path().join("before.txt").exists());
    assert!(!dir.path().join("after.txt").exists(), "a later call ran");
    assert_eq!(outcome.metrics.tool_calls, 2);
}

#[tokio::test]
async fn a_completed_task_is_checked_like_an_answer_and_can_be_sent_back() {
    let check = Fixed {
        hook: HookPoint::Output,
        word: "sloppy",
        verdict: Verdict::Block {
            reason: "not finished".into(),
        },
    };
    let replies = vec![
        tool_use(vec![
            call("call-1", "all_done", json!({"summary": "sloppy work"})),
            call("call-2", "shell", json!({"command": "echo late"})),
        ]),
        tool_use(vec![call(
            "call-3",
            "all_done",
            json!({"summary": "good work"}),
        )]),
    ];
    let (Setup { model, session, .. }, end) = with_end_tools(replies, only(check)).await;

    let outcome = session.run("work").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(outcome.steps, 2);
    // The call that stands is the one that was accepted.
    assert_eq!(
        end.ended().expect("ended").input,
        json!({"summary": "good work"})
    );
    // The model was told why, and every call of its reply has a result.
    let last = model.requests().pop().expect("a request");
    let sent = results_sent(&last);
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|result| result.is_error));
    assert_eq!(
        sent[0].content,
        "Your answer was not accepted by check fixed: not finished"
    );
    assert!(
        sent[1].content.starts_with("Not run:"),
        "{}",
        sent[1].content
    );
}

#[tokio::test]
async fn a_task_the_model_gives_up_on_is_not_checked() {
    let check = Fixed {
        hook: HookPoint::Output,
        word: "",
        verdict: Verdict::Block {
            reason: "never".into(),
        },
    };
    let reply = tool_use(vec![call("call-1", "cannot_do", json!({}))]);
    let (Setup { session, .. }, end) = with_end_tools(vec![reply], only(check)).await;

    let outcome = session.run("work").await.expect("runs");

    assert_eq!(outcome.stop, Stop::Completed);
    assert_eq!(end.ended().expect("ended").tool, "cannot_do");
}

#[tokio::test]
async fn a_check_that_ends_the_session_leaves_no_completed_task() {
    let check = Fixed {
        hook: HookPoint::Output,
        word: "",
        verdict: Verdict::Terminate {
            reason: "enough".into(),
        },
    };
    let reply = tool_use(vec![call("call-1", "all_done", json!({}))]);
    let (Setup { session, .. }, end) = with_end_tools(vec![reply], only(check)).await;

    let outcome = session.run("work").await.expect("runs");

    assert!(matches!(outcome.stop, Stop::Guardrail { .. }));
    assert_eq!(end.ended(), None);
}
