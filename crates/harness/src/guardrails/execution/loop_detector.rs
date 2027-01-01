//! Loop detection: the same failing step, repeated.

use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;

use crate::engine::{CallContext, ToolCall};
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "loop_detector";

/// How many times in a row the same call may fail before the next one is
/// blocked.
pub const FAILURES_BEFORE_BLOCK: u32 = 4;

/// How many times in a row the blocked call may be tried again before the
/// session ends.
pub const BLOCKS_BEFORE_END: u32 = 3;

#[derive(Debug, Default)]
struct State {
    /// The call that failed last: tool name and input.
    failing: Option<(String, String)>,
    /// How many times in a row it failed.
    failures: u32,
    /// How many times in a row it was blocked since.
    blocks: u32,
}

fn key(call: &ToolCall) -> (String, String) {
    (call.name.clone(), call.input.to_string())
}

/// Notices the agent making the same failing call again and again with
/// nothing else in between. The call is blocked first, with advice; if the
/// agent keeps making it, the session ends.
///
/// Only failed calls count. The same call that succeeds each time is an
/// agent waiting for something, not an agent that is stuck. What a failed
/// call printed is not compared: output often differs by a time or a
/// duration and nothing else.
///
/// Kind: deterministic.
#[derive(Debug, Default)]
pub struct LoopDetector {
    state: Mutex<State>,
}

#[async_trait]
impl Guardrail for LoopDetector {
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
        if state.failing != Some(key(call)) || state.failures < FAILURES_BEFORE_BLOCK {
            return Verdict::Allow;
        }
        state.blocks += 1;
        if state.blocks > BLOCKS_BEFORE_END {
            return Verdict::Terminate {
                reason: format!(
                    "the same call to {} failed {} times in a row and was tried {} more times \
                     after it was blocked",
                    call.name, state.failures, state.blocks
                ),
            };
        }
        Verdict::Block {
            reason: format!(
                "this exact call failed {} times in a row. Making it again will not help. \
                 Change the call, or do something else first. If you are waiting for \
                 something, wait longer inside one command.",
                state.failures
            ),
        }
    }

    fn record(&self, record: &Record<'_>) {
        let Record::ToolResult { call, result } = record else {
            return;
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = key(call);
        if !result.is_error {
            *state = State::default();
        } else if state.failing.as_ref() == Some(&key) {
            state.failures += 1;
        } else {
            *state = State {
                failing: Some(key),
                failures: 1,
                blocks: 0,
            };
        }
    }
}
