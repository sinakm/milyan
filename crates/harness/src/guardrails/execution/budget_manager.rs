//! Budgets: tokens, money and time for one session.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::engine::{CallContext, Usage};
use crate::guardrails::policy::Budget;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};
use crate::providers::pricing::PriceTable;
use crate::providers::{Estimate, ModelRequest};

/// Name used in policy files and telemetry.
pub const NAME: &str = "budget_manager";

/// What one session has used, and what its running model calls are
/// expected to use.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Used {
    /// Every token the endpoint counted, in and out, cached or not.
    tokens: u64,
    micro_usd: u64,
    /// Estimates of the calls that have started and not ended.
    reserved_tokens: u64,
    reserved_micro_usd: u64,
}

/// The account of one session. Every agent of the session shares it, so
/// parallel agents cannot pass a limit together: each call sets its
/// estimate aside before it starts and gives it back when its real numbers
/// arrive.
#[derive(Debug)]
pub struct Ledger {
    budget: Budget,
    prices: PriceTable,
    started: Instant,
    used: Mutex<Used>,
}

impl Ledger {
    /// A new account. The time limit counts from now.
    pub fn new(budget: Budget, prices: PriceTable) -> Arc<Self> {
        Arc::new(Self {
            budget,
            prices,
            started: Instant::now(),
            used: Mutex::new(Used::default()),
        })
    }

    fn used(&self) -> std::sync::MutexGuard<'_, Used> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a call cost. `None` for a model without a price.
    pub(crate) fn cost(&self, model: &str, usage: Usage) -> Option<u64> {
        self.prices.cost_micro_usd(model, usage)
    }

    /// What the estimate of a call costs, input and output each at its own
    /// price. 0 for a model without a price.
    fn estimated_cost(&self, model: &str, estimate: Estimate) -> u64 {
        let usage = Usage {
            input_tokens: estimate.input_tokens,
            output_tokens: estimate.output_tokens,
            ..Usage::default()
        };
        self.prices.cost_micro_usd(model, usage).unwrap_or(0)
    }

    /// The longest reply, in tokens, that what is left can pay for after
    /// `input_tokens` of input.
    fn room(&self, model: &str, input_tokens: u64) -> u64 {
        let used = *self.used();
        let held = used.tokens + used.reserved_tokens;
        let tokens = self
            .budget
            .max_tokens
            .saturating_sub(held)
            .saturating_sub(input_tokens);
        let Some(price) = self.prices.price(model) else {
            return tokens;
        };
        if price.output_micro_usd_per_mtok == 0 {
            return tokens;
        }
        let input = self.estimated_cost(
            model,
            Estimate {
                input_tokens,
                output_tokens: 0,
            },
        );
        let held = used.micro_usd + used.reserved_micro_usd;
        // One millionth less, as the cost of a call is rounded.
        let money = self
            .budget
            .max_micro_usd()
            .saturating_sub(held)
            .saturating_sub(input)
            .saturating_sub(1);
        let paid = u128::from(money) * 1_000_000 / u128::from(price.output_micro_usd_per_mtok);
        tokens.min(u64::try_from(paid).unwrap_or(u64::MAX))
    }

    /// `Some(reason)` once the session has run for its time.
    fn out_of_time(&self) -> Option<String> {
        let limit = Duration::from_secs(u64::from(self.budget.timeout_minutes) * 60);
        (self.started.elapsed() >= limit).then(|| {
            format!(
                "time: the session has run for its {} minutes",
                self.budget.timeout_minutes
            )
        })
    }

