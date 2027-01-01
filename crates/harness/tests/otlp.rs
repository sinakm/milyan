//! OpenTelemetry export: what leaves the process, checked against a fake
//! receiver, and what a session writes into its spans.

mod common;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use serde_json::{Value, json};
use tempfile::TempDir;

use common::ctx;
use milyan::Error;
use milyan::config::Config;
use milyan::context::store::InMemoryContextStore;
use milyan::engine::session::{NoApprover, Session, Silent, Stop};
use milyan::engine::{SessionId, StopReason, TenantId, ToolCall, Usage};
use milyan::guardrails::pipeline::Pipeline;
use milyan::providers::limiter::{LimiterConfig, RateLimiter};
use milyan::providers::pricing::PriceTable;
use milyan::providers::{ModelEvent, ModelProvider, ModelRequest, ModelStream};
use milyan::sandbox::local::LocalDriver;
use milyan::sandbox::{Sandbox, SandboxDriver, SandboxSpec};
use milyan::secrets::SecretRef;
use milyan::secrets::broker::EnvSecretBroker;
use milyan::telemetry::otlp::{OtlpConfig, OtlpTracer};
use milyan::telemetry::{AttrValue, SpanKind, Telemetry};
use milyan::tools::builtin::BuiltinTools;
use milyan::tools::router::ToolRouter;

const KEY_NAME: &str = "MILYAN_TEST_TELEMETRY_KEY";
const KEY_VALUE: &str = "ingest-key-do-not-leak-7171";

/// One export request the fake receiver got.
#[derive(Debug, Clone)]
struct Received {
    /// Request line and headers, lower-cased.
    head: String,
    body: Value,
}

/// An OTLP/HTTP receiver that answers every request with `status` and
/// records it. Returns the base address and the record.
fn receiver(status: u16) -> (String, Arc<Mutex<Vec<Received>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let url = format!("http://{}", listener.local_addr().expect("has address"));
    let received = Arc::new(Mutex::new(Vec::new()));
    let record = received.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let line = line.to_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut raw = vec![0; length];
            if reader.read_exact(&mut raw).is_err() {
                continue;
            }
            record.lock().expect("lock").push(Received {
                head,
                body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
            });
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
            );
            let _ = reader.into_inner().write_all(reply.as_bytes());
        }
    });
    (url, received)
}

fn config(endpoint: &str) -> OtlpConfig {
    OtlpConfig {
        endpoint: endpoint.to_string(),
        service_name: "milyan-test".into(),
        tenant: TenantId::new("tenant-a"),
        headers: vec![],
        // Long, so a test decides when spans leave.
        flush_interval: Duration::from_secs(600),
    }
}

fn broker() -> Arc<EnvSecretBroker> {
    Arc::new(EnvSecretBroker::with_lookup(|name| {
        (name == KEY_NAME).then(|| KEY_VALUE.to_string())
    }))
}

