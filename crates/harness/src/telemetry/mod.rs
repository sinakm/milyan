//! Telemetry: one span for every turn, step, model call, tool call and check.

pub mod event_log;
pub mod event_stream;
pub mod metrics;
pub mod otlp;
pub mod tracer;

/// What a span measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpanKind {
    Session,
    Turn,
    Step,
    ModelCall,
    ToolCall,
    GuardrailCheck,
}

/// Handle to an open span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpanId(pub u64);

/// A value attached to a span.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

/// Records spans. Calls return at once; exporting happens in the background.
pub trait Telemetry: Send + Sync {
    /// Opens a span. A subagent's session span names its parent's span.
    fn start_span(&self, kind: SpanKind, name: &str, parent: Option<SpanId>) -> SpanId;

    /// Attaches a value to an open span.
    fn set_attribute(&self, span: SpanId, key: &'static str, value: AttrValue);

    /// Closes a span.
    fn end_span(&self, span: SpanId);
}
