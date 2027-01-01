//! Tools: one trait for every way a tool reaches the model.
//!
//! Built-in tools, the code index, each MCP mode and A2A agents are all a
//! `ToolSource`.

pub mod builtin;
pub mod code;
pub mod end;
pub mod router;

use std::sync::Arc;

use async_trait::async_trait;

use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::sandbox::Sandbox;

/// The tool sources that work on the files of one workspace: the built-in
/// tools and, when asked for, the code index. An agent that works in a copy
/// of the workspace gets its own.
pub fn workspace_sources(sandbox: Arc<dyn Sandbox>, code_index: bool) -> Vec<Arc<dyn ToolSource>> {
    let mut sources: Vec<Arc<dyn ToolSource>> =
        vec![Arc::new(builtin::BuiltinTools::new(sandbox.clone()))];
    if code_index {
        sources.push(Arc::new(code::CodeTools::new(sandbox)));
    }
    sources
}

/// Runs the calls a tool makes on the model's behalf, such as the calls of
/// a script. The session gives one to every tool call; each call that goes
/// through it is checked like a call the model made itself.
#[async_trait]
pub trait NestedCalls: Send + Sync {
    /// Checks and runs one call. A call the checks refuse comes back as a
    /// failed result. `None` means the session is ending: make no more
    /// calls.
    async fn run(&self, call: ToolCall) -> Option<ToolResult>;
}

/// A set of tools the model can call.
#[async_trait]
pub trait ToolSource: Send + Sync {
    /// Name of this source, used in routing and telemetry.
    fn name(&self) -> &str;

    /// The tool definitions the model sees on this step. A source may show
    /// fewer tools than it can execute; deferred and ranked modes do.
    async fn visible_tools(&self, ctx: &CallContext) -> Result<Vec<ToolDef>>;

    /// Runs one call. A tool that fails returns `Ok` with `is_error` set, so
    /// the model sees the failure; `Err` means the source itself is broken.
    async fn call(&self, call: &ToolCall, ctx: &CallContext) -> Result<ToolResult>;

    /// Whether the source runs a tool of this name that it does not show.
    /// A script reaches such tools; the model cannot call them directly.
    fn runs_hidden(&self, _name: &str) -> bool {
        false
    }

    /// [`ToolSource::call`] for a tool that makes calls of its own while it
    /// runs: it makes them through `nested`. The default makes none.
    async fn call_with(
        &self,
        call: &ToolCall,
        ctx: &CallContext,
        _nested: &dyn NestedCalls,
    ) -> Result<ToolResult> {
        self.call(call, ctx).await
    }

    /// The call that `call` will really make, when `call` is a tool that
    /// runs another tool by name. The checks judge that call, so a tool the
    /// policy refuses cannot be reached through a tool that forwards.
    /// `None`, the default, means the call is what it looks like.
    fn effective(&self, _call: &ToolCall) -> Option<ToolCall> {
        None
    }
}