/// Every span of every request, in the order received.
fn spans(received: &Mutex<Vec<Received>>) -> Vec<Value> {
    received
        .lock()
        .expect("lock")
        .iter()
        .flat_map(|request| {
            request.body["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// The value of one attribute of a span, as OTLP writes it.
fn attribute<'a>(span: &'a Value, key: &str) -> Option<&'a Value> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|attribute| attribute["key"] == key)
        .map(|attribute| &attribute["value"])
}

#[tokio::test]
async fn finished_spans_leave_as_one_trace_with_their_parents_and_attributes() {
    let (url, received) = receiver(200);
    let mut config = config(&url);
    config.headers = vec![("signoz-ingestion-key".into(), SecretRef::new(KEY_NAME))];
    let tracer = OtlpTracer::start(config, broker()).expect("starts");

    let session = tracer.start_span(SpanKind::Session, "invoke_agent main", None);
    let step = tracer.start_span(SpanKind::Step, "step 1", Some(session));
    let call = tracer.start_span(SpanKind::ModelCall, "chat test-model", Some(step));
    tracer.set_attribute(call, "gen_ai.usage.input_tokens", AttrValue::Int(12));
    // The last value set for a key is the one that leaves.
    tracer.set_attribute(call, "gen_ai.usage.input_tokens", AttrValue::Int(1200));
    tracer.set_attribute(
        call,
        "gen_ai.request.model",
        AttrValue::Str("test-model".into()),
    );
    tracer.set_attribute(call, "milyan.ratio", AttrValue::Float(0.5));
    tracer.set_attribute(call, "milyan.cached", AttrValue::Bool(true));
    tracer.end_span(call);
    let tool = tracer.start_span(SpanKind::ToolCall, "execute_tool shell", Some(step));
    tracer.set_attribute(tool, "error.type", AttrValue::Str("tool_error".into()));
    tracer.end_span(tool);
    tracer.end_span(step);

    // Nothing has left: the session span is open and nobody flushed.
    assert!(received.lock().expect("lock").is_empty());
    tracer.flush().await;
    assert_eq!((tracer.exported(), tracer.dropped()), (3, 0));
    tracer.end_span(session);
    tracer.flush().await;
    assert_eq!((tracer.exported(), tracer.dropped()), (4, 0));

    let requests = received.lock().expect("lock").clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].head.starts_with("post /v1/traces http/1.1"));
    assert!(requests[0].head.contains("content-type: application/json"));
    // The credential went in as a header, through the broker.
    assert!(
        requests[0]
            .head
            .contains(&format!("signoz-ingestion-key: {KEY_VALUE}"))
    );
    let resource = &requests[0].body["resourceSpans"][0]["resource"];
    assert_eq!(
        attribute(resource, "service.name"),
        Some(&json!({"stringValue": "milyan-test"}))
    );
    assert_eq!(
        attribute(resource, "milyan.tenant"),
        Some(&json!({"stringValue": "tenant-a"}))
    );

    let spans = spans(&received);
    let named = |name: &str| {
        spans
            .iter()
            .find(|span| span["name"] == name)
            .unwrap_or_else(|| panic!("no span named {name}"))
    };
    let (session, step, call, tool) = (
        named("invoke_agent main"),
        named("step 1"),
        named("chat test-model"),
        named("execute_tool shell"),
    );
    // One trace, and ids of the size OpenTelemetry asks for.
    let trace = session["traceId"].as_str().expect("has a trace id");
    assert_eq!(trace.len(), 32);
    assert_ne!(trace, "0".repeat(32));
    for span in &spans {
        assert_eq!(span["traceId"], trace);
        assert_eq!(span["spanId"].as_str().map(str::len), Some(16));
        let start: u128 = span["startTimeUnixNano"]
            .as_str()
            .expect("text")
            .parse()
            .expect("number");
        let end: u128 = span["endTimeUnixNano"]
            .as_str()
            .expect("text")
            .parse()
            .expect("number");
        assert!(start > 1_600_000_000_000_000_000 && end >= start);
    }
    assert_eq!(session.get("parentSpanId"), None);
    assert_eq!(step["parentSpanId"], session["spanId"]);
    assert_eq!(call["parentSpanId"], step["spanId"]);
    assert_eq!(tool["parentSpanId"], step["spanId"]);

    // A model call leaves the process; the rest is inside it.
    assert_eq!(
        (call["kind"].as_i64(), step["kind"].as_i64()),
        (Some(3), Some(1))
    );
    assert_eq!(
        attribute(call, "gen_ai.usage.input_tokens"),
        Some(&json!({"intValue": "1200"}))
    );
    assert_eq!(
        attribute(call, "gen_ai.request.model"),
        Some(&json!({"stringValue": "test-model"}))
    );
    assert_eq!(
        attribute(call, "milyan.ratio"),
        Some(&json!({"doubleValue": 0.5}))
    );
    assert_eq!(
        attribute(call, "milyan.cached"),
        Some(&json!({"boolValue": true}))
    );
    assert_eq!(
        attribute(call, "milyan.span.kind"),
        Some(&json!({"stringValue": "model_call"}))
    );
    // An error attribute makes the span an error for the backend.
    assert_eq!(tool["status"]["code"], 2);
    assert_eq!(call["status"]["code"], 0);
}

