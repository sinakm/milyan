//! Token counting: how much of the context window a list of messages uses.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::engine::{ContentBlock, Message};

/// Bytes of one block as the model receives them.
pub fn block_bytes(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text(text) => text.len(),
        ContentBlock::ToolCall(call) => call.name.len() + call.input.to_string().len(),
        ContentBlock::ToolResult(result) => result.content.len(),
        ContentBlock::Opaque(value) => value.to_string().len(),
    }
}

/// A first guess at the tokens in `bytes` of text: four bytes a token.
pub fn rough_tokens(bytes: usize) -> u64 {
    bytes as u64 / 4
}

/// The rough count of a list of messages.
pub fn rough_count(messages: &[Message]) -> u64 {
    rough_tokens(
        messages
            .iter()
            .flat_map(|message| &message.content)
            .map(block_bytes)
            .sum(),
    )
}

/// The least rough tokens a request must have before its real count is
/// taken as a measure. A tiny request says little about the ratio.
const LEAST_TO_LEARN_FROM: u64 = 200;

/// Estimates how many input tokens a request costs.
///
/// Each model family counts tokens its own way, and no endpoint this
/// harness talks to counts without a model call. So the counter starts from
/// a rough count, four bytes a token, and corrects it with what the
/// endpoint reported for the last request: the ratio between the two.
/// The estimate is used to decide when to shrink a history. It is never
/// reported as usage; usage is what the endpoint counted.
#[derive(Debug)]
pub struct TokenCounter {
    /// Real tokens for each 1000 rough tokens.
    per_mille: AtomicU64,
}

impl Default for TokenCounter {
    fn default() -> Self {
        Self {
            per_mille: AtomicU64::new(1000),
        }
    }
}

impl TokenCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The estimate for a rough count.
    pub fn scale(&self, rough: u64) -> u64 {
        rough.saturating_mul(self.per_mille.load(Ordering::Relaxed)) / 1000
    }

    /// The rough count that this many real tokens correspond to.
    pub fn to_rough(&self, tokens: u64) -> u64 {
        tokens.saturating_mul(1000) / self.per_mille.load(Ordering::Relaxed)
    }

    /// The estimate for a list of messages.
    pub fn count(&self, messages: &[Message]) -> u64 {
        self.scale(rough_count(messages))
    }

    /// Learns from one request: its rough count and the input tokens the
    /// endpoint counted for it.
    pub fn calibrate(&self, rough: u64, actual: u64) {
        if rough < LEAST_TO_LEARN_FROM || actual == 0 {
            return;
        }
        // Kept within bounds, so that one odd report cannot switch
        // compaction off or make it run at every step.
        let per_mille = (actual.saturating_mul(1000) / rough).clamp(250, 4000);
        self.per_mille.store(per_mille, Ordering::Relaxed);
    }
}
