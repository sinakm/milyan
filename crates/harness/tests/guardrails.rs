//! The pipeline, the shipped checks and the three policy files.

use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::json;

use milyan::Error;
use milyan::engine::{AgentId, CallContext, SessionId, TenantId, ToolCall, ToolResult, Usage};
use milyan::guardrails::execution::circuit_breaker::{FAILURES_BEFORE_PAUSE, PAUSE};
use milyan::guardrails::execution::loop_detector::{BLOCKS_BEFORE_END, FAILURES_BEFORE_BLOCK};
use milyan::guardrails::pipeline::Pipeline;
use milyan::guardrails::policy::{Policy, SandboxDriverKind};
use milyan::guardrails::{
    CHECK_NAMES, GuardEvent, Guardrail, HookPoint, Record, Verdict, all_checks,
};
use milyan::providers::pricing::{Price, PriceTable};
use milyan::providers::{Estimate, ModelRequest};

const DEVELOPMENT: &str = include_str!("../policies/development.yaml");
const PRODUCTION: &str = include_str!("../policies/production.yaml");
const BENCHMARK: &str = include_str!("../policies/benchmark.yaml");

fn ctx() -> CallContext {
    CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        agent: AgentId::new("main"),
        depth: 0,
    }
}

/// The development policy: every tool allowed, loose limits.
fn development() -> Policy {
    Policy::from_yaml(DEVELOPMENT).expect("parses")
}

/// The shipped checks under the development policy, for a model without a
/// price.
fn shipped() -> Vec<Arc<dyn Guardrail>> {
    all_checks(&development(), &PriceTable::new())
}

fn tool_call(name: &str) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input: json!({}),
    }
}

/// A check with a fixed verdict, for testing the pipeline's own logic.
struct Fixed {
    name: &'static str,
    hook: HookPoint,
    verdict: Verdict,
}

#[async_trait]
impl Guardrail for Fixed {
    fn name(&self) -> &str {
        self.name
    }

    fn hook(&self) -> HookPoint {
        self.hook
    }

    async fn check(&self, _event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        self.verdict.clone()
    }
}

fn fixed(name: &'static str, hook: HookPoint, verdict: Verdict) -> Arc<dyn Guardrail> {
    Arc::new(Fixed {
        name,
        hook,
        verdict,
    })
}

#[test]
fn harness_ships_thirteen_checks_at_four_hook_points() {
    let checks = shipped();
    let count = |hook| checks.iter().filter(|check| check.hook() == hook).count();
    assert_eq!(checks.len(), 13);
    assert_eq!(count(HookPoint::Input), 2);
    assert_eq!(count(HookPoint::ModelCall), 1);
    assert_eq!(count(HookPoint::ToolCall), 6);
    assert_eq!(count(HookPoint::Output), 4);
    // The budget check is two of the thirteen, under one name.
    let mut names: Vec<&str> = Vec::new();
    for check in &checks {
        if !names.contains(&check.name()) {
            names.push(check.name());
        }
    }
    assert_eq!(names, CHECK_NAMES);
}

#[test]
fn budget_check_guards_model_calls_and_tool_calls() {
    let hooks: Vec<HookPoint> = shipped()
        .iter()
        .filter(|check| check.name() == "budget_manager")
        .map(|check| check.hook())
        .collect();
    assert_eq!(hooks, [HookPoint::ModelCall, HookPoint::ToolCall]);
}

#[test]
fn under_a_loose_policy_every_shipped_check_allows_a_tool_call() {
    let call = tool_call("shell");
    for check in shipped() {
        let verdict = block_on(check.check(&GuardEvent::ToolCall(&call), &ctx()));
        assert_eq!(verdict, Verdict::Allow, "{}", check.name());
    }
}

#[test]
fn pipeline_runs_only_the_checks_of_the_event_hook() {
    let pipeline = Pipeline::new(shipped());
    let call = tool_call("shell");
    let tool = block_on(pipeline.run(&GuardEvent::ToolCall(&call), &ctx()));
    let input = block_on(pipeline.run(&GuardEvent::Input("some text"), &ctx()));
    assert_eq!(tool.checks_run, 6);
    assert_eq!(input.checks_run, 2);
    assert_eq!(tool.verdict, Verdict::Allow);
    assert_eq!(tool.decided_by, None);
}

