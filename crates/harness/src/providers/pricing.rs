//! Prices per model, used to turn token counts into cost.

use std::collections::HashMap;

use crate::engine::Usage;

const TOKENS_PER_MTOK: u128 = 1_000_000;

/// Price of one model, in millionths of a US dollar per million tokens.
/// Whole numbers avoid rounding drift when thousands of calls are summed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub input_micro_usd_per_mtok: u64,
    /// Tokens read from the provider's prompt cache.
    pub cached_input_micro_usd_per_mtok: u64,
    /// Tokens written to the provider's prompt cache.
    pub cache_write_micro_usd_per_mtok: u64,
    pub output_micro_usd_per_mtok: u64,
}

/// Prices by model id.
#[derive(Debug, Clone, Default)]
pub struct PriceTable {
    prices: HashMap<String, Price>,
}

impl PriceTable {
    /// An empty table: every model's cost is unknown.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the price of a model, replacing any earlier one.
    pub fn insert(&mut self, model: impl Into<String>, price: Price) {
        self.prices.insert(model.into(), price);
    }

    pub fn price(&self, model: &str) -> Option<Price> {
        self.prices.get(model).copied()
    }

    /// Cost of one call in millionths of a US dollar, rounded to the nearest
    /// one, or `None` when the model has no price. An unknown cost is
    /// reported as unknown, never as 0.
    pub fn cost_micro_usd(&self, model: &str, usage: Usage) -> Option<u64> {
        let price = self.price(model)?;
        // tokens x price can pass u64 for a very long session; u128 cannot
        // overflow here.
        let part = |tokens: u64, per_mtok: u64| u128::from(tokens) * u128::from(per_mtok);
        let total = part(usage.input_tokens, price.input_micro_usd_per_mtok)
            + part(
                usage.cached_input_tokens,
                price.cached_input_micro_usd_per_mtok,
            )
            + part(
                usage.cache_write_input_tokens,
                price.cache_write_micro_usd_per_mtok,
            )
            + part(usage.output_tokens, price.output_micro_usd_per_mtok);
        let rounded = (total + TOKENS_PER_MTOK / 2) / TOKENS_PER_MTOK;
        Some(u64::try_from(rounded).unwrap_or(u64::MAX))
    }
}
