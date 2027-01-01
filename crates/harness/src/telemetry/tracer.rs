//! Tracers: implementations of [`Telemetry`].

use std::sync::atomic::{AtomicU64, Ordering};

use super::{AttrValue, SpanId, SpanKind, Telemetry};

/// Hands out span ids and records nothing.
///
/// Used until the OpenTelemetry tracer exists, and afterwards in tests. Ids
/// start at 1 and never repeat inside one tracer.
#[derive(Debug, Default)]
pub struct NoopTracer {
    next: AtomicU64,
}

impl NoopTracer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Telemetry for NoopTracer {
    fn start_span(&self, _kind: SpanKind, _name: &str, _parent: Option<SpanId>) -> SpanId {
        SpanId(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn set_attribute(&self, _span: SpanId, _key: &'static str, _value: AttrValue) {}

    fn end_span(&self, _span: SpanId) {}
}
