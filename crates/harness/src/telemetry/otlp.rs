//! OpenTelemetry export: spans leave the process as OTLP over HTTP, in JSON.
//!
//! Any OpenTelemetry backend reads this: a collector, Jaeger, SigNoz. The
//! exporter is written here, in about 300 lines, and not taken from the
//! OpenTelemetry SDK: the harness already has its own span type, the wire
//! format is small, and the SDK would bring some thirty crates with it.
//!
//! What goes out is timing and counts: which span, how long, how many
//! tokens, which tool, whether it failed. Prompts, replies, tool inputs and
//! tool outputs never go out. They can hold secrets, and the redactor that
//! would clean them is not built yet.
//!
//! A span is sent after it ends. Finished spans wait in a queue; a
//! background task sends them in batches. A backend that is down costs the
//! session nothing: the spans are dropped and counted.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{AttrValue, SpanId, SpanKind, Telemetry};
use crate::engine::TenantId;
use crate::secrets::{OutboundRequest, SECRET_PLACEHOLDER, SecretBroker, SecretRef};
use crate::{Error, Result};

/// A span with this attribute is exported with the status "error".
pub const ERROR_ATTRIBUTE: &str = "error.type";

/// Spans sent in one request at most.
const MAX_BATCH: usize = 512;

/// How long one export request may take.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where spans go and how they are labelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpConfig {
    /// Base address of the OTLP/HTTP receiver, for example
    /// `http://localhost:4318`. Spans are posted to `/v1/traces` under it.
    pub endpoint: String,
    /// The `service.name` the backend files the spans under.
    pub service_name: String,
    pub tenant: TenantId,
    /// Headers that carry a credential: header name, and the name of the
    /// secret that is its value.
    pub headers: Vec<(String, SecretRef)>,
    /// The longest a finished span waits before it is sent.
    pub flush_interval: Duration,
}

/// A span that has started and not ended.
#[derive(Debug, Clone)]
struct OpenSpan {
    trace_id: u128,
    span_id: u64,
    parent_span_id: Option<u64>,
    kind: SpanKind,
    name: String,
    start_nanos: u128,
    attributes: Vec<(&'static str, AttrValue)>,
}

/// A span ready to send.
#[derive(Debug, Clone)]
struct Finished {
    span: OpenSpan,
    end_nanos: u128,
}

enum Message {
    Span(Box<Finished>),
    /// Send everything queued so far, then answer.
    Flush(oneshot::Sender<()>),
}

/// How many spans went out and how many were lost.
#[derive(Debug, Default)]
struct Counters {
    exported: AtomicU64,
    dropped: AtomicU64,
}

/// A [`Telemetry`] that exports every finished span.
pub struct OtlpTracer {
    next: AtomicU64,
    open: Mutex<HashMap<u64, OpenSpan>>,
    queue: mpsc::UnboundedSender<Message>,
    counters: Arc<Counters>,
}

impl std::fmt::Debug for OtlpTracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtlpTracer").finish_non_exhaustive()
    }
}

/// A number nobody can predict, without a crate for random numbers: the
/// standard library seeds every `RandomState` from the operating system.
fn random_u64() -> u64 {
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// A random id that is not 0: OpenTelemetry reads an all-zero id as "none".
fn random_id() -> u64 {
    loop {
        let id = random_u64();
        if id != 0 {
            return id;
        }
    }
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or(0)
}

impl OtlpTracer {
    /// Starts the tracer and its background sender. Must be called inside a
    /// Tokio runtime.
    pub fn start(config: OtlpConfig, broker: Arc<dyn SecretBroker>) -> Result<Arc<Self>> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| Error::Config("telemetry export needs a running Tokio runtime".into()))?;
        let http = reqwest::Client::builder()
            .connect_timeout(EXPORT_TIMEOUT)
            .build()
            .map_err(|error| Error::Config(format!("cannot build HTTP client: {error}")))?;
        let (queue, inbox) = mpsc::unbounded_channel();
        let counters = Arc::new(Counters::default());
        runtime.spawn(send_loop(config, broker, http, inbox, counters.clone()));
        Ok(Arc::new(Self {
            next: AtomicU64::new(0),
            open: Mutex::new(HashMap::new()),
            queue,
            counters,
        }))
    }

    /// Sends every span that has ended so far and waits until the backend
    /// has answered or failed. Call it before the process exits: spans still
    /// in the queue are lost otherwise.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.queue.send(Message::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }

    /// Spans the backend accepted.
    pub fn exported(&self) -> u64 {
        self.counters.exported.load(Ordering::Relaxed)
    }

    /// Spans lost because the backend refused them or did not answer.
    pub fn dropped(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }
}

