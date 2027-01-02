//! The guardrails as the session uses them: each verdict turned into what it
//! means at that point of the loop.

use crate::engine::CallContext;
use crate::engine::observer::Observer;
use crate::engine::session::Stop;
use crate::guardrails::pipeline::{Outcome, Pipeline};
use crate::guardrails::{GuardEvent, Verdict};

/// The checks of one agent.
#[derive(Clone, Copy)]
pub(super) struct Checks<'a> {
    pub ctx: &'a CallContext,
    pub guardrails: &'a Pipeline,
    pub observer: &'a dyn Observer,
}

impl Checks<'_> {
    /// Runs the checks for one event and tells the observer about any
    /// verdict other than allow.
    pub async fn guard(&self, event: &GuardEvent<'_>) -> Outcome {
        let judged = self.guardrails.run(event, self.ctx).await;
        if let Some(check) = &judged.decided_by {
            self.observer.guardrail(check, &judged.verdict);
        }
        judged
    }

    /// For the two hook points where any verdict other than allow ends the
    /// session: the task itself and a model call.
    pub async fn refused(&self, event: &GuardEvent<'_>) -> Option<Stop> {
        let judged = self.guard(event).await;
        let check = judged.decided_by.unwrap_or_default();
        let reason = match judged.verdict {
            Verdict::Allow => return None,
            Verdict::Block { reason }
            | Verdict::Rewrite { reason, .. }
            | Verdict::Terminate { reason } => reason,
            Verdict::RequireApproval { prompt } => no_approval(&prompt),
        };
        Some(Stop::Guardrail { check, reason })
    }

    /// Runs the output checks on what the agent wants to end with.
    pub async fn answer(&self, answer: &str) -> Answer {
        let judged = self.guard(&GuardEvent::Output(answer)).await;
        let check = judged.decided_by.unwrap_or_default();
        match judged.verdict {
            Verdict::Allow => Answer::Accepted,
            Verdict::Block { reason } | Verdict::Rewrite { reason, .. } => Answer::Again(format!(
                "Your answer was not accepted by check {check}: {reason}"
            )),
            Verdict::RequireApproval { prompt } => Answer::End(Stop::Guardrail {
                check,
                reason: no_approval(&prompt),
            }),
            Verdict::Terminate { reason } => Answer::End(Stop::Guardrail { check, reason }),
        }
    }
}

/// Only a tool call can wait for a person. Anywhere else a request for
/// approval is a refusal that says so.
pub(super) fn no_approval(prompt: &str) -> String {
    format!("approval is needed ({prompt}) and cannot be asked for at this point")
}

/// What the checks decided about the agent's answer.
pub(super) enum Answer {
    Accepted,
    /// The answer is refused, not the session: the model is told why and
    /// tries again.
    Again(String),
    End(Stop),
}
