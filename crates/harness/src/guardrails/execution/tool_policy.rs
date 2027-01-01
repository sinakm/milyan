//! Tool authorization: which tools the agent may call.

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::policy::ToolsPolicy;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "tool_policy";

/// Refuses any tool the policy does not allow. The model is told, and can
/// go on with the tools it has.
///
/// The `shell` tool is allowed or refused as a whole; its command text is
/// not matched, because such matching is easy to bypass. The sandbox
/// contains what a shell command can do.
///
/// Kind: deterministic.
#[derive(Debug, Clone)]
pub struct ToolPolicy {
    tools: ToolsPolicy,
}

impl ToolPolicy {
    pub fn new(tools: ToolsPolicy) -> Self {
        Self { tools }
    }
}

#[async_trait]
impl Guardrail for ToolPolicy {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::ToolCall
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        match event {
            GuardEvent::ToolCall(call) if !self.tools.allows(&call.name) => Verdict::Block {
                reason: format!("the policy does not allow the tool {}", call.name),
            },
            _ => Verdict::Allow,
        }
    }
}
