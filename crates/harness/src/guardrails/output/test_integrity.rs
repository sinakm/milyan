//! Test integrity: tests changed to hide failures.

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "test_integrity";

/// Compares test files before and after the run and flags tests that were removed, skipped or weakened.
///
/// Kind: deterministic. Stub: always `Allow`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestIntegrity;

#[async_trait]
impl Guardrail for TestIntegrity {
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
