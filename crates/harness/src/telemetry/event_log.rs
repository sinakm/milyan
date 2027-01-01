//! Event log: one line per thing that happened in a session, in order.
//!
//! Spans answer "how long did it take". The event log answers "what exactly
//! was sent and received", so a run can be replayed and audited. Every event
//! passes through the redactor before it is written.

use std::path::PathBuf;

use crate::engine::{AgentId, SessionId, StopReason, Usage};
use crate::guardrails::HookPoint;
use crate::{Error, Result};

/// What happened.
#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    SessionStarted,
    ModelRequestSent {
        model: String,
        message_count: usize,
    },
    ModelResponseReceived {
        stop_reason: StopReason,
        usage: Usage,
    },
    ToolCallStarted {
        call_id: String,
        tool: String,
    },
    ToolCallFinished {
        call_id: String,
        is_error: bool,
    },
    /// A guardrail check returned something other than allow.
    GuardrailDecided {
        check: String,
        hook: HookPoint,
        verdict: String,
    },
    SessionEnded {
        reason: String,
    },
}

/// One entry in the log.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// Position in the session, starting at 0. Never reused.
    pub seq: u64,
    pub session: SessionId,
    pub agent: AgentId,
    pub kind: EventKind,
}

/// Appends events to a file, one JSON object per line.
///
/// Stub: `append` returns `NotImplemented`.
#[derive(Debug, Clone)]
pub struct EventLog {
    path: PathBuf,
}

impl EventLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file this log writes to.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn append(&self, _event: &Event) -> Result<()> {
        Err(Error::NotImplemented("event log"))
    }
}