#[test]
fn pipeline_stops_at_the_first_verdict_that_is_not_allow() {
    let block = Verdict::Block {
        reason: "not allowed".into(),
    };
    let pipeline = Pipeline::new(vec![
        fixed("first", HookPoint::ToolCall, Verdict::Allow),
        fixed("second", HookPoint::ToolCall, block.clone()),
        fixed(
            "third",
            HookPoint::ToolCall,
            Verdict::Terminate {
                reason: "never reached".into(),
            },
        ),
    ]);
    let call = tool_call("shell");
    let outcome = block_on(pipeline.run(&GuardEvent::ToolCall(&call), &ctx()));
    assert_eq!(outcome.verdict, block);
    assert_eq!(outcome.decided_by.as_deref(), Some("second"));
    assert_eq!(outcome.checks_run, 2);
}

#[test]
fn pipeline_with_no_check_for_a_hook_allows() {
    let pipeline = Pipeline::new(vec![fixed(
        "only-output",
        HookPoint::Output,
        Verdict::Terminate { reason: "x".into() },
    )]);
    let outcome = block_on(pipeline.run(&GuardEvent::Input("text"), &ctx()));
    assert_eq!(outcome.verdict, Verdict::Allow);
    assert_eq!(outcome.checks_run, 0);
}

#[test]
fn three_policy_files_parse_and_validate() {
    for (name, yaml) in [
        ("development", DEVELOPMENT),
        ("production", PRODUCTION),
        ("benchmark", BENCHMARK),
    ] {
        if let Err(error) = Policy::from_yaml(yaml) {
            panic!("{name}: {error}");
        }
    }
}

#[test]
fn production_policy_holds_the_limits_from_the_spec() {
    let policy = Policy::from_yaml(PRODUCTION).expect("parses");
    assert_eq!(policy.budget.max_tokens, 5_000_000);
    assert_eq!(policy.budget.max_micro_usd(), 10_000_000);
    assert_eq!(policy.budget.timeout_minutes, 30);
    assert_eq!(policy.budget.max_subagent_depth, 3);
    assert_eq!(policy.budget.max_parallel_subagents, 10);
    assert_eq!(
        policy.tools.require_approval,
        ["github__merge_pull_request"]
    );
    assert!(policy.egress.allow_hosts.is_empty());
}

#[test]
fn only_development_allows_the_local_sandbox() {
    let allows_local = |yaml| {
        Policy::from_yaml(yaml)
            .expect("parses")
            .sandbox
            .allowed_drivers
            .contains(&SandboxDriverKind::Local)
    };
    assert!(allows_local(DEVELOPMENT));
    assert!(!allows_local(PRODUCTION));
    assert!(!allows_local(BENCHMARK));
}

#[test]
fn policy_switches_checks_off_and_leaves_unlisted_ones_on() {
    let prices = PriceTable::new();
    let production =
        Pipeline::from_policy(&Policy::from_yaml(PRODUCTION).expect("parses"), &prices);
    let benchmark = Pipeline::from_policy(&Policy::from_yaml(BENCHMARK).expect("parses"), &prices);
    assert_eq!(production.check_names().len(), 13);
    assert_eq!(benchmark.check_names().len(), 10);
    assert!(!benchmark.check_names().contains(&"approval_gate"));
    assert!(benchmark.check_names().contains(&"tool_policy"));
}

#[test]
fn policy_rejects_a_check_name_it_does_not_know() {
    let yaml = PRODUCTION.replace("checks: {}", "checks: { injection_detecter: false }");
    let error = Policy::from_yaml(&yaml).expect_err("typo is rejected");
    assert_eq!(
        error,
        Error::Config("policy: checks.injection_detecter is not a check this harness has".into())
    );
}

#[test]
fn policy_rejects_an_unknown_key() {
    let yaml = PRODUCTION.replace("maxTokens", "maxTokenz");
    assert!(matches!(Policy::from_yaml(&yaml), Err(Error::Config(_))));
}

#[test]
fn policy_load_reports_a_missing_file() {
    let error = Policy::load(std::path::Path::new("no/such/policy.yaml")).expect_err("missing");
    assert!(matches!(error, Error::Io(message) if message.contains("no/such/policy.yaml")));
}

// ---- tool policy and approval gate ----

