//! Data leakage in what the agent sends out.

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "data_leakage";

/// Scans the final answer, and any task text bound for an outside A2A agent, for data the policy forbids to leave.
///
/// Kind: deterministic. Stub: always `Allow`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DataLeakage;

#[async_trait]
impl Guardrail for DataLeakage {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::Output
    }

    /// A stub that held back the text would only cost the live stream.
    fn can_refuse(&self) -> bool {
        false
    }

    async fn check(&self, _event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        Verdict::Allow
    }
}