#[tokio::test]
async fn two_sessions_are_two_traces() {
    let (url, received) = receiver(200);
    let tracer = OtlpTracer::start(config(&url), broker()).expect("starts");
    for name in ["invoke_agent a", "invoke_agent b"] {
        let session = tracer.start_span(SpanKind::Session, name, None);
        tracer.end_span(session);
    }
    // Ending a span twice, or naming one that never was, does nothing.
    tracer.end_span(milyan::telemetry::SpanId(1));
    tracer.set_attribute(milyan::telemetry::SpanId(99), "x", AttrValue::Int(1));
    tracer.flush().await;

    let spans = spans(&received);
    assert_eq!(spans.len(), 2);
    assert_ne!(spans[0]["traceId"], spans[1]["traceId"]);
    assert_ne!(spans[0]["spanId"], spans[1]["spanId"]);
}

#[tokio::test]
async fn spans_leave_on_their_own_after_the_flush_interval() {
    let (url, received) = receiver(200);
    let mut config = config(&url);
    config.flush_interval = Duration::from_millis(50);
    let tracer = OtlpTracer::start(config, broker()).expect("starts");
    let span = tracer.start_span(SpanKind::Session, "invoke_agent main", None);
    tracer.end_span(span);

    for _ in 0..100 {
        if tracer.exported() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(tracer.exported(), 1);
    assert_eq!(spans(&received).len(), 1);
}

#[tokio::test]
async fn a_backend_that_fails_costs_only_the_spans() {
    // Answers, and refuses.
    let (refusing, received) = receiver(503);
    // Nothing listens here.
    let unreachable = "http://127.0.0.1:9".to_string();
    // A credential that does not exist.
    let (no_key, no_key_received) = receiver(200);
    let mut no_key_config = config(&no_key);
    no_key_config.headers = vec![("authorization".into(), SecretRef::new("MILYAN_NO_SUCH_KEY"))];

    for (config, reached) in [
        (config(&refusing), Some(&received)),
        (config(&unreachable), None),
        (no_key_config, Some(&no_key_received)),
    ] {
        let tracer = OtlpTracer::start(config, broker()).expect("starts");
        for _ in 0..2 {
            let span = tracer.start_span(SpanKind::Session, "invoke_agent main", None);
            tracer.end_span(span);
            tracer.flush().await;
        }
        // Lost and counted; the caller saw no error.
        assert_eq!((tracer.exported(), tracer.dropped()), (0, 2));
        // The request without its credential was never sent.
        if let Some(reached) = reached
            && std::ptr::eq(reached, &no_key_received)
        {
            assert!(reached.lock().expect("lock").is_empty());
        }
    }
    assert_eq!(received.lock().expect("lock").len(), 2);
}

#[test]
fn the_tracer_needs_a_runtime() {
    assert_eq!(
        OtlpTracer::start(config("http://127.0.0.1:9"), broker()).err(),
        Some(Error::Config(
            "telemetry export needs a running Tokio runtime".into()
        ))
    );
}

/// A model that plays back fixed replies.
struct Scripted(Mutex<VecDeque<Vec<ModelEvent>>>);

#[async_trait]
impl ModelProvider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _request: ModelRequest) -> milyan::Result<ModelStream> {
        let reply = self
            .0
            .lock()
            .expect("lock")
            .pop_front()
            .ok_or_else(|| Error::Model("the script has no more replies".into()))?;
        Ok(Box::pin(stream::iter(reply.into_iter().map(Ok))))
    }
}

const USAGE: Usage = Usage {
    input_tokens: 100,
    cached_input_tokens: 40,
    cache_write_input_tokens: 0,
    output_tokens: 10,
};

fn done(stop_reason: StopReason) -> ModelEvent {
    ModelEvent::Done {
        stop_reason,
        usage: USAGE,
    }
}

const TASK: &str = "make the marker file, password hunter2";
const COMMAND: &str = "echo top-secret-output > marker.txt; cat marker.txt; exit 3";