/// The verdict of the pipeline the policy gives, for one tool call.
fn judged(policy: &Policy, call: &ToolCall) -> (Verdict, Option<String>) {
    let pipeline = Pipeline::from_policy(policy, &PriceTable::new());
    let outcome = block_on(pipeline.run(&GuardEvent::ToolCall(call), &ctx()));
    (outcome.verdict, outcome.decided_by)
}

#[test]
fn a_tool_the_policy_does_not_list_is_blocked_with_the_reason() {
    let production = Policy::from_yaml(PRODUCTION).expect("parses");
    assert_eq!(judged(&production, &tool_call("shell")).0, Verdict::Allow);
    assert_eq!(
        judged(&production, &tool_call("slack__post_message")),
        (
            Verdict::Block {
                reason: "the policy does not allow the tool slack__post_message".into()
            },
            Some("tool_policy".into())
        )
    );
    // A name that only starts like an allowed one is another tool.
    assert!(matches!(
        judged(&production, &tool_call("shell.extra")).0,
        Verdict::Block { .. }
    ));
    // "*" alone allows everything.
    assert_eq!(
        judged(&development(), &tool_call("slack__post_message")).0,
        Verdict::Allow
    );
}

#[test]
fn a_star_among_other_tools_is_refused_when_the_policy_is_read() {
    let yaml = DEVELOPMENT.replace(r#"allow: ["*"]"#, r#"allow: ["*", shell]"#);
    assert_eq!(
        Policy::from_yaml(&yaml).err(),
        Some(Error::Config(
            "policy: tools.allow: \"*\" means every tool and stands alone".into()
        ))
    );
}

#[test]
fn a_tool_that_needs_approval_asks_and_shows_what_it_would_do() {
    let production = Policy::from_yaml(PRODUCTION).expect("parses");
    let mut call = tool_call("github__merge_pull_request");
    call.input = json!({"number": 42});
    assert_eq!(
        judged(&production, &call),
        (
            Verdict::RequireApproval {
                prompt: r#"run the tool github__merge_pull_request with input {"number":42}"#
                    .into()
            },
            Some("approval_gate".into())
        )
    );
    // A long input is cut for the person who reads it.
    call.input = json!({"body": "x".repeat(5000)});
    let (Verdict::RequireApproval { prompt }, _) = judged(&production, &call) else {
        panic!("asks");
    };
    assert!(prompt.len() < 600 && prompt.ends_with(" ..."), "{prompt}");
    // The benchmark policy switches the check off: nobody is there to ask.
    let yaml = BENCHMARK.replace(
        r#"allow: ["*"]"#,
        "allow: [\"*\"]\n  requireApproval: [shell]",
    );
    let benchmark = Policy::from_yaml(&yaml).expect("parses");
    assert_eq!(judged(&benchmark, &tool_call("shell")).0, Verdict::Allow);
}

// ---- loop detector ----

fn failed(call: &ToolCall, pipeline: &Pipeline, text: &str) {
    let result = ToolResult {
        call_id: call.id.clone(),
        content: text.into(),
        is_error: true,
    };
    pipeline.record(&Record::ToolResult {
        call,
        result: &result,
    });
}

fn succeeded(call: &ToolCall, pipeline: &Pipeline) {
    let result = ToolResult {
        call_id: call.id.clone(),
        content: "ok".into(),
        is_error: false,
    };
    pipeline.record(&Record::ToolResult {
        call,
        result: &result,
    });
}

fn shell(command: &str) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: "shell".into(),
        input: json!({"command": command}),
    }
}

#[test]
fn the_same_failing_call_is_blocked_and_then_ends_the_session() {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    let verdict = |call: &ToolCall| block_on(pipeline.run(&GuardEvent::ToolCall(call), &ctx()));
    let call = shell("pytest");

    // It may fail a few times in a row. The output differs each time, by a
    // duration; that does not make it another call.
    for attempt in 0..FAILURES_BEFORE_BLOCK {
        assert_eq!(verdict(&call).verdict, Verdict::Allow, "attempt {attempt}");
        failed(&call, &pipeline, &format!("1 failed in 0.{attempt}s"));
    }
    // Then it is blocked, with advice.
    for _ in 0..BLOCKS_BEFORE_END {
        let outcome = verdict(&call);
        assert_eq!(outcome.decided_by.as_deref(), Some("loop_detector"));
        assert!(
            matches!(&outcome.verdict, Verdict::Block { reason } if reason.contains("failed 4 times in a row")),
            "{:?}",
            outcome.verdict
        );
    }
    // And the agent that keeps at it is stopped.
    assert!(matches!(
        verdict(&call).verdict,
        Verdict::Terminate { reason } if reason.contains("tried 4 more times")
    ));
}

