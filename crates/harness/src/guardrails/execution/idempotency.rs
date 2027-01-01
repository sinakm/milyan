//! Idempotency: a retry must not repeat an action.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;

use crate::engine::{CallContext, ToolCall};
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "idempotency";

#[derive(Debug, Default)]
struct State {
    /// Tools whose server says that a repeated call acts again.
    acts_each_time: HashSet<String>,
    /// Calls to those tools that succeeded: tool name and input. The value
    /// says whether the agent was told about its repeat.
    done: HashMap<(String, String), bool>,
}

fn key(call: &ToolCall) -> (String, String) {
    (call.name.clone(), call.input.to_string())
}

/// Stops the agent from doing the same thing twice by accident: a second
/// issue, a second message, a second payment. That happens when a result
/// was slow or unclear and the agent tries again.
///
/// The check watches only tools whose MCP server declares them as acting
/// each time they run (not read-only, not idempotent). When a call to such
/// a tool succeeded and the same call comes again, it is blocked once and
/// the agent is told. If the agent then makes the call again, it means it:
/// the call runs.
///
/// A server that declares nothing about a tool is not watched: most calls
/// are reads, and a check that stops every repeated read is in the way.
///
/// Kind: deterministic.
#[derive(Debug, Default)]
pub struct Idempotency {
    state: Mutex<State>,
}

#[async_trait]
impl Guardrail for Idempotency {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::ToolCall
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        let GuardEvent::ToolCall(call) = event else {
            return Verdict::Allow;
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match state.done.get_mut(&key(call)) {
            // Told once, and the agent asks again: it means it.
            None | Some(true) => Verdict::Allow,
            Some(told) => {
                *told = true;
                Verdict::Block {
                    reason: format!(
                        "this exact call to {} already succeeded in this session, and the \
                         tool acts each time it runs. It was not run again. If you do mean \
                         to do it a second time, make the same call once more.",
                        call.name
                    ),
                }
            }
        }
    }

    fn record(&self, record: &Record<'_>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match record {
            Record::Tool {
                name,
                acts_each_time: true,
            } => {
                state.acts_each_time.insert((*name).to_string());
            }
            Record::ToolResult { call, result }
                if !result.is_error && state.acts_each_time.contains(&call.name) =>
            {
                state.done.insert(key(call), false);
            }
            _ => {}
        }
    }
}
