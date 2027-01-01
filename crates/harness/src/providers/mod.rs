//! Model providers: one trait, one adapter per API dialect.

pub mod anthropic;
pub mod limiter;
pub mod openai_compatible;
pub mod pricing;
pub mod redacting;
pub(crate) mod wire;

use async_trait::async_trait;
use futures_core::stream::BoxStream;

use crate::Result;
use crate::engine::{Message, StopReason, ToolCall, ToolDef, Usage};
use crate::secrets::SecretRef;

/// Where a model lives and which secret opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Name of the config entry.
    pub name: String,
    pub base_url: String,
    /// Name of the API key. The value stays with the secret broker.
    pub api_key: SecretRef,
}

/// Everything one model call needs, in the harness's own format.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRequest {
    /// Model id as the endpoint knows it.
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    pub max_output_tokens: Option<u32>,
}

impl ModelRequest {
    /// A rough count of the tokens this request will use, for the rate
    /// limiter: a quarter of its characters, plus the reply it allows. The
    /// real count replaces it when the endpoint reports one.
    pub fn estimated_tokens(&self) -> u64 {
        let messages: usize = self
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .map(crate::context::budget::block_bytes)
            .sum();
        let tools: usize = self
            .tools
            .iter()
            .map(|tool| {
                tool.name.len() + tool.description.len() + tool.input_schema.to_string().len()
            })
            .sum();
        let system = self.system.as_ref().map_or(0, String::len);
        (system + messages + tools) as u64 / 4 + u64::from(self.max_output_tokens.unwrap_or(0))
    }
}

/// One item of a streamed model reply.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// The next piece of text.
    TextDelta(String),
    /// A complete tool call. Adapters assemble the dialect's fragments first.
    ToolCall(ToolCall),
    /// A complete block that only the dialect that sent it understands, such
    /// as a model's signed reasoning. It goes back unchanged on the next call.
    Opaque(serde_json::Value),
    /// Always the last event of a successful stream.
    Done {
        stop_reason: StopReason,
        usage: Usage,
    },
}

/// A streamed model reply.
pub type ModelStream = BoxStream<'static, Result<ModelEvent>>;

/// A model endpoint.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// Name of the config entry this provider was built from.
    fn name(&self) -> &str;

    /// Sends the request and streams the reply.
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream>;
}
