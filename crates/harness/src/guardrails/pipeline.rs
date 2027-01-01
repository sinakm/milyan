//! The pipeline: runs the checks registered for a hook point, in order.

use std::sync::Arc;

use crate::engine::CallContext;
use crate::guardrails::judge::Judge;
use crate::guardrails::policy::Policy;
use crate::guardrails::{
    GuardEvent, Guardrail, HookPoint, Record, Verdict, all_checks, all_checks_with,
};
use crate::providers::ModelRequest;
use crate::providers::pricing::PriceTable;

/// What the pipeline decided for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub verdict: Verdict,
    /// Name of the check that gave a verdict other than `Allow`.
    pub decided_by: Option<String>,
    /// How many checks ran, including the one that decided.
    pub checks_run: usize,
}

/// An ordered list of checks.
#[derive(Clone)]
pub struct Pipeline {
    checks: Vec<Arc<dyn Guardrail>>,
    /// The model the model-based checks ask, when there is one.
    judge: Option<Arc<Judge>>,
}

impl Pipeline {
    /// A pipeline over the given checks, run in the given order.
    pub fn new(checks: Vec<Arc<dyn Guardrail>>) -> Self {
        Self {
            checks,
            judge: None,
        }
    }

    /// A pipeline for one session: the shipped checks the policy switches
    /// on, with the policy's limits.
    pub fn from_policy(policy: &Policy, prices: &PriceTable) -> Self {
        Self::new(
            all_checks(policy, prices)
                .into_iter()
                .filter(|check| policy.check_enabled(check.name()))
                .collect(),
        )
    }

    /// [`Pipeline::from_policy`] with the model that the model-based
    /// checks ask.
    pub fn from_policy_judged(policy: &Policy, prices: &PriceTable, judge: Arc<Judge>) -> Self {
        Self {
            checks: all_checks_with(policy, prices, Some(judge.clone()))
                .into_iter()
                .filter(|check| policy.check_enabled(check.name()))
                .collect(),
            judge: Some(judge),
        }
    }

    /// The judge of this session's checks.
    pub fn judge(&self) -> Option<&Arc<Judge>> {
        self.judge.as_ref()
    }

    /// Names of the registered checks, in run order.
    pub fn check_names(&self) -> Vec<&str> {
        self.checks.iter().map(|check| check.name()).collect()
    }

    /// Tells every check what happened.
    pub fn record(&self, record: &Record<'_>) {
        for check in &self.checks {
            check.record(record);
        }
    }

    /// Whether a check can refuse what the agent says.
    pub fn can_refuse_output(&self) -> bool {
        self.checks
            .iter()
            .any(|check| check.hook() == HookPoint::Output && check.can_refuse())
    }

    /// The longest reply every check would let the request have. `None`: no
    /// check limits it.
    pub fn output_room(&self, request: &ModelRequest) -> Option<u64> {
        self.checks
            .iter()
            .filter(|check| check.hook() == HookPoint::ModelCall)
            .filter_map(|check| check.output_room(request))
            .min()
    }

    /// Runs every check registered for the event's hook point. The first
    /// verdict other than `Allow` ends the run and is returned; later checks
    /// do not run.
    pub async fn run(&self, event: &GuardEvent<'_>, ctx: &CallContext) -> Outcome {
        let hook = event.hook();
        let mut checks_run = 0;
        for check in self.checks.iter().filter(|check| check.hook() == hook) {
            checks_run += 1;
            let verdict = check.check(event, ctx).await;
            if verdict != Verdict::Allow {
                return Outcome {
                    verdict,
                    decided_by: Some(check.name().to_string()),
                    checks_run,
                };
            }
        }
        Outcome {
            verdict: Verdict::Allow,
            decided_by: None,
            checks_run,
        }
    }
}
