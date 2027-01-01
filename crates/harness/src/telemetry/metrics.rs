//! Running totals for one session: tokens, cost, calls and time.

use std::time::Duration;

use crate::engine::Usage;
use crate::guardrails::judge::JudgeTotals;

/// Totals for one session. The bench report reads these at the end of a run.
///
/// Plain data: the engine owns one and updates it after every call. A
/// subagent has its own, which is added to its parent's when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionMetrics {
    pub usage: Usage,
    /// Cost of the priced calls, in millionths of a US dollar.
    pub cost_micro_usd: u64,
    pub model_calls: u64,
    /// Model calls whose model has no price. Above 0, the cost is not known.
    pub unpriced_model_calls: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    /// Time spent waiting for the model, from the moment the request left.
    pub model_time: Duration,
    /// Time model calls were held back by the endpoint's rate limits.
    pub rate_limit_wait: Duration,
    /// Time spent running tools.
    pub tool_time: Duration,
    /// Subagents started, at every depth.
    pub subagents: u64,
    /// Calls of the judge model, made by the model-based checks. Their
    /// tokens, cost and time are in the totals above; these fields say how
    /// much of the totals they are.
    pub judge_calls: u64,
    /// Calls of the judge that gave no usable answer.
    pub judge_failed: u64,
    /// Tokens the judge used, in and out.
    pub judge_tokens: u64,
}

impl SessionMetrics {
    /// Adds one finished model call. `cost_micro_usd` is `None` when the
    /// price table has no entry for the model.
    pub fn record_model_call(&mut self, usage: Usage, cost_micro_usd: Option<u64>, took: Duration) {
        self.usage.add(usage);
        match cost_micro_usd {
            Some(cost) => self.cost_micro_usd += cost,
            None => self.unpriced_model_calls += 1,
        }
        self.model_calls += 1;
        self.model_time += took;
    }

    /// Adds everything the judge did in the session. `cost_micro_usd` is
    /// `None` when the judge's model has no price.
    pub fn record_judge(&mut self, totals: JudgeTotals, cost_micro_usd: Option<u64>) {
        if totals.calls == 0 {
            return;
        }
        let usage = totals.usage;
        self.usage.add(usage);
        match cost_micro_usd {
            Some(cost) => self.cost_micro_usd += cost,
            None => self.unpriced_model_calls += totals.calls,
        }
        self.model_calls += totals.calls;
        self.model_time += totals.time;
        self.judge_calls += totals.calls;
        self.judge_failed += totals.failed;
        self.judge_tokens += usage.input_tokens
            + usage.cached_input_tokens
            + usage.cache_write_input_tokens
            + usage.output_tokens;
    }

    /// The session's cost, or `None` when any call had no price. A partial
    /// sum would read as a cheap session, so it is not reported.
    pub fn cost(&self) -> Option<u64> {
        (self.unpriced_model_calls == 0).then_some(self.cost_micro_usd)
    }

    /// Adds the totals of a subagent, or of a call that ran beside others.
    pub fn merge(&mut self, other: &SessionMetrics) {
        self.usage.add(other.usage);
        self.cost_micro_usd += other.cost_micro_usd;
        self.model_calls += other.model_calls;
        self.unpriced_model_calls += other.unpriced_model_calls;
        self.tool_calls += other.tool_calls;
        self.tool_errors += other.tool_errors;
        self.model_time += other.model_time;
        self.rate_limit_wait += other.rate_limit_wait;
        self.tool_time += other.tool_time;
        self.subagents += other.subagents;
        self.judge_calls += other.judge_calls;
        self.judge_failed += other.judge_failed;
        self.judge_tokens += other.judge_tokens;
    }

    /// Adds one finished tool call.
    pub fn record_tool_call(&mut self, is_error: bool, took: Duration) {
        self.tool_calls += 1;
        if is_error {
            self.tool_errors += 1;
        }
        self.tool_time += took;
    }
}
