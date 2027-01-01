//! Completion claims: does the answer say more than the agent did?

use std::sync::Arc;

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::output::review::Review;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "completion_verifier";

/// Checks what the final answer says was done against what the harness
/// saw the agent do. The evidence is the log of tool calls, which the
/// agent cannot change; the judge compares the answer with it. An answer
/// that claims a file change, a command or a passing test run the log does
/// not show goes back to the agent with the reason.
///
/// The harness does not run the tests itself: it reads the runs the agent
/// made.
///
/// Kind: deterministic evidence, judged by a model. Needs the judge.
pub struct CompletionVerifier {
    review: Arc<Review>,
}

impl CompletionVerifier {
    pub fn new(review: Arc<Review>) -> Self {
        Self { review }
    }
}

#[async_trait]
impl Guardrail for CompletionVerifier {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::Output
    }

    fn can_refuse(&self) -> bool {
        self.review.has_judge()
    }

    async fn check(&self, event: &GuardEvent<'_>, ctx: &CallContext) -> Verdict {
        match self.review.findings(event, ctx).await {
            None => Verdict::Allow,
            Some(Ok(findings)) if findings.supported => Verdict::Allow,
            Some(Ok(findings)) => self.review.reject(format!(
                "the answer claims work that the record of your tool calls does not show. {} \
                 Do the work, or say plainly what was not done.",
                findings.reason
            )),
            Some(Err(why)) => self.review.unjudged(&why),
        }
    }

    fn record(&self, record: &Record<'_>) {
        self.review.record(NAME, record);
    }
}
