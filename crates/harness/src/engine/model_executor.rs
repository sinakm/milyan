//! Calls the model: waits for the rate limiter, holds the estimate against
//! the budget, collects the streamed reply and counts what it used.

use std::time::Instant;

use futures_util::StreamExt;

use crate::context::budget::TokenCounter;
use crate::engine::observer::Observer;
use crate::engine::{ContentBlock, StopReason, ToolCall, Usage, count};
use crate::guardrails::Record;
use crate::guardrails::pipeline::Pipeline;
use crate::providers::limiter::RateLimiter;
use crate::providers::pricing::PriceTable;
use crate::providers::{ASSUMED_OUTPUT_TOKENS, Estimate, ModelEvent, ModelProvider, ModelRequest};
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::otlp::ERROR_ATTRIBUTE;
use crate::telemetry::{AttrValue, SpanId, SpanKind, Telemetry};
use crate::{Error, Result};

/// The shortest reply worth a model call. With less left the budget check
/// refuses the call.
const LEAST_REPLY_TOKENS: u32 = 256;

/// What becomes of the text of a reply while it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Text {
    /// The agent's own words, shown as they come.
    Live,
    /// The agent's own words, held back: a check may refuse them.
    Held,
    /// A summary for the history. Nobody sees it.
    Internal,
}

/// The estimate of a running model call, given back to the budget when the
/// call fails or is dropped before its end.
struct Booked<'a> {
    executor: &'a ModelExecutor<'a>,
    estimate: Estimate,
    settled: bool,
}

impl Booked<'_> {
    fn settle(&mut self, usage: Option<Usage>) {
        self.settled = true;
        let executor = self.executor;
        executor.guardrails.record(&Record::ModelCall {
            model: executor.model,
            estimate: self.estimate,
            usage,
            cost_micro_usd: usage
                .and_then(|usage| executor.prices.cost_micro_usd(executor.model, usage)),
        });
    }
}

impl Drop for Booked<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(None);
        }
    }
}

/// One model reply, collected from its stream.
pub(super) struct Reply {
    /// All text of the reply, joined.
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// Every block of the reply in the order it arrived. This, not `text`
    /// and `calls`, goes into the history: some dialects reject a reply that
    /// comes back reordered.
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
}

/// Makes the model calls of one agent.
#[derive(Clone, Copy)]
pub(super) struct ModelExecutor<'a> {
    /// Model id as the endpoint knows it.
    pub model: &'a str,
    pub provider: &'a dyn ModelProvider,
    pub limiter: &'a RateLimiter,
    pub tokens: &'a TokenCounter,
    pub guardrails: &'a Pipeline,
    pub prices: &'a PriceTable,
    pub telemetry: &'a dyn Telemetry,
    pub observer: &'a dyn Observer,
}

