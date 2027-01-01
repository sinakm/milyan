//! Shared state: notes every agent in a session can read and write.
//!
//! This is how a subagent hands findings to the main agent without copying
//! its whole history across.

use crate::engine::AgentId;
use crate::{Error, Result};

/// One note in the shared state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub value: String,
    /// The agent that wrote the current value.
    pub written_by: AgentId,
}

/// Key-value notes scoped to one session.
///
/// Stub: every method returns `NotImplemented`.
#[derive(Debug, Clone, Default)]
pub struct SharedState;

impl SharedState {
    pub fn new() -> Self {
        Self
    }

    pub fn get(&self, _key: &str) -> Result<Option<Entry>> {
        Err(Error::NotImplemented("shared state"))
    }

    pub fn put(&self, _agent: &AgentId, _key: &str, _value: &str) -> Result<()> {
        Err(Error::NotImplemented("shared state"))
    }

    pub fn keys(&self) -> Result<Vec<String>> {
        Err(Error::NotImplemented("shared state"))
    }
}
