//! FlowCortex mode: tools ranked for the goal by the FlowCortex gateway.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::mcp::{Upstreams, full_name};
use crate::tools::ToolSource;

/// The gateway's tool that runs a tool of one of its own upstreams.
const CALL_TOOL: &str = "call_tool";

/// Shows the model the tools of the FlowCortex gateway: find tools for a
/// goal, call one, fetch more of a result that came back cut. The gateway
/// is the only upstream of the harness; it connects to the real servers
/// itself and keeps their credentials.
///
/// The harness does not know the tools behind the gateway. It reads the
/// server and the tool out of each `call_tool`, so the checks judge the
/// call under the name `server__tool`, as in the other modes.
#[derive(Debug, Clone)]
pub struct FlowCortex {
    gateway: Arc<Upstreams>,
}

impl FlowCortex {
    pub fn new(gateway: Arc<Upstreams>) -> Self {
        Self { gateway }
    }
}

#[async_trait]
impl ToolSource for FlowCortex {
    fn name(&self) -> &str {
        "mcp-flowcortex"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(self
            .gateway
            .entries()
            .iter()
            .map(|entry| entry.definition())
            .collect())
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        Ok(self
            .gateway
            .call(&call.id, &call.name, call.input.clone())
            .await)
    }

    fn effective(&self, call: &ToolCall) -> Option<ToolCall> {
        let entry = self.gateway.entry(&call.name)?;
        if entry.tool.name != CALL_TOOL {
            return None;
        }
        let server = call.input.get("server").and_then(Value::as_str)?;
        let tool = call.input.get("name").and_then(Value::as_str)?;
        Some(ToolCall {
            id: call.id.clone(),
            name: full_name(server, tool),
            input: call
                .input
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({})),
        })
    }
}