impl Telemetry for OtlpTracer {
    fn start_span(&self, kind: SpanKind, name: &str, parent: Option<SpanId>) -> SpanId {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut open = self.open.lock().unwrap_or_else(|lock| lock.into_inner());
        // A span joins its parent's trace. One without a parent, or whose
        // parent has ended, starts a trace of its own.
        let parent = parent.and_then(|parent| open.get(&parent.0));
        let span = OpenSpan {
            trace_id: match parent {
                Some(parent) => parent.trace_id,
                None => (u128::from(random_id()) << 64) | u128::from(random_u64()),
            },
            span_id: random_id(),
            parent_span_id: parent.map(|parent| parent.span_id),
            kind,
            name: name.to_string(),
            start_nanos: now_nanos(),
            attributes: Vec::new(),
        };
        open.insert(id, span);
        SpanId(id)
    }

    fn set_attribute(&self, span: SpanId, key: &'static str, value: AttrValue) {
        let mut open = self.open.lock().unwrap_or_else(|lock| lock.into_inner());
        if let Some(span) = open.get_mut(&span.0) {
            span.attributes.retain(|(name, _)| *name != key);
            span.attributes.push((key, value));
        }
    }

    fn end_span(&self, span: SpanId) {
        let ended = self
            .open
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .remove(&span.0);
        if let Some(span) = ended {
            // The sender is gone only when the runtime is shutting down.
            let _ = self.queue.send(Message::Span(Box::new(Finished {
                span,
                end_nanos: now_nanos(),
            })));
        }
    }
}

/// The background task: collects finished spans and sends them when a batch
/// is full, when the oldest has waited `flush_interval`, or when asked.
async fn send_loop(
    config: OtlpConfig,
    broker: Arc<dyn SecretBroker>,
    http: reqwest::Client,
    mut inbox: mpsc::UnboundedReceiver<Message>,
    counters: Arc<Counters>,
) {
    let mut batch: Vec<Finished> = Vec::new();
    let mut warned = false;
    let mut send = async |batch: &mut Vec<Finished>| {
        if batch.is_empty() {
            return;
        }
        let count = batch.len() as u64;
        let body = export_request(&config, batch);
        batch.clear();
        match post(&config, broker.as_ref(), &http, &body).await {
            Ok(()) => {
                counters.exported.fetch_add(count, Ordering::Relaxed);
            }
            Err(error) => {
                counters.dropped.fetch_add(count, Ordering::Relaxed);
                // Once is enough: a backend that is down fails every batch.
                if !warned {
                    warned = true;
                    eprintln!(
                        "[telemetry] spans are not reaching {}: {error}. The run goes on without them.",
                        config.endpoint
                    );
                }
            }
        }
    };
    loop {
        let message = if batch.is_empty() {
            inbox.recv().await
        } else {
            match tokio::time::timeout(config.flush_interval, inbox.recv()).await {
                Ok(message) => message,
                Err(_) => {
                    send(&mut batch).await;
                    continue;
                }
            }
        };
        match message {
            Some(Message::Span(finished)) => {
                batch.push(*finished);
                if batch.len() >= MAX_BATCH {
                    send(&mut batch).await;
                }
            }
            Some(Message::Flush(done)) => {
                send(&mut batch).await;
                let _ = done.send(());
            }
            // Every tracer handle is gone.
            None => {
                send(&mut batch).await;
                return;
            }
        }
    }
}

