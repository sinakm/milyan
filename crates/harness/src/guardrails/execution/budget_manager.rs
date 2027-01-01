//! Budgets: tokens, money and time for one session.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::engine::{CallContext, Usage};
use crate::guardrails::policy::Budget;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};
use crate::providers::pricing::PriceTable;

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

    /// What the estimate of a call costs: its tokens at the model's input
    /// price. 0 for a model without a price.
    fn estimated_cost(&self, model: &str, tokens: u64) -> u64 {
        let usage = Usage {
            input_tokens: tokens,
            ..Usage::default()
        };
        self.prices.cost_micro_usd(model, usage).unwrap_or(0)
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
    fn reserve(&self, model: &str, tokens: u64) -> Result<(), String> {
        if let Some(reason) = self.out_of_time() {
            return Err(reason);
        }
        let cost = self.estimated_cost(model, tokens);
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        let held = used.tokens + used.reserved_tokens;
        if held.saturating_add(tokens) > self.budget.max_tokens {
            return Err(format!(
                "tokens: {held} of {} are used and the next model call needs about {tokens}",
                self.budget.max_tokens
            ));
        }
        let max = self.budget.max_micro_usd();
        let held = used.micro_usd + used.reserved_micro_usd;
        if held.saturating_add(cost) > max {
            return Err(format!(
                "money: {} of {} US dollars are used and the next model call costs at least {}",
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
    fn settle(&self, model: &str, estimate: u64, usage: Option<Usage>, cost: Option<u64>) {
        let estimated_cost = self.estimated_cost(model, estimate);
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.reserved_tokens = used.reserved_tokens.saturating_sub(estimate);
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
                .reserve(&request.model, request.estimated_tokens())
                .err(),
            _ => self.ledger.out_of_time(),
        };
        match refused {
            Some(reason) => Verdict::Terminate { reason },
            None => Verdict::Allow,
        }
    }

    fn record(&self, record: &Record<'_>) {
        // Both instances hear of every call; one of them books it.
        if self.hook != HookPoint::ModelCall {
            return;
        }
        if let Record::ModelCall {
            model,
            estimated_tokens,
            usage,
            cost_micro_usd,
        } = record
        {
            self.ledger
                .settle(model, *estimated_tokens, *usage, *cost_micro_usd);
        }
    }
}
