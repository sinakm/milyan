//! Who looks on while a session runs: an observer sees what happens, an
//! approver is asked before something may happen.

use async_trait::async_trait;

use crate::context::compaction::Compaction;
use crate::engine::session::Stop;
use crate::engine::{ToolCall, ToolResult};
use crate::guardrails::Verdict;

/// Watches a session as it runs. Every method does nothing by default, so an
/// observer implements only what it wants to see.
pub trait Observer: Send + Sync {
    /// The next piece of the model's text. When a check can refuse an
    /// answer, text comes one whole reply at a time, and a refused answer
    /// does not come at all.
    fn text(&self, _delta: &str) {}
    /// A tool call passed its checks and is about to run.
    fn tool_started(&self, _call: &ToolCall) {}
    fn tool_finished(&self, _call: &ToolCall, _result: &ToolResult) {}
    /// A check returned a verdict other than allow.
    fn guardrail(&self, _check: &str, _verdict: &Verdict) {}
    /// The history was shrunk to fit the context window.
    fn compacted(&self, _compaction: &Compaction) {}
    /// A subagent got a task.
    fn subagent_started(&self, _agent: &str, _task: &str) {}
    /// A subagent ended.
    fn subagent_finished(&self, _agent: &str, _stop: &Stop) {}
}

/// An observer that ignores everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct Silent;

impl Observer for Silent {}

/// Asks a person whether something a check paused may go ahead.
#[async_trait]
pub trait Approver: Send + Sync {
    /// `prompt` says what is about to happen. True lets it happen.
    async fn approve(&self, check: &str, prompt: &str) -> bool;
}

/// Nobody can be asked: every request is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoApprover;

#[async_trait]
impl Approver for NoApprover {
    async fn approve(&self, _check: &str, _prompt: &str) -> bool {
        false
    }
}
