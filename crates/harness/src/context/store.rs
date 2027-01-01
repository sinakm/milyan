//! The context store the engine uses.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{ContextStore, TokenBudget};
use crate::Result;
use crate::engine::{AgentId, Message};

/// Keeps each agent's history in memory for the life of the session.
///
/// `build` returns the whole history and ignores the budget. The session
/// shrinks a history that is too large and stores the result with
/// `replace`.
#[derive(Debug, Default)]
pub struct InMemoryContextStore {
    histories: Mutex<HashMap<AgentId, Vec<Message>>>,
}

impl InMemoryContextStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ContextStore for InMemoryContextStore {
    async fn append(&self, agent: &AgentId, message: Message) -> Result<()> {
        // A poisoned lock means another thread panicked mid-update; the data
        // is a plain list, so it is still usable.
        let mut histories = self.histories.lock().unwrap_or_else(|e| e.into_inner());
        histories.entry(agent.clone()).or_default().push(message);
        Ok(())
    }

    async fn replace(&self, agent: &AgentId, messages: Vec<Message>) -> Result<()> {
        let mut histories = self.histories.lock().unwrap_or_else(|e| e.into_inner());
        histories.insert(agent.clone(), messages);
        Ok(())
    }

    async fn build(&self, agent: &AgentId, _budget: TokenBudget) -> Result<Vec<Message>> {
        let histories = self.histories.lock().unwrap_or_else(|e| e.into_inner());
        Ok(histories.get(agent).cloned().unwrap_or_default())
    }
}