#[test]
fn anything_else_in_between_starts_the_count_again() {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    let verdict =
        |call: &ToolCall| block_on(pipeline.run(&GuardEvent::ToolCall(call), &ctx())).verdict;
    let test = shell("pytest");
    let fail_times = |times: u32| {
        for _ in 0..times {
            failed(&test, &pipeline, "1 failed");
        }
    };

    // A successful call in between: the agent changed something.
    fail_times(FAILURES_BEFORE_BLOCK - 1);
    succeeded(&shell("sed -i s/a/b/ app.py"), &pipeline);
    fail_times(FAILURES_BEFORE_BLOCK - 1);
    assert_eq!(verdict(&test), Verdict::Allow);

    // Another failing call in between counts as something else too.
    failed(&shell("pytest -x"), &pipeline, "1 failed");
    fail_times(FAILURES_BEFORE_BLOCK - 1);
    assert_eq!(verdict(&test), Verdict::Allow);

    // A blocked agent that then does something else is free again.
    fail_times(1);
    assert!(matches!(verdict(&test), Verdict::Block { .. }));
    succeeded(&shell("cat app.py"), &pipeline);
    assert_eq!(verdict(&test), Verdict::Allow);
}

#[test]
fn a_call_that_succeeds_every_time_is_never_a_loop() {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    // An agent that waits for a build looks at its log again and again.
    let poll = shell("tail -1 build.log");
    for _ in 0..50 {
        let outcome = block_on(pipeline.run(&GuardEvent::ToolCall(&poll), &ctx()));
        assert_eq!(outcome.verdict, Verdict::Allow);
        succeeded(&poll, &pipeline);
    }
}

// ---- budget ----

const MODEL: &str = "priced-model";

/// 1 US dollar for a million input tokens, 10 for a million output tokens.
fn prices() -> PriceTable {
    let mut prices = PriceTable::new();
    prices.insert(
        MODEL,
        Price {
            input_micro_usd_per_mtok: 1_000_000,
            cached_input_micro_usd_per_mtok: 100_000,
            cache_write_micro_usd_per_mtok: 1_250_000,
            output_micro_usd_per_mtok: 10_000_000,
        },
    );
    prices
}

/// A request whose estimate is `tokens`: four characters a token, and no
/// reply.
fn request(tokens: usize) -> ModelRequest {
    ModelRequest {
        model: MODEL.into(),
        system: Some("x".repeat(tokens * 4)),
        messages: vec![],
        tools: vec![],
        max_output_tokens: Some(0),
    }
}

fn budget(max_tokens: u64, max_usd: &str) -> Policy {
    let yaml = DEVELOPMENT
        .replace("maxTokens: 2000000", &format!("maxTokens: {max_tokens}"))
        .replace("maxUsd: 5", &format!("maxUsd: {max_usd}"));
    Policy::from_yaml(&yaml).expect("parses")
}

fn input_only(tokens: u64) -> Estimate {
    Estimate {
        input_tokens: tokens,
        output_tokens: 0,
    }
}

/// One finished model call that used `input` and `output` tokens.
fn used(pipeline: &Pipeline, prices: &PriceTable, estimate: u64, input: u64, output: u64) {
    let usage = Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::default()
    };
    pipeline.record(&Record::ModelCall {
        model: MODEL,
        estimate: input_only(estimate),
        usage: Some(usage),
        cost_micro_usd: prices.cost_micro_usd(MODEL, usage),
    });
}

fn ends_with(outcome: &milyan::guardrails::pipeline::Outcome, start: &str) -> bool {
    outcome.decided_by.as_deref() == Some("budget_manager")
        && matches!(&outcome.verdict, Verdict::Terminate { reason } if reason.starts_with(start))
}

