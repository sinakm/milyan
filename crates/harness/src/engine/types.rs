//! Data types every module shares.
//!
//! These are the harness's own message format. Provider adapters translate
//! between it and each API dialect, so nothing outside `providers` knows which
//! dialect a model speaks.

use std::fmt;

use serde_json::Value;

/// Declares a string-backed id type. Distinct types stop a session id being
/// passed where a tenant id is expected.
macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);

        impl $name {
            /// Wraps a raw id.
            pub fn new(raw: impl Into<String>) -> Self {
                Self(raw.into())
            }

            /// The raw id.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(
    /// One run of the harness on one task.
    SessionId
);
id_type!(
    /// The customer or team a session belongs to. Scopes sandboxes and secrets.
    TenantId
);
id_type!(
    /// One agent inside a session: the main agent or a subagent.
    AgentId
);

/// Who is acting, passed to every tool call and guardrail check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallContext {
    pub tenant: TenantId,
    pub session: SessionId,
    pub agent: AgentId,
    /// 0 for the main agent, 1 for its subagents, and so on.
    pub depth: u32,
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One piece of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    /// The model asks for a tool to run. Appears in assistant messages.
    ToolCall(ToolCall),
    /// The outcome of a tool call. Appears in user messages.
    ToolResult(ToolResult),
    /// A block in one dialect's own format, kept as received and sent back
    /// unchanged to that dialect. Other dialects leave it out. Appears in
    /// assistant messages.
    Opaque(Value),
}

/// One message in a conversation. The system prompt is not a message; it
/// travels separately on the model request.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// A message holding one text block.
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentBlock::Text(text.into())],
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input.
    pub input_schema: Value,
}

/// A request from the model to run a tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Id the model assigned; the result must carry the same id.
    pub id: String,
    pub name: String,
    /// Always a JSON value here, whichever way the dialect encoded it.
    pub input: Value,
}

/// What a tool returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// Tokens one model call used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    /// Input tokens billed at the full rate: neither read from the
    /// provider's prompt cache nor written to it.
    pub input_tokens: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cached_input_tokens: u64,
    /// Input tokens written to the provider's prompt cache. Some providers
    /// bill these above the full rate. 0 where the provider does not report
    /// them apart.
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    /// Adds another call's usage to this one.
    pub fn add(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.cache_write_input_tokens += other.cache_write_input_tokens;
        self.output_tokens += other.output_tokens;
    }
}

/// Why the model stopped writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The model finished its answer.
    EndTurn,
    /// The model wants tool results before it continues.
    ToolUse,
    /// The output token limit was reached.
    MaxTokens,
    /// The model or the provider's safety system declined to answer.
    Refusal,
    /// A reason this harness does not model; holds the provider's own word.
    Other(String),
}
