//! Telemetry stubs: tracer, metrics and event log.

use std::sync::Arc;
use std::time::Duration;

use milyan::Error;
use milyan::engine::{AgentId, SessionId, Usage};
use milyan::telemetry::event_log::{Event, EventKind, EventLog};
use milyan::telemetry::metrics::SessionMetrics;
use milyan::telemetry::tracer::NoopTracer;
use milyan::telemetry::{AttrValue, SpanKind, Telemetry};

#[test]
fn noop_tracer_gives_each_span_its_own_id() {
    let tracer: Arc<dyn Telemetry> = Arc::new(NoopTracer::new());
    let session = tracer.start_span(SpanKind::Session, "session", None);
    let turn = tracer.start_span(SpanKind::Turn, "turn 1", Some(session));
    let call = tracer.start_span(SpanKind::ModelCall, "main-model", Some(turn));
    tracer.set_attribute(call, "input_tokens", AttrValue::Int(12));
    tracer.end_span(call);
    tracer.end_span(turn);
    tracer.end_span(session);
    assert_eq!((session.0, turn.0, call.0), (1, 2, 3));
}

#[test]
fn metrics_add_up_model_calls() {
    let mut metrics = SessionMetrics::default();
    let usage = Usage {
        input_tokens: 100,
        cached_input_tokens: 40,
        cache_write_input_tokens: 0,
        output_tokens: 10,
    };
    metrics.record_model_call(usage, Some(250), Duration::from_millis(800));
    metrics.record_model_call(usage, None, Duration::from_millis(200));
    assert_eq!(metrics.model_calls, 2);
    assert_eq!(metrics.usage.input_tokens, 200);
    assert_eq!(metrics.usage.cached_input_tokens, 80);
    assert_eq!(metrics.usage.output_tokens, 20);
    assert_eq!(metrics.cost_micro_usd, 250);
    // One call had no price, so the session's cost is not known.
    assert_eq!(metrics.unpriced_model_calls, 1);
    assert_eq!(metrics.cost(), None);
    assert_eq!(metrics.model_time, Duration::from_secs(1));
}

#[test]
fn metrics_count_tool_errors_apart() {
    let mut metrics = SessionMetrics::default();
    metrics.record_tool_call(false, Duration::from_millis(5));
    metrics.record_tool_call(true, Duration::from_millis(7));
    assert_eq!(metrics.tool_calls, 2);
    assert_eq!(metrics.tool_errors, 1);
    assert_eq!(metrics.tool_time, Duration::from_millis(12));
}

#[test]
fn event_log_is_a_stub() {
    let log = EventLog::new("runs/session-1.jsonl");
    assert_eq!(log.path().to_str(), Some("runs/session-1.jsonl"));
    let event = Event {
        seq: 0,
        session: SessionId::new("session-1"),
        agent: AgentId::new("main"),
        kind: EventKind::SessionStarted,
    };
    assert_eq!(log.append(&event), Err(Error::NotImplemented("event log")));
}