    /// Sets the estimate of a model call aside, or says why the call may
    /// not start.
    pub(crate) fn reserve(&self, model: &str, estimate: Estimate) -> Result<(), String> {
        if let Some(reason) = self.out_of_time() {
            return Err(reason);
        }
        let tokens = estimate.total();
        let cost = self.estimated_cost(model, estimate);
        let mut used = self.used();
        let held = used.tokens + used.reserved_tokens;
        if held.saturating_add(tokens) > self.budget.max_tokens {
            return Err(format!(
                "tokens: {held} of {} are used and the next model call may use about {tokens}",
                self.budget.max_tokens
            ));
        }
        let max = self.budget.max_micro_usd();
        let held = used.micro_usd + used.reserved_micro_usd;
        if held.saturating_add(cost) > max {
            return Err(format!(
                "money: {} of {} US dollars are used and the next model call may cost about {}",
                dollars(held),
                dollars(max),
                dollars(cost)
            ));
        }
        used.reserved_tokens += tokens;
        used.reserved_micro_usd += cost;
        Ok(())
    }

    /// Gives the estimate of an ended call back and books what the call
    /// really used. A call that failed used nothing the harness knows of.
    pub(crate) fn settle(
        &self,
        model: &str,
        estimate: Estimate,
        usage: Option<Usage>,
        cost: Option<u64>,
    ) {
        let estimated_cost = self.estimated_cost(model, estimate);
        let mut used = self.used();
        used.reserved_tokens = used.reserved_tokens.saturating_sub(estimate.total());
        used.reserved_micro_usd = used.reserved_micro_usd.saturating_sub(estimated_cost);
        if let Some(usage) = usage {
            used.tokens += usage.input_tokens
                + usage.cached_input_tokens
                + usage.cache_write_input_tokens
                + usage.output_tokens;
        }
        used.micro_usd += cost.unwrap_or(0);
    }
}

/// Millionths of a dollar as dollars.
fn dollars(micro_usd: u64) -> String {
    format!("{:.4}", micro_usd as f64 / 1_000_000.0)
}

/// Ends a session that is out of tokens, money or time.
///
/// It runs at two hook points, so one instance is registered for each, both
/// on the session's one [`Ledger`]. Before a model call: all three limits,
/// with the call's own estimate counted in, so the call that would pass a
/// limit is not made. Before a tool call: time.
///
/// The estimate holds the longest reply the request allows, and the session
/// lowers that to what is left ([`Guardrail::output_room`]). So a reply
/// cannot pass a limit. Two things are still not exact: the input is
/// estimated from its length, and an `openai` endpoint is sent no limit
/// while more than [`crate::providers::ASSUMED_OUTPUT_TOKENS`] are left,
/// unless the config sets `maxOutputTokens` for the model.
///
/// The money limit needs a price for the model. Without one a call costs
/// nothing the harness can count, and only tokens and time are limited.
///
/// The limits on subagents (`maxSubagentDepth`, `maxParallelSubagents`)
/// are kept by the session, which starts the subagents. What a subagent
/// spends is counted here with the rest of the session.
///
/// Kind: deterministic.
#[derive(Debug, Clone)]
pub struct BudgetManager {
    hook: HookPoint,
    ledger: Arc<Ledger>,
}

impl BudgetManager {
    pub fn new(hook: HookPoint, ledger: Arc<Ledger>) -> Self {
        Self { hook, ledger }
    }
}

#[async_trait]
impl Guardrail for BudgetManager {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        self.hook
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        let refused = match event {
            GuardEvent::ModelCall(request) => self
                .ledger
                .reserve(&request.model, request.estimate())
                .err(),
            _ => self.ledger.out_of_time(),
        };
        match refused {
            Some(reason) => Verdict::Terminate { reason },
            None => Verdict::Allow,
        }
    }

    fn output_room(&self, request: &ModelRequest) -> Option<u64> {
        Some(
            self.ledger
                .room(&request.model, request.estimated_input_tokens()),
        )
    }

    fn record(&self, record: &Record<'_>) {
        // Both instances hear of every call; one of them books it.
        if self.hook != HookPoint::ModelCall {
            return;
        }
        if let Record::ModelCall {
            model,
            estimate,
            usage,
            cost_micro_usd,
        } = record
        {
            self.ledger
                .settle(model, *estimate, *usage, *cost_micro_usd);
        }
    }
}
