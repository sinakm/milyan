//! The engine: shared data types, the session loop and the parts that do its
//! work.

mod checks;
mod context_manager;
mod model_executor;
pub mod observer;
pub mod session;
mod subagent_manager;
mod tool_executor;
pub mod types;
pub mod workspace;

pub use types::{
    AgentId, CallContext, ContentBlock, Message, Role, SessionId, StopReason, TenantId, ToolCall,
    ToolDef, ToolResult, Usage,
};

use crate::telemetry::AttrValue;

/// A count as a span attribute.
fn count(value: u64) -> AttrValue {
    AttrValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}