async fn session(replies: Vec<Vec<ModelEvent>>, tracer: Arc<OtlpTracer>) -> (Session, TempDir) {
    let dir = TempDir::new().expect("temp dir");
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
    let session = Session {
        ctx: ctx(),
        model: "test-model".into(),
        system: Some("system prompt text".into()),
        provider: Arc::new(Scripted(Mutex::new(replies.into()))),
        limiter: RateLimiter::new(LimiterConfig::default()),
        tools: ToolRouter::new(vec![Arc::new(BuiltinTools::new(sandbox))]),
        context: Arc::new(InMemoryContextStore::new()),
        context_limits: None,
        tokens: milyan::context::budget::TokenCounter::new(),
        subagents: None,
        workspaces: None,
        guardrails: Pipeline::new(vec![]),
        telemetry: tracer,
        prices: PriceTable::new(),
        observer: Arc::new(Silent),
        approver: Arc::new(NoApprover),
        max_steps: 5,
        max_wall_time: None,
        labels: Vec::new(),
        end_tools: None,
        max_output_tokens: None,
    };
    (session, dir)
}

#[tokio::test]
async fn a_session_exports_its_steps_calls_and_totals_and_none_of_its_text() {
    let (url, received) = receiver(200);
    let tracer = OtlpTracer::start(config(&url), broker()).expect("starts");
    let replies = vec![
        vec![
            ModelEvent::TextDelta("I will run a command, sentence-from-the-model.".into()),
            ModelEvent::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "shell".into(),
                input: json!({"command": COMMAND}),
            }),
            done(StopReason::ToolUse),
        ],
        vec![
            ModelEvent::TextDelta("Done, final-answer-text.".into()),
            done(StopReason::EndTurn),
        ],
    ];
    let (mut session, _dir) = session(replies, tracer.clone()).await;
    session.labels = vec![("milyan.bench.task", "fizzbuzz".into())];

    let outcome = session.run(TASK).await.expect("runs");
    assert_eq!(outcome.stop, Stop::Completed);
    tracer.flush().await;

    let spans = spans(&received);
    let mut names: Vec<&str> = spans
        .iter()
        .filter_map(|span| span["name"].as_str())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "chat test-model",
            "chat test-model",
            "execute_tool shell",
            "invoke_agent main",
            "step 1",
            "step 2",
        ]
    );
    let named = |name: &str| {
        spans
            .iter()
            .find(|span| span["name"] == name)
            .expect("is there")
    };
    let text = |value: &str| json!({"stringValue": value});
    let number = |value: u64| json!({"intValue": value.to_string()});

    let root = named("invoke_agent main");
    assert_eq!(
        attribute(root, "gen_ai.operation.name"),
        Some(&text("invoke_agent"))
    );
    assert_eq!(
        attribute(root, "gen_ai.request.model"),
        Some(&text("test-model"))
    );
    assert_eq!(
        attribute(root, "gen_ai.conversation.id"),
        Some(&text(ctx().session.as_str()))
    );
    assert_eq!(
        attribute(root, "milyan.bench.task"),
        Some(&text("fizzbuzz"))
    );
    assert_eq!(attribute(root, "milyan.stop"), Some(&text("completed")));
    assert_eq!(attribute(root, "milyan.steps"), Some(&number(2)));
    assert_eq!(attribute(root, "milyan.tool_calls"), Some(&number(1)));
    assert_eq!(
        attribute(root, "gen_ai.usage.input_tokens"),
        Some(&number(200))
    );
    assert_eq!(
        attribute(root, "gen_ai.usage.output_tokens"),
        Some(&number(20))
    );
    assert_eq!(
        attribute(root, "milyan.usage.cached_input_tokens"),
        Some(&number(80))
    );
    // The model has no price, so no cost is claimed.
    assert_eq!(attribute(root, "milyan.cost_micro_usd"), None);
    assert_eq!(root["status"]["code"], 0);

    let call = named("chat test-model");
    assert_eq!(
        attribute(call, "gen_ai.operation.name"),
        Some(&text("chat"))
    );
    assert_eq!(attribute(call, "milyan.endpoint"), Some(&text("scripted")));
    assert_eq!(
        attribute(call, "gen_ai.usage.input_tokens"),
        Some(&number(100))
    );
    assert_eq!(call["parentSpanId"], named("step 1")["spanId"]);

    // The command exited with 3: a failed tool call, and the backend sees it.
    let tool = named("execute_tool shell");
    assert_eq!(attribute(tool, "gen_ai.tool.name"), Some(&text("shell")));
    assert_eq!(
        attribute(tool, "gen_ai.tool.call.id"),
        Some(&text("call-1"))
    );
    assert_eq!(attribute(tool, "error.type"), Some(&text("tool_error")));
    assert_eq!(tool["status"]["code"], 2);

    // Nothing anyone wrote left the process: not the task, the system
    // prompt, the model's words, the command or what it printed.
    let sent = received
        .lock()
        .expect("lock")
        .iter()
        .map(|request| request.body.to_string())
        .collect::<String>();
    for private in [
        "hunter2",
        "marker",
        "system prompt text",
        "sentence-from-the-model",
        "final-answer-text",
        "top-secret-output",
        "exit 3",
    ] {
        assert!(!sent.contains(private), "{private} was exported");
    }
}

