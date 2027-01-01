//! Guardrails: checks that run at fixed points of every turn.

pub mod execution;
pub mod input;
pub mod judge;
pub mod output;
pub mod pipeline;
pub mod policy;

use std::sync::Arc;

use async_trait::async_trait;

use crate::engine::{CallContext, ToolCall, ToolResult, Usage};
use crate::guardrails::judge::Judge;
use crate::guardrails::policy::Policy;
use crate::providers::pricing::PriceTable;
use crate::providers::{Estimate, ModelRequest};

/// The four points of a turn where checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookPoint {
    /// Text is about to enter the context.
    Input,
    /// A model call is about to be sent.
    ModelCall,
    /// A tool call is about to run.
    ToolCall,
    /// The agent is about to end its turn.
    Output,
}

/// What a check is asked to judge. Borrows its data; checks never own it.
#[derive(Debug, Clone, Copy)]
pub enum GuardEvent<'a> {
    /// The task, before the agent sees it.
    Input(&'a str),
    /// What a tool returned, before the agent sees it. A verdict other
    /// than allow keeps the text from the agent.
    ToolResult {
        call: &'a ToolCall,
        result: &'a ToolResult,
    },
    ModelCall(&'a ModelRequest),
    ToolCall(&'a ToolCall),
    Output(&'a str),
}

impl GuardEvent<'_> {
    /// The hook point this event belongs to.
    pub fn hook(&self) -> HookPoint {
        match self {
            Self::Input(_) | Self::ToolResult { .. } => HookPoint::Input,
            Self::ModelCall(_) => HookPoint::ModelCall,
            Self::ToolCall(_) => HookPoint::ToolCall,
            Self::Output(_) => HookPoint::Output,
        }
    }
}

/// Something that happened in the session, told to every check after the
/// fact. Checks that count or compare keep what they need from it.
#[derive(Debug, Clone, Copy)]
pub enum Record<'a> {
    /// A model call ended. `usage` is `None` when it failed.
    ModelCall {
        model: &'a str,
        /// The estimate the call's request was checked with.
        estimate: Estimate,
        usage: Option<Usage>,
        /// `None` when the model has no price or the call failed.
        cost_micro_usd: Option<u64>,
    },
    /// An agent was given this task.
    Task {
        /// The agent: depth 0 is the main agent with the user's task.
        ctx: &'a CallContext,
        text: &'a str,
    },
    /// A tool call ran and gave this result.
    ToolResult {
        call: &'a ToolCall,
        result: &'a ToolResult,
    },
    /// What is known about a tool of the session, told once at the start.
    Tool {
        name: &'a str,
        /// The tool's server says that a repeated call acts again: the
        /// tool is neither read-only nor idempotent.
        acts_each_time: bool,
    },
}

/// The outcome of one check.
///
/// The engine matches on this without a wildcard arm, so adding a variant
/// fails the build until every caller handles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Go ahead.
    Allow,
    /// Do not go ahead; give the model the reason and let it continue.
    Block { reason: String },
    /// Go ahead with `text` in place of the text that was checked. Only a
    /// check on what a tool returned can ask for this; anywhere else it
    /// counts as `Block`.
    Rewrite { text: String, reason: String },
    /// Pause until a person approves or refuses.
    RequireApproval { prompt: String },
    /// End the session.
    Terminate { reason: String },
}

/// One check.
#[async_trait]
pub trait Guardrail: Send + Sync {
    /// Name used in policy files and telemetry.
    fn name(&self) -> &str;

    /// The hook point this check runs at.
    fn hook(&self) -> HookPoint;

    /// Judges one event. A check cannot fail: if it cannot decide, it returns
    /// the verdict its policy sets for that case.
    async fn check(&self, event: &GuardEvent<'_>, ctx: &CallContext) -> Verdict;

    /// The longest reply, in tokens, that this check would let the request
    /// have. `None`: as long as it likes.
    fn output_room(&self, _request: &ModelRequest) -> Option<u64> {
        None
    }

    /// Whether this check can refuse anything as it is set up. While a check
    /// on the output can, the session shows no text before its verdict.
    fn can_refuse(&self) -> bool {
        true
    }

    /// Hears what happened in the session. Does nothing by default.
    fn record(&self, _record: &Record<'_>) {}
}

/// The name of every check the harness ships, each once.
pub const CHECK_NAMES: [&str; 12] = [
    input::sensitive_data::NAME,
    input::injection_detector::NAME,
    execution::budget_manager::NAME,
    execution::tool_policy::NAME,
    execution::circuit_breaker::NAME,
    execution::loop_detector::NAME,
    execution::idempotency::NAME,
    execution::approval_gate::NAME,
    output::test_integrity::NAME,
    output::data_leakage::NAME,
    output::completion_verifier::NAME,
    output::objective_drift::NAME,
];

/// Every check the harness ships, for one session, without a judge: the
/// model-based checks are there and let everything pass.
pub fn all_checks(policy: &Policy, prices: &PriceTable) -> Vec<Arc<dyn Guardrail>> {
    all_checks_with(policy, prices, None)
}

/// Every check the harness ships, for one session, in the order the
/// pipeline runs them: deterministic checks before model-based ones at each
/// hook point, so cheap checks gate expensive ones. The budget check appears
/// twice, once per hook point it guards.
///
/// Some checks count what the session does, so each session needs a list of
/// its own. `judge` is the model the model-based checks ask; a session has
/// one of its own too.
pub fn all_checks_with(
    policy: &Policy,
    prices: &PriceTable,
    judge: Option<Arc<Judge>>,
) -> Vec<Arc<dyn Guardrail>> {
    use execution::budget_manager::{self, BudgetManager, Ledger};
    let ledger = Ledger::new(policy.budget.clone(), prices.clone());
    if let Some(judge) = &judge
        && policy.check_enabled(budget_manager::NAME)
    {
        judge.pay_from(ledger.clone());
    }
    let tools = &policy.tools;
    let review = output::review::Review::new(judge.clone(), &policy.judge);
    vec![
        // Input
        Arc::new(input::sensitive_data::SensitiveData),
        Arc::new(input::injection_detector::InjectionDetector::new(
            judge,
            &policy.judge,
        )),
        // Model call
        Arc::new(BudgetManager::new(HookPoint::ModelCall, ledger.clone())),
        // Tool call
        Arc::new(execution::tool_policy::ToolPolicy::new(tools.clone())),
        Arc::new(BudgetManager::new(HookPoint::ToolCall, ledger)),
        Arc::new(execution::circuit_breaker::CircuitBreaker::default()),
        Arc::new(execution::loop_detector::LoopDetector::default()),
        Arc::new(execution::idempotency::Idempotency::default()),
        Arc::new(execution::approval_gate::ApprovalGate::new(tools.clone())),
        // Output
        Arc::new(output::test_integrity::TestIntegrity),
        Arc::new(output::data_leakage::DataLeakage),
        Arc::new(output::completion_verifier::CompletionVerifier::new(
            review.clone(),
        )),
        Arc::new(output::objective_drift::ObjectiveDrift::new(review)),
    ]
}

/// The checks that ask the judge.
pub const JUDGED_CHECKS: [&str; 3] = [
    input::injection_detector::NAME,
    output::completion_verifier::NAME,
    output::objective_drift::NAME,
];
