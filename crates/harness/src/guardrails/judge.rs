//! The judge: a second model that the model-based checks ask.
//!
//! A check gives it a fixed question and the text to judge, and gets one
//! JSON object back. The judge has no tools and keeps no history, so text
//! it reads cannot make it act. Its calls are paid from the budget of the
//! session, like the calls of the main model: a question the budget has no
//! room for is not asked.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::Value;

use crate::engine::{Message, Role, Usage};
use crate::guardrails::execution::budget_manager::Ledger;
use crate::providers::limiter::RateLimiter;
use crate::providers::{Estimate, ModelEvent, ModelProvider, ModelRequest};

/// The name of the config's model entry that judges.
pub const MODEL_ENTRY: &str = "judge";

/// The most tokens one answer of the judge may have. The answer is one
/// small JSON object; the rest is room for a model that reasons first.
const OUTPUT_TOKENS: u32 = 1500;

/// How long one question may take.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);

/// Everything the judge did in one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JudgeTotals {
    /// Questions asked, failed ones included.
    pub calls: u64,
    /// Questions with no usable answer: the budget had no room, the
    /// endpoint failed, the time ran out, or the answer was not the JSON
    /// object asked for.
    pub failed: u64,
    pub usage: Usage,
    pub time: Duration,
}

/// What one question has set aside in the session's budget. It goes back
/// when the question ends, also when nobody waits for the answer any more.
struct Booked<'a> {
    ledger: &'a Ledger,
    model: &'a str,
    estimate: Estimate,
    usage: Option<Usage>,
}

impl Drop for Booked<'_> {
    fn drop(&mut self) {
        let cost = self
            .usage
            .and_then(|usage| self.ledger.cost(self.model, usage));
        self.ledger
            .settle(self.model, self.estimate, self.usage, cost);
    }
}

/// A model that answers the questions of checks.
pub struct Judge {
    provider: Arc<dyn ModelProvider>,
    limiter: RateLimiter,
    model: String,
    timeout: Duration,
    /// The budget of the session. Empty when the policy has the budget
    /// check switched off.
    ledger: OnceLock<Arc<Ledger>>,
    totals: Mutex<JudgeTotals>,
}

impl Judge {
    /// A judge on the model `model` of `provider`, for one session.
    pub fn new(provider: Arc<dyn ModelProvider>, limiter: RateLimiter, model: &str) -> Arc<Self> {
        Arc::new(Self {
            provider,
            limiter,
            model: model.to_string(),
            timeout: DEFAULT_TIMEOUT,
            ledger: OnceLock::new(),
            totals: Mutex::default(),
        })
    }

    /// Pays every question from `ledger` from now on. A judge serves one
    /// session, so a second budget is ignored.
    pub(crate) fn pay_from(&self, ledger: Arc<Ledger>) {
        let _ = self.ledger.set(ledger);
    }

    /// Model id as the endpoint knows it.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Everything the judge did so far.
    pub fn totals(&self) -> JudgeTotals {
        *self.lock_totals()
    }

    fn lock_totals(&self) -> std::sync::MutexGuard<'_, JudgeTotals> {
        self.totals.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks one question. `instructions` is the check's own fixed text;
    /// `material` is what to judge, already fenced. `Ok` holds the JSON
    /// object of the answer; `Err` says why there is none.
    pub async fn ask(&self, instructions: &str, material: String) -> Result<Value, String> {
        let request = ModelRequest {
            model: self.model.clone(),
            system: Some(instructions.to_string()),
            messages: vec![Message::text(Role::User, material)],
            tools: Vec::new(),
            max_output_tokens: Some(OUTPUT_TOKENS),
        };
        let estimate = request.estimate();
        let mut booked = None;
        if let Some(ledger) = self.ledger.get() {
            if let Err(reason) = ledger.reserve(&self.model, estimate) {
                let mut totals = self.lock_totals();
                totals.calls += 1;
                totals.failed += 1;
                return Err(format!("the budget has no room for the question: {reason}"));
            }
            booked = Some(Booked {
                ledger,
                model: &self.model,
                estimate,
                usage: None,
            });
        }
        let permit = self.limiter.acquire(estimate.total()).await;
        let started = Instant::now();
        let reply = tokio::time::timeout(self.timeout, async {
            let mut stream = self
                .provider
                .stream(request)
                .await
                .map_err(|error| error.to_string())?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event.map_err(|error| error.to_string())? {
                    ModelEvent::TextDelta(delta) => text.push_str(&delta),
                    ModelEvent::ToolCall(_) | ModelEvent::Opaque(_) => {}
                    ModelEvent::Done { usage, .. } => return Ok((text, usage)),
                }
            }
            Err("the reply stream ended without a result".to_string())
        })
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "no answer within {} seconds",
                self.timeout.as_secs()
            ))
        });
        let took = started.elapsed();
        let usage = reply.as_ref().ok().map(|(_, usage)| *usage);
        if let Some(usage) = usage {
            permit.settle(
                usage.input_tokens
                    + usage.cached_input_tokens
                    + usage.cache_write_input_tokens
                    + usage.output_tokens,
            );
        }
        if let Some(booked) = &mut booked {
            booked.usage = usage;
        }
        let answer = reply.and_then(|(text, _)| {
            json_object(&text).ok_or_else(|| "the answer was not a JSON object".to_string())
        });
        let mut totals = self.lock_totals();
        totals.calls += 1;
        totals.time += took;
        if let Some(usage) = usage {
            totals.usage.add(usage);
        }
        if answer.is_err() {
            totals.failed += 1;
        }
        answer
    }
}

/// The JSON object in `text`: from its first `{` to its last `}`. Models
/// put words or a code fence around the object more often than not.
pub fn json_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let value: Value = serde_json::from_str(text.get(start..=end)?).ok()?;
    value.is_object().then_some(value)
}

/// A boolean field of the judge's answer. `None` when it is missing or is
/// not a boolean: such an answer is not one to act on.
pub fn flag(answer: &Value, key: &str) -> Option<bool> {
    answer.get(key)?.as_bool()
}

/// A text field of the judge's answer, cut to a length fit for a reason.
pub fn reason(answer: &Value) -> String {
    let text = answer.get("reason").and_then(Value::as_str).unwrap_or("");
    let text = text.trim();
    if text.is_empty() {
        return "no reason given".to_string();
    }
    text.chars().take(400).collect()
}

/// Marks the start and the end of text the judge must treat as data. The
/// marks hold a number made anew for every question, so text cannot close
/// its own fence.
pub struct Fence(u64);

impl Fence {
    pub fn new() -> Self {
        Self(RandomState::new().build_hasher().finish())
    }

    /// `text` between marks named `label`.
    pub fn wrap(&self, label: &str, text: &str) -> String {
        let mark = format!("{label}-{:016x}", self.0);
        format!("<{mark}>\n{text}\n</{mark}>")
    }
}

impl Default for Fence {
    fn default() -> Self {
        Self::new()
    }
}
