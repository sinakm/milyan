//! Context: what each agent sends to the model, inside a token budget.

pub mod budget;
pub mod compaction;
pub mod shared_state;
pub mod store;

use async_trait::async_trait;

use crate::Result;
use crate::engine::{AgentId, Message};

/// The most input tokens the messages of a request may use, in the rough
/// count of [`budget::rough_count`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBudget {
    pub max_input_tokens: u64,
}

/// When a session shrinks its history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimits {
    /// The model's context window, in tokens.
    pub window_tokens: u64,
    /// The share of the window, in percent, at which the history is shrunk.
    pub compact_at_percent: u8,
    /// Whether a model may be asked for a summary when clearing old tool
    /// results is not enough.
    pub summarise: bool,
}

/// Holds each agent's history and builds its next model input.
#[async_trait]
pub trait ContextStore: Send + Sync {
    /// Records a message in the agent's history.
    async fn append(&self, agent: &AgentId, message: Message) -> Result<()>;

    /// The messages to send on the agent's next step. A store that can
    /// shrink a history on its own does so here, to the budget. The session
    /// shrinks what is still too large and gives it back with `replace`.
    async fn build(&self, agent: &AgentId, budget: TokenBudget) -> Result<Vec<Message>>;

    /// Puts a shrunk history in the place of the agent's history.
    async fn replace(&self, agent: &AgentId, messages: Vec<Message>) -> Result<()>;
}
