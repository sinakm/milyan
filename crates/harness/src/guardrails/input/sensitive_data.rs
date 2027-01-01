//! Sensitive data entering the context.

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "sensitive_data";

/// Flags personal or confidential data in text before it enters the context, by the patterns the policy lists.
///
/// Kind: deterministic. Stub: always `Allow`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SensitiveData;

#[async_trait]
impl Guardrail for SensitiveData {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::Input
    }

    async fn check(&self, _event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        Verdict::Allow
    }
}