impl ModelExecutor<'_> {
    /// Lowers the longest reply the request allows to what the budget has
    /// room for. `Some` is the new limit, when it is lower.
    pub fn fit_budget(&self, request: &mut ModelRequest) -> Option<u32> {
        let wanted = request.max_output_tokens.unwrap_or(ASSUMED_OUTPUT_TOKENS);
        let room = u32::try_from(self.guardrails.output_room(request)?).unwrap_or(u32::MAX);
        if room >= wanted {
            return None;
        }
        let limit = room.max(LEAST_REPLY_TOKENS.min(wanted));
        request.max_output_tokens = Some(limit);
        Some(limit)
    }

    /// Sends one request, which the checks have allowed, and collects the
    /// streamed reply.
    pub async fn call(
        &self,
        request: ModelRequest,
        step_span: SpanId,
        metrics: &mut SessionMetrics,
        how: Text,
    ) -> Result<Reply> {
        let own_reply = how != Text::Internal;
        let mut booked = Booked {
            executor: self,
            estimate: request.estimate(),
            settled: false,
        };
        let span = self.telemetry.start_span(
            SpanKind::ModelCall,
            &format!("chat {}", self.model),
            Some(step_span),
        );
        let text = |value: &str| AttrValue::Str(value.to_string());
        self.telemetry
            .set_attribute(span, "gen_ai.operation.name", text("chat"));
        self.telemetry
            .set_attribute(span, "gen_ai.request.model", text(self.model));
        self.telemetry
            .set_attribute(span, "milyan.endpoint", text(self.provider.name()));
        // Held until the reply is complete, so the limiter counts this
        // call as in flight for its whole length.
        let Estimate {
            input_tokens: estimated_input,
            output_tokens: allowed_output,
        } = booked.estimate;
        // An agent's reply is rarely near its limit. Booking the limit would
        // hold back other calls for tokens that nobody uses.
        let permit = self
            .limiter
            .acquire(estimated_input + if own_reply { 0 } else { allowed_output })
            .await;
        metrics.rate_limit_wait += permit.waited();
        self.telemetry.set_attribute(
            span,
            "milyan.rate_limit.wait_ms",
            count(u64::try_from(permit.waited().as_millis()).unwrap_or(u64::MAX)),
        );
        let started = Instant::now();
        let reply = async {
            let mut stream = self.provider.stream(request).await?;
            let mut text = String::new();
            let mut calls = Vec::new();
            let mut content = Vec::new();
            while let Some(event) = stream.next().await {
                match event? {
                    ModelEvent::TextDelta(delta) => {
                        if how == Text::Live {
                            self.observer.text(&delta);
                        }
                        text.push_str(&delta);
                        // Pieces of one text block arrive in a row.
                        if let Some(ContentBlock::Text(last)) = content.last_mut() {
                            last.push_str(&delta);
                        } else if !delta.is_empty() {
                            content.push(ContentBlock::Text(delta));
                        }
                    }
                    ModelEvent::ToolCall(call) => {
                        content.push(ContentBlock::ToolCall(call.clone()));
                        calls.push(call);
                    }
                    ModelEvent::Opaque(block) => content.push(ContentBlock::Opaque(block)),
                    ModelEvent::Done { stop_reason, usage } => {
                        return Ok((
                            Reply {
                                text,
                                calls,
                                content,
                                stop_reason,
                            },
                            usage,
                        ));
                    }
                }
            }
            Err(Error::Model(
                "the reply stream ended without a result".into(),
            ))
        }
        .await;
        let took = started.elapsed();
        let usage = reply.as_ref().ok().map(|(_, usage)| *usage);
        booked.settle(usage);
        match &reply {
            Ok((reply, usage)) => {
                // A summary's request is one block of text, unlike the
                // requests the count is for.
                if own_reply {
                    self.tokens.calibrate(
                        estimated_input,
                        usage.input_tokens
                            + usage.cached_input_tokens
                            + usage.cache_write_input_tokens,
                    );
                }
                // The estimate gives way to what the endpoint counted.
                permit.settle(
                    usage.input_tokens
                        + usage.cached_input_tokens
                        + usage.cache_write_input_tokens
                        + usage.output_tokens,
                );
                let cost = self.prices.cost_micro_usd(self.model, *usage);
                metrics.record_model_call(*usage, cost, took);
                self.telemetry.set_attribute(
                    span,
                    "gen_ai.usage.input_tokens",
                    count(usage.input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.usage.cached_input_tokens",
                    count(usage.cached_input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.usage.cache_write_input_tokens",
                    count(usage.cache_write_input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "gen_ai.usage.output_tokens",
                    count(usage.output_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.tool_calls_requested",
                    count(reply.calls.len() as u64),
                );
                if let Some(cost) = cost {
                    self.telemetry
                        .set_attribute(span, "milyan.cost_micro_usd", count(cost));
                }
            }
            Err(_) => {
                self.telemetry
                    .set_attribute(span, ERROR_ATTRIBUTE, text("model_call_failed"))
            }
        }
        self.telemetry.end_span(span);
        reply.map(|(reply, _)| reply)
    }
}
