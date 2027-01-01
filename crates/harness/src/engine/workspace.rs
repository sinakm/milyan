//! Workspaces for subagents that run at the same time.

use std::sync::Arc;

use async_trait::async_trait;

use super::AgentId;
use crate::tools::router::ToolRouter;

/// A workspace of its own, made for one subagent.
pub struct Fork {
    pub agent: AgentId,
    /// What the fork started from, as its maker names it.
    pub base: String,
    /// The session's tools, working in the fork.
    pub tools: ToolRouter,
    /// Makes forks of this fork, for the subagent's own subagents.
    pub workspaces: Arc<dyn Workspaces>,
}

/// What became of a subagent's file changes when it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Joined {
    /// It changed no file.
    Unchanged,
    /// Its changes are now in the workspace it was forked from.
    Applied { files: usize },
    /// Its changes do not fit what the workspace has become. None was
    /// applied. They are kept as a patch file at this path in the
    /// workspace.
    Conflict { patch: String, why: String },
    /// The changes could not be read or applied at all.
    Failed(String),
}

/// Gives a subagent a workspace of its own and brings its changes back.
#[async_trait]
pub trait Workspaces: Send + Sync {
    /// A fork of the workspace as it is now. `None`: there is no way to
    /// fork it, and the subagent works in the workspace itself.
    async fn fork(&self, agent: &AgentId) -> Option<Fork>;

    /// Applies the fork's changes to the workspace and removes the fork.
    async fn join(&self, fork: Fork) -> Joined;
}
