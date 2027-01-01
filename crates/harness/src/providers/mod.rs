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

/// The longest reply a call is taken to give when its request sets no limit.
/// The `anthropic` dialect, which must send one, sends this.
pub const ASSUMED_OUTPUT_TOKENS: u32 = 32_000;

/// The most tokens one model call is expected to use. In and out are kept
/// apart because they have different prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Estimate {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Estimate {
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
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
    /// What the budget sets aside for this request: its input, and the
    /// longest reply it allows. The real count replaces it when the endpoint
    /// reports one.
    pub fn estimate(&self) -> Estimate {
        Estimate {
            input_tokens: self.estimated_input_tokens(),
            output_tokens: u64::from(self.max_output_tokens.unwrap_or(ASSUMED_OUTPUT_TOKENS)),
        }
    }

    /// A rough count of the tokens of this request without its reply: a
    /// quarter of its characters.
    pub fn estimated_input_tokens(&self) -> u64 {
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
        (system + messages + tools) as u64 / 4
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