#[tokio::test]
async fn a_session_that_stops_early_or_breaks_is_an_error_span() {
    let (url, received) = receiver(200);
    let tracer = OtlpTracer::start(config(&url), broker()).expect("starts");

    // The model keeps asking for tools until the step limit.
    let ask = || {
        vec![
            ModelEvent::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "shell".into(),
                input: json!({"command": "true"}),
            }),
            done(StopReason::ToolUse),
        ]
    };
    let (mut limited, _dir) = session(vec![ask(), ask()], tracer.clone()).await;
    limited.max_steps = 2;
    assert_eq!(
        limited.run("loop").await.expect("runs").stop,
        Stop::StepLimit
    );

    // The model endpoint fails on the first call.
    let (broken, _dir2) = session(vec![], tracer.clone()).await;
    assert!(broken.run("anything").await.is_err());
    tracer.flush().await;

    let spans = spans(&received);
    let roots: Vec<&Value> = spans
        .iter()
        .filter(|span| span["name"] == "invoke_agent main")
        .collect();
    assert_eq!(roots.len(), 2);
    let error = |span: &Value| attribute(span, "error.type").cloned();
    assert_eq!(error(roots[0]), Some(json!({"stringValue": "step limit"})));
    assert_eq!(
        error(roots[1]),
        Some(json!({"stringValue": "harness_error"}))
    );
    assert!(roots.iter().all(|root| root["status"]["code"] == 2));
    // The failed model call is an error span too, and its step was closed.
    let failed_call = spans
        .iter()
        .find(|span| error(span) == Some(json!({"stringValue": "model_call_failed"})))
        .expect("is there");
    assert_eq!(failed_call["name"], "chat test-model");
    assert_eq!(spans.len(), 2 + 2 + 2 + 2 + 1 + 1);
}

const EXAMPLE: &str = include_str!("../config.example.yaml");

#[test]
fn telemetry_config_is_optional_and_checked() {
    let plain = Config::from_yaml(EXAMPLE).expect("parses");
    assert_eq!(plain.telemetry.otlp, None);

    let with = |telemetry: &str| Config::from_yaml(&format!("{EXAMPLE}\n{telemetry}"));
    let config = with(
        "telemetry:\n  otlp:\n    endpoint: http://localhost:4318\n    serviceName: milyan-dev\n    headers:\n      - name: signoz-ingestion-key\n        secretRef: SIGNOZ_KEY\n",
    )
    .expect("parses");
    let otlp = config.telemetry.otlp.expect("is set");
    assert_eq!(otlp.endpoint, "http://localhost:4318");
    assert_eq!(otlp.service_name.as_deref(), Some("milyan-dev"));
    assert_eq!(otlp.headers[0].name, "signoz-ingestion-key");
    assert_eq!(otlp.headers[0].secret_ref, "SIGNOZ_KEY");

    let refused = |telemetry: &str| match with(telemetry) {
        Err(Error::Config(message)) => message,
        other => panic!("expected a config error, got {other:?}"),
    };
    assert_eq!(
        refused("telemetry:\n  otlp:\n    endpoint: localhost:4318\n"),
        "config: telemetry.otlp.endpoint must start with http:// or https://"
    );
    assert_eq!(
        refused(
            "telemetry:\n  otlp:\n    endpoint: http://x\n    headers:\n      - name: \"\"\n        secretRef: K\n"
        ),
        "config: telemetry.otlp.headers: name and secretRef must not be empty"
    );
    // A header value in the config would be a secret in a file.
    assert!(
        refused(
            "telemetry:\n  otlp:\n    endpoint: http://x\n    headers:\n      - name: a\n        value: secret\n"
        )
        .contains("value")
    );
}
