//! The router: one dispatch table over every tool source of a session.

use std::collections::HashSet;
use std::sync::Arc;

use super::{NestedCalls, ToolSource};
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::secrets::redactor::Redactor;
use crate::{Error, Result};

/// Offers the tools of all sources to the model and sends each call to the
/// source that owns the tool.
#[derive(Clone)]
pub struct ToolRouter {
    sources: Vec<Arc<dyn ToolSource>>,
    /// Removes credentials from every result. `None`: results pass as
    /// they are.
    redactor: Option<Arc<Redactor>>,
}

impl ToolRouter {
    pub fn new(sources: Vec<Arc<dyn ToolSource>>) -> Self {
        Self {
            sources,
            redactor: None,
        }
    }

    /// One more source, after the ones already there.
    pub fn with_source(mut self, source: Arc<dyn ToolSource>) -> Self {
        self.sources.push(source);
        self
    }

    /// Removes credentials from the result of every call, whichever source
    /// ran it, before anything else sees the result.
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    fn clean(&self, result: Result<ToolResult>) -> Result<ToolResult> {
        let mut result = result?;
        if let Some(redactor) = &self.redactor {
            redactor.redact_in_place(&mut result.content);
        }
        Ok(result)
    }

    /// Names of the registered sources, in registration order.
    pub fn source_names(&self) -> Vec<&str> {
        self.sources.iter().map(|source| source.name()).collect()
    }

    /// Every tool the model sees on this step, in source order. Two tools
    /// with one name are an error: the model could not tell them apart.
    pub async fn visible_tools(&self, ctx: &CallContext) -> Result<Vec<ToolDef>> {
        let mut seen = HashSet::new();
        let mut tools = Vec::new();
        for source in &self.sources {
            for tool in source.visible_tools(ctx).await? {
                if !seen.insert(tool.name.clone()) {
                    return Err(Error::Tool(format!(
                        "two tools are named {}; the second is from {}",
                        tool.name,
                        source.name()
                    )));
                }
                tools.push(tool);
            }
        }
        Ok(tools)
    }

    /// [`ToolRouter::call`] for a call the model made: the tool may make
    /// calls of its own through `nested`.
    pub async fn call_with(
        &self,
        call: &ToolCall,
        ctx: &CallContext,
        nested: &dyn NestedCalls,
    ) -> Result<ToolResult> {
        for source in &self.sources {
            let tools = source.visible_tools(ctx).await?;
            if tools.iter().any(|tool| tool.name == call.name) {
                return self.clean(source.call_with(call, ctx, nested).await);
            }
        }
        self.call(call, ctx).await
    }

    /// What `call` will really run: see [`ToolSource::effective`].
    pub async fn effective(&self, call: &ToolCall, ctx: &CallContext) -> Result<Option<ToolCall>> {
        for source in &self.sources {
            let tools = source.visible_tools(ctx).await?;
            if tools.iter().any(|tool| tool.name == call.name) {
                return Ok(source.effective(call));
            }
        }
        Ok(None)
    }

    /// Runs one call on the first source that shows a tool of that name. A
    /// name no source shows comes back as a failed result, so the model sees
    /// its mistake and can correct it.
    pub async fn call(&self, call: &ToolCall, ctx: &CallContext) -> Result<ToolResult> {
        for source in &self.sources {
            let tools = source.visible_tools(ctx).await?;
            if tools.iter().any(|tool| tool.name == call.name) {
                return self.clean(source.call(call, ctx).await);
            }
        }
        // A tool no source shows may be one a script can reach.
        for source in &self.sources {
            if source.runs_hidden(&call.name) {
                return self.clean(source.call(call, ctx).await);
            }
        }
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: format!("unknown tool: {}", call.name),
            is_error: true,
        })
    }
}