#[test]
fn the_model_call_that_would_pass_the_token_limit_is_not_made() {
    let prices = PriceTable::new();
    let pipeline = Pipeline::from_policy(&budget(10_000, "5"), &prices);
    let ask = |tokens| block_on(pipeline.run(&GuardEvent::ModelCall(&request(tokens)), &ctx()));

    // Three calls of 3,000 tokens fit. Each used what it was estimated at.
    for _ in 0..3 {
        assert_eq!(ask(3_000).verdict, Verdict::Allow);
        used(&pipeline, &prices, 3_000, 2_900, 100);
    }
    // 9,000 are used. A call of 1,000 still fits; one of 1,001 does not.
    let refused = ask(1_001);
    assert!(
        ends_with(&refused, "tokens: 9000 of 10000 are used"),
        "{refused:?}"
    );
    assert_eq!(ask(1_000).verdict, Verdict::Allow);
}

#[test]
fn real_use_replaces_the_estimate() {
    let prices = PriceTable::new();
    let pipeline = Pipeline::from_policy(&budget(10_000, "5"), &prices);
    let ask = |tokens| block_on(pipeline.run(&GuardEvent::ModelCall(&request(tokens)), &ctx()));

    // Estimated at 1,000, the call used 8,000: a long reply.
    assert_eq!(ask(1_000).verdict, Verdict::Allow);
    used(&pipeline, &prices, 1_000, 1_000, 7_000);
    assert!(ends_with(&ask(2_001), "tokens: 8000 of 10000"));

    // A call that failed gives its estimate back and books nothing.
    assert_eq!(ask(2_000).verdict, Verdict::Allow);
    pipeline.record(&Record::ModelCall {
        model: MODEL,
        estimate: input_only(2_000),
        usage: None,
        cost_micro_usd: None,
    });
    assert_eq!(ask(2_000).verdict, Verdict::Allow);
}

#[test]
fn calls_that_run_at_once_cannot_pass_the_limit_together() {
    let pipeline = Pipeline::from_policy(&budget(10_000, "5"), &PriceTable::new());
    let ask = |tokens| block_on(pipeline.run(&GuardEvent::ModelCall(&request(tokens)), &ctx()));
    // Two calls of 4,000 have started and neither has ended. A third of
    // 4,000 would pass the limit with them.
    assert_eq!(ask(4_000).verdict, Verdict::Allow);
    assert_eq!(ask(4_000).verdict, Verdict::Allow);
    assert!(ends_with(&ask(4_000), "tokens: 8000 of 10000"));
}

#[test]
fn the_money_limit_holds_for_a_model_with_a_price() {
    let prices = prices();
    // 2 cents.
    let pipeline = Pipeline::from_policy(&budget(2_000_000, "0.02"), &prices);
    let ask = |tokens| block_on(pipeline.run(&GuardEvent::ModelCall(&request(tokens)), &ctx()));

    // 1,000 in and 1,000 out: 0.1 cent + 1 cent.
    assert_eq!(ask(1_000).verdict, Verdict::Allow);
    used(&pipeline, &prices, 1_000, 1_000, 1_000);
    // 1.1 cents are used. A call of 9,000 input tokens costs 0.9 cent and
    // just fits; one of 10,000 does not.
    let refused = ask(10_000);
    assert!(
        ends_with(&refused, "money: 0.0110 of 0.0200 US dollars are used"),
        "{refused:?}"
    );
    assert_eq!(ask(9_000).verdict, Verdict::Allow);
}

#[test]
fn the_reply_a_request_allows_is_set_aside_at_its_own_price() {
    let prices = prices();
    // 2 cents.
    let pipeline = Pipeline::from_policy(&budget(2_000_000, "0.02"), &prices);
    let ask = |output| {
        let request = ModelRequest {
            max_output_tokens: output,
            ..request(1_000)
        };
        block_on(pipeline.run(&GuardEvent::ModelCall(&request), &ctx()))
    };
    // 1,000 in cost 0.1 cent. The 1.9 cents left pay for 1,900 tokens out,
    // less one for rounding.
    assert!(ends_with(&ask(Some(2_000)), "money: 0.0000 of 0.0200"));
    assert!(ends_with(&ask(None), "money: 0.0000 of 0.0200"));
    assert_eq!(pipeline.output_room(&request(1_000)), Some(1_899));
    assert_eq!(ask(Some(1_899)).verdict, Verdict::Allow);
    // All of it is set aside now.
    assert_eq!(pipeline.output_room(&request(1_000)), Some(0));
}

