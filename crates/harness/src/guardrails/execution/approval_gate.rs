//! Human approval for risky tools.

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::policy::ToolsPolicy;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "approval_gate";

/// The most characters of a call's input a person is shown.
const SHOWN_INPUT_CHARS: usize = 500;

/// Pauses any tool the policy lists under `requireApproval` until a person
/// approves or refuses. Where nobody can be asked, the call is refused.
///
/// Kind: deterministic.
#[derive(Debug, Clone)]
pub struct ApprovalGate {
    tools: ToolsPolicy,
}

impl ApprovalGate {
    pub fn new(tools: ToolsPolicy) -> Self {
        Self { tools }
    }
}

#[async_trait]
impl Guardrail for ApprovalGate {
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
        if !self.tools.require_approval.contains(&call.name) {
            return Verdict::Allow;
        }
        let input = call.input.to_string();
        let shown: String = input.chars().take(SHOWN_INPUT_CHARS).collect();
        let cut = if shown.len() < input.len() {
            " ..."
        } else {
            ""
        };
        Verdict::RequireApproval {
            prompt: format!("run the tool {} with input {shown}{cut}", call.name),
        }
    }
}
