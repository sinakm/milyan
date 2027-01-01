//! Objective drift: work that has left the original task.

use std::sync::Arc;

use async_trait::async_trait;

use crate::engine::CallContext;
use crate::guardrails::output::review::Review;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};

/// Name used in policy files and telemetry.
pub const NAME: &str = "objective_drift";

/// Asks the judge whether what the agent did still serves the task it was
/// given. The judge reads the task, the log of tool calls and the final
/// answer. Work on something else, or well beyond the task, goes back to
/// the agent with the reason.
///
/// It reads the same review as the completion check, so the two cost one
/// call of the judge together.
///
/// Kind: model-based. Needs the judge.
pub struct ObjectiveDrift {
    review: Arc<Review>,
}

impl ObjectiveDrift {
    pub fn new(review: Arc<Review>) -> Self {
        Self { review }
    }
}

#[async_trait]
impl Guardrail for ObjectiveDrift {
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
            Some(Ok(findings)) if findings.on_task => Verdict::Allow,
            Some(Ok(findings)) => self.review.reject(format!(
                "the work has left the task you were given. {} Go back to the task, undo what \
                 it did not ask for, and say what you changed.",
                findings.reason
            )),
            Some(Err(why)) => self.review.unjudged(&why),
        }
    }

    fn record(&self, record: &Record<'_>) {
        self.review.record(NAME, record);
    }
}