#[test]
fn the_room_for_a_reply_is_what_the_token_limit_leaves() {
    let pipeline = Pipeline::from_policy(&budget(10_000, "5"), &PriceTable::new());
    assert_eq!(pipeline.output_room(&request(4_000)), Some(6_000));
    used(&pipeline, &PriceTable::new(), 0, 2_000, 1_000);
    assert_eq!(pipeline.output_room(&request(4_000)), Some(3_000));
    assert_eq!(pipeline.output_room(&request(8_000)), Some(0));
    // Without the check nothing limits a reply.
    assert_eq!(Pipeline::new(vec![]).output_room(&request(1)), None);
}

#[test]
fn without_a_price_the_money_limit_cannot_hold_and_tokens_still_do() {
    let prices = PriceTable::new();
    let pipeline = Pipeline::from_policy(&budget(2_000_000, "0"), &prices);
    let ask = |tokens| block_on(pipeline.run(&GuardEvent::ModelCall(&request(tokens)), &ctx()));
    assert_eq!(ask(100_000).verdict, Verdict::Allow);
    used(&pipeline, &prices, 100_000, 100_000, 50_000);
    assert_eq!(ask(100_000).verdict, Verdict::Allow);
    assert!(ends_with(&ask(1_900_000), "tokens:"));
}

#[tokio::test(start_paused = true)]
async fn after_its_minutes_the_session_ends_at_the_next_model_or_tool_call() {
    // 30 minutes in the development policy.
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    let call = tool_call("shell");
    let small = request(10);

    tokio::time::advance(std::time::Duration::from_secs(29 * 60 + 59)).await;
    assert_eq!(
        pipeline
            .run(&GuardEvent::ModelCall(&small), &ctx())
            .await
            .verdict,
        Verdict::Allow
    );
    assert_eq!(
        pipeline
            .run(&GuardEvent::ToolCall(&call), &ctx())
            .await
            .verdict,
        Verdict::Allow
    );

    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    for event in [GuardEvent::ModelCall(&small), GuardEvent::ToolCall(&call)] {
        let outcome = pipeline.run(&event, &ctx()).await;
        assert!(
            ends_with(&outcome, "time: the session has run for its 30 minutes"),
            "{outcome:?}"
        );
    }
}

#[test]
fn a_time_limit_of_zero_is_refused_when_the_policy_is_read() {
    let yaml = DEVELOPMENT.replace("timeoutMinutes: 30", "timeoutMinutes: 0");
    assert_eq!(
        Policy::from_yaml(&yaml).err(),
        Some(Error::Config(
            "policy: budget.timeoutMinutes must be above 0".into()
        ))
    );
}

// ---- circuit breaker ----

/// A call to `tool` with an input of its own, so that the loop detector
/// sees different calls.
fn numbered(tool: &str, number: u32) -> ToolCall {
    ToolCall {
        id: format!("call-{number}"),
        name: tool.into(),
        input: json!({"n": number}),
    }
}

#[tokio::test(start_paused = true)]
async fn a_service_that_keeps_failing_is_left_alone_for_a_while() {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    let verdict = |call: ToolCall| {
        let pipeline = &pipeline;
        async move { pipeline.run(&GuardEvent::ToolCall(&call), &ctx()).await }
    };

    // Different calls to one service fail one after the other.
    for n in 0..FAILURES_BEFORE_PAUSE {
        let call = numbered("github__read_issue", n);
        assert_eq!(
            verdict(call.clone()).await.verdict,
            Verdict::Allow,
            "call {n}"
        );
        failed(&call, &pipeline, "connection refused");
    }
    // Now every tool of that service is refused, without a call to it.
    let outcome = verdict(numbered("github__create_issue", 100)).await;
    assert_eq!(outcome.decided_by.as_deref(), Some("circuit_breaker"));
    assert_eq!(
        outcome.verdict,
        Verdict::Block {
            reason: "the last 5 calls to the service github failed. Calls to it are paused \
                     for 60 more seconds. Go on without it, or come back to it later."
                .into()
        }
    );
    // Another service and the agent's own tools are not touched.
    assert_eq!(
        verdict(numbered("slack__post_message", 101)).await.verdict,
        Verdict::Allow
    );
    assert_eq!(
        verdict(numbered("shell", 102)).await.verdict,
        Verdict::Allow
    );

    // After the pause one call goes through. It fails: paused again.
    tokio::time::advance(PAUSE - std::time::Duration::from_secs(1)).await;
    assert!(matches!(
        verdict(numbered("github__read_issue", 103)).await.verdict,
        Verdict::Block { reason } if reason.contains("for 1 more seconds")
    ));
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let test = numbered("github__read_issue", 104);
    assert_eq!(verdict(test.clone()).await.verdict, Verdict::Allow);
    failed(&test, &pipeline, "connection refused");
    assert!(matches!(
        verdict(numbered("github__read_issue", 105)).await.verdict,
        Verdict::Block { .. }
    ));

    // After the next pause the test call succeeds: the service is back.
    tokio::time::advance(PAUSE).await;
    let test = numbered("github__read_issue", 106);
    assert_eq!(verdict(test.clone()).await.verdict, Verdict::Allow);
    succeeded(&test, &pipeline);
    for n in 0..FAILURES_BEFORE_PAUSE - 1 {
        let call = numbered("github__read_issue", 200 + n);
        assert_eq!(verdict(call.clone()).await.verdict, Verdict::Allow);
        failed(&call, &pipeline, "not found");
    }
    assert_eq!(
        verdict(numbered("github__read_issue", 300)).await.verdict,
        Verdict::Allow
    );
}