/// Posts one export request. The credentials go in through the broker, as
/// they do for model endpoints.
async fn post(
    config: &OtlpConfig,
    broker: &dyn SecretBroker,
    http: &reqwest::Client,
    body: &Value,
) -> std::result::Result<(), String> {
    let url = format!("{}/v1/traces", config.endpoint.trim_end_matches('/'));
    let mut request = http.post(&url).timeout(EXPORT_TIMEOUT).json(body);
    for (name, secret) in &config.headers {
        let mut outbound = OutboundRequest {
            url: url.clone(),
            headers: vec![(name.clone(), SECRET_PLACEHOLDER.to_string())],
        };
        broker
            .apply(&config.tenant, secret, &mut outbound)
            .await
            .map_err(|error| error.to_string())?;
        for (name, value) in outbound.headers {
            request = request.header(name, value);
        }
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("cannot reach the backend ({error})"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the backend answered {}", status.as_u16()));
    }
    Ok(())
}

fn hex_trace(id: u128) -> String {
    format!("{id:032x}")
}

fn hex_span(id: u64) -> String {
    format!("{id:016x}")
}

fn attribute(key: &str, value: &AttrValue) -> Value {
    let value = match value {
        AttrValue::Str(text) => json!({"stringValue": text}),
        // OTLP's JSON form writes 64-bit integers as strings.
        AttrValue::Int(number) => json!({"intValue": number.to_string()}),
        AttrValue::Float(number) => json!({"doubleValue": number}),
        AttrValue::Bool(flag) => json!({"boolValue": flag}),
    };
    json!({"key": key, "value": value})
}

/// What kind of work a span is, in the harness's own words.
fn kind_label(kind: SpanKind) -> &'static str {
    match kind {
        SpanKind::Session => "session",
        SpanKind::Turn => "turn",
        SpanKind::Step => "step",
        SpanKind::ModelCall => "model_call",
        SpanKind::ToolCall => "tool_call",
        SpanKind::GuardrailCheck => "guardrail_check",
    }
}

/// One span in OTLP's JSON form.
fn span_json(finished: &Finished) -> Value {
    let span = &finished.span;
    let mut attributes = vec![attribute(
        "milyan.span.kind",
        &AttrValue::Str(kind_label(span.kind).into()),
    )];
    attributes.extend(
        span.attributes
            .iter()
            .map(|(key, value)| attribute(key, value)),
    );
    let failed = span
        .attributes
        .iter()
        .any(|(key, _)| *key == ERROR_ATTRIBUTE);
    let mut object = json!({
        "traceId": hex_trace(span.trace_id),
        "spanId": hex_span(span.span_id),
        "name": span.name,
        // A model call leaves the process (3, client); the rest is work
        // inside it (1, internal).
        "kind": if span.kind == SpanKind::ModelCall { 3 } else { 1 },
        "startTimeUnixNano": span.start_nanos.to_string(),
        "endTimeUnixNano": finished.end_nanos.max(span.start_nanos).to_string(),
        "attributes": attributes,
        // 2 is error; 0 says nothing either way.
        "status": {"code": if failed { 2 } else { 0 }},
    });
    if let Some(parent) = span.parent_span_id {
        object["parentSpanId"] = json!(hex_span(parent));
    }
    object
}

/// The body of one export request.
fn export_request(config: &OtlpConfig, batch: &[Finished]) -> Value {
    let resource = [
        ("service.name", config.service_name.as_str()),
        ("service.version", env!("CARGO_PKG_VERSION")),
        ("milyan.tenant", config.tenant.as_str()),
    ]
    .map(|(key, value)| attribute(key, &AttrValue::Str(value.into())));
    json!({
        "resourceSpans": [{
            "resource": {"attributes": resource},
            "scopeSpans": [{
                "scope": {"name": "milyan", "version": env!("CARGO_PKG_VERSION")},
                "spans": batch.iter().map(span_json).collect::<Vec<_>>(),
            }],
        }],
    })
}
