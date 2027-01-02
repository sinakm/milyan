//! Keeps the history of an agent inside the context window of its model.

use crate::Result;
use crate::context::budget::rough_count;
use crate::context::compaction::{self, Compaction, Strategy};
use crate::context::{ContextLimits, ContextStore, TokenBudget};
use crate::engine::checks::Checks;
use crate::engine::model_executor::{ModelExecutor, Text};
use crate::engine::observer::Observer;
use crate::engine::session::Stop;
use crate::engine::{AgentId, Message, Role, ToolDef, count};
use crate::guardrails::GuardEvent;
use crate::providers::ModelRequest;
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::{AttrValue, SpanId, Telemetry};

/// The most tokens a summary of old messages may have.
const SUMMARY_OUTPUT_TOKENS: u32 = 4000;

/// Decides what of one agent's history goes into the next request.
#[derive(Clone, Copy)]
pub(super) struct ContextManager<'a> {
    pub agent: &'a AgentId,
    /// The system prompt, which takes its share of the window.
    pub system: Option<&'a str>,
    pub store: &'a dyn ContextStore,
    /// `None`: the history is never shrunk.
    pub limits: Option<ContextLimits>,
    /// Writes the summaries.
    pub executor: ModelExecutor<'a>,
    pub checks: Checks<'a>,
    pub telemetry: &'a dyn Telemetry,
    pub observer: &'a dyn Observer,
}

impl ContextManager<'_> {
    /// The messages for the next request, shrunk when they would take more
    /// of the context window than the limits allow. The inner `Err` ends
    /// the session.
    pub async fn fit(
        &self,
        tools: &[ToolDef],
        step_span: SpanId,
        metrics: &mut SessionMetrics,
    ) -> Result<std::result::Result<Vec<Message>, Stop>> {
        let agent = self.agent;
        let Some(limits) = self.limits else {
            let all = TokenBudget {
                max_input_tokens: u64::MAX,
            };
            return Ok(Ok(self.store.build(agent, all).await?));
        };
        // The system prompt and the tool definitions take their share of
        // the window first.
        let overhead = compaction::rough_overhead(self.system, tools);
        let allowed = limits.window_tokens / 100 * u64::from(limits.compact_at_percent);
        let budget = TokenBudget {
            max_input_tokens: self
                .executor
                .tokens
                .to_rough(allowed)
                .saturating_sub(overhead),
        };
        let mut messages = self.store.build(agent, budget).await?;
        let estimate =
            |messages: &[Message]| self.executor.tokens.scale(rough_count(messages) + overhead);
        let report = |compaction: Compaction| {
            self.observer.compacted(&compaction);
            let attribute = |name, value| self.telemetry.set_attribute(step_span, name, value);
            attribute(
                "milyan.context.compaction",
                AttrValue::Str(compaction.strategy.label().into()),
            );
            attribute(
                "milyan.context.tokens_before",
                count(compaction.tokens_before),
            );
            attribute(
                "milyan.context.tokens_after",
                count(compaction.tokens_after),
            );
        };

        if let Some((cleared, changed)) = compaction::clear_old_results(&messages, budget) {
            report(Compaction {
                strategy: Strategy::DropOldToolResults,
                changed,
                tokens_before: estimate(&messages),
                tokens_after: estimate(&cleared),
            });
            self.store.replace(agent, cleared.clone()).await?;
            messages = cleared;
        }
        if !limits.summarise || rough_count(&messages) <= budget.max_input_tokens {
            return Ok(Ok(messages));
        }
        let Some(cut) = compaction::summary_cut(&messages, budget) else {
            return Ok(Ok(messages));
        };

        // The transcript must fit the window of the model that reads it.
        let room = self.executor.tokens.to_rough(allowed).saturating_mul(4);
        let mut request = ModelRequest {
            model: self.executor.model.to_string(),
            system: Some(compaction::SUMMARY_SYSTEM.to_string()),
            messages: vec![Message::text(
                Role::User,
                compaction::transcript(
                    &messages[..cut],
                    usize::try_from(room).unwrap_or(usize::MAX),
                ),
            )],
            tools: Vec::new(),
            max_output_tokens: Some(SUMMARY_OUTPUT_TOKENS),
        };
        self.executor.fit_budget(&mut request);
        if let Some(stop) = self.checks.refused(&GuardEvent::ModelCall(&request)).await {
            return Ok(Err(stop));
        }
        let summary = self
            .executor
            .call(request, step_span, metrics, Text::Internal)
            .await?
            .text;
        if summary.trim().is_empty() {
            // Nothing to put in the place of the old messages. Go on with
            // what there is; the endpoint decides whether it fits.
            return Ok(Ok(messages));
        }
        let summarised =
            compaction::with_summary(&compaction::task_of(&messages), &summary, &messages[cut..]);
        report(Compaction {
            strategy: Strategy::Summarise,
            changed: cut,
            tokens_before: estimate(&messages),
            tokens_after: estimate(&summarised),
        });
        self.store.replace(agent, summarised.clone()).await?;
        Ok(Ok(summarised))
    }
}