#[tokio::test]
async fn failures_of_the_agents_own_tools_pause_nothing() {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    for n in 0..20 {
        let call = numbered("shell", n);
        let outcome = pipeline.run(&GuardEvent::ToolCall(&call), &ctx()).await;
        assert_eq!(outcome.verdict, Verdict::Allow);
        failed(&call, &pipeline, "exit code 1");
    }
}

// ---- idempotency ----

/// A pipeline that knows what a server says about three of its tools.
fn with_declared_tools() -> Pipeline {
    let pipeline = Pipeline::from_policy(&development(), &PriceTable::new());
    pipeline.record(&Record::Tool {
        name: "github__create_issue",
        acts_each_time: true,
    });
    pipeline.record(&Record::Tool {
        name: "github__read_issue",
        acts_each_time: false,
    });
    pipeline
}

fn issue(tool: &str, title: &str) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: tool.into(),
        input: json!({"title": title}),
    }
}

#[test]
fn a_repeat_of_a_call_that_acted_is_stopped_once_and_runs_when_asked_again() {
    let pipeline = with_declared_tools();
    let verdict = |call: &ToolCall| block_on(pipeline.run(&GuardEvent::ToolCall(call), &ctx()));
    let create = issue("github__create_issue", "Login fails");

    assert_eq!(verdict(&create).verdict, Verdict::Allow);
    succeeded(&create, &pipeline);

    // The same call again: not run, and the agent is told why.
    let outcome = verdict(&create);
    assert_eq!(outcome.decided_by.as_deref(), Some("idempotency"));
    assert!(matches!(
        &outcome.verdict,
        Verdict::Block { reason } if reason.starts_with(
            "this exact call to github__create_issue already succeeded in this session"
        )
    ));
    // The agent makes it once more: it means it.
    assert_eq!(verdict(&create).verdict, Verdict::Allow);
    succeeded(&create, &pipeline);
    // A third time is asked about again.
    assert!(matches!(verdict(&create).verdict, Verdict::Block { .. }));

    // Another issue is another call.
    assert_eq!(
        verdict(&issue("github__create_issue", "Logout fails")).verdict,
        Verdict::Allow
    );
}

#[test]
fn only_a_call_that_succeeded_on_a_tool_declared_to_act_is_remembered() {
    let pipeline = with_declared_tools();
    let verdict =
        |call: &ToolCall| block_on(pipeline.run(&GuardEvent::ToolCall(call), &ctx())).verdict;

    // A failed call did nothing. Trying it again is right.
    let create = issue("github__create_issue", "Login fails");
    failed(&create, &pipeline, "HTTP 502");
    assert_eq!(verdict(&create), Verdict::Allow);

    // A tool the server declares read-only, a tool it says nothing about,
    // and the agent's own tools may repeat freely.
    for tool in ["github__read_issue", "github__list_issues", "shell"] {
        let call = issue(tool, "Login fails");
        for _ in 0..3 {
            assert_eq!(verdict(&call), Verdict::Allow, "{tool}");
            succeeded(&call, &pipeline);
        }
    }
}
