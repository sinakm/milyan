//! Regular mode: every tool definition of every upstream, on every step.

use std::sync::Arc;

use async_trait::async_trait;

use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::mcp::Upstreams;
use crate::tools::ToolSource;

/// Shows the model the full definition of every upstream tool. Simple; the
/// definitions are sent with every model call, so the token cost grows with
/// the number of tools.
#[derive(Debug, Clone)]
pub struct Regular {
    upstreams: Arc<Upstreams>,
}

impl Regular {
    pub fn new(upstreams: Arc<Upstreams>) -> Self {
        Self { upstreams }
    }
}

#[async_trait]
impl ToolSource for Regular {
    fn name(&self) -> &str {
        "mcp-regular"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(self
            .upstreams
            .entries()
            .iter()
            .map(|entry| entry.definition())
            .collect())
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        Ok(self
            .upstreams
            .call(&call.id, &call.name, call.input.clone())
            .await)
    }
}
