//! Adapter for the Claude Messages dialect.
//!
//! Same three parts as the Chat Completions adapter: [`wire_request`] builds
//! the JSON the endpoint expects, [`StreamAssembler`] turns the streamed
//! reply back into `ModelEvent`s, and [`AnthropicProvider`] does the HTTP
//! between them.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::wire::{self, Assembler, DataLines};
use super::{Endpoint, ModelEvent, ModelProvider, ModelRequest, ModelStream};
use crate::engine::{ContentBlock, Message, Role, StopReason, TenantId, ToolCall, Usage};
use crate::secrets::{OutboundRequest, SECRET_PLACEHOLDER, SecretBroker};
use crate::{Error, Result};

/// The API version sent with every request. It is the one that gateways
/// which imitate this dialect also accept.
pub const API_VERSION: &str = "2023-06-01";

/// This dialect requires an output limit on every request. Used when the
/// request sets none.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = super::ASSUMED_OUTPUT_TOKENS;

/// Talks to an endpoint that speaks the Claude Messages dialect.
///
/// The API key never passes through this type: the secret broker writes it
/// into the request headers just before the request is sent.
#[derive(Clone)]
pub struct AnthropicProvider {
    endpoint: Endpoint,
    tenant: TenantId,
    broker: Arc<dyn SecretBroker>,
    http: reqwest::Client,
    prompt_caching: bool,
}

impl AnthropicProvider {
    pub fn new(
        endpoint: Endpoint,
        tenant: TenantId,
        broker: Arc<dyn SecretBroker>,
    ) -> Result<Self> {
        let http = wire::http_client()?;
        Ok(Self {
            endpoint,
            tenant,
            broker,
            http,
            prompt_caching: false,
        })
    }

    /// Asks the endpoint to cache the prompt between calls. Each call of a
    /// session repeats everything before it, so a cached prefix cuts the cost
    /// of a long session several times over. Off by default: an endpoint that
    /// does not know the markers may reject the request.
    pub fn with_prompt_caching(mut self, on: bool) -> Self {
        self.prompt_caching = on;
        self
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn url(&self) -> String {
        format!("{}/messages", self.endpoint.base_url.trim_end_matches('/'))
    }
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.endpoint.name
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream> {
        let outbound = OutboundRequest {
            url: self.url(),
            headers: vec![
                ("x-api-key".to_string(), SECRET_PLACEHOLDER.to_string()),
                ("anthropic-version".to_string(), API_VERSION.to_string()),
            ],
        };
        let mut body = wire_request(&request);
        if self.prompt_caching {
            add_cache_markers(&mut body);
        }
        wire::send(
            &self.http,
            &self.broker,
            &self.tenant,
            &self.endpoint,
            outbound,
            &body,
            StreamAssembler::default(),
        )
        .await
    }
}

/// The request body in the Claude Messages dialect.
///
/// The harness's own format is close to this one, so little changes: the
/// system prompt is a top-level field, tool results are blocks inside a user
/// message, and tool call arguments stay JSON.
pub fn wire_request(request: &ModelRequest) -> Value {
    let messages: Vec<Value> = request.messages.iter().filter_map(wire_message).collect();
    let mut body = json!({
        "model": request.model,
        "max_tokens": request.max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
        "messages": messages,
        "stream": true,
    });
    if let Some(system) = &request.system {
        body["system"] = json!(system);
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.input_schema,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    body
}

/// Marks two points of a request body up to which the endpoint may cache.
///
/// The endpoint caches a prompt as a prefix: everything up to a marker. The
/// first marker sits at the end of the system prompt, so the tool list and
/// the system prompt, which never change within a session, are always read
/// from the cache. The second is the top-level field, which tells the
/// endpoint to place a marker at the end of the conversation and move it
/// forward on every call.
pub fn add_cache_markers(body: &mut Value) {
    let marker = json!({"type": "ephemeral"});
    if let Some(system) = body.get("system").and_then(Value::as_str) {
        body["system"] = json!([{"type": "text", "text": system, "cache_control": marker}]);
    }
    body["cache_control"] = marker;
}

/// `None` for a message with nothing to send; the dialect rejects those.
fn wire_message(message: &Message) -> Option<Value> {
    let mut results = Vec::new();
    let mut others = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(text) => {
                if !text.is_empty() {
                    others.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::ToolCall(call) => others.push(json!({
                "type": "tool_use",
                "id": call.id,
                "name": call.name,
                "input": call.input,
            })),
            ContentBlock::ToolResult(result) => results.push(json!({
                "type": "tool_result",
                "tool_use_id": result.call_id,
                "content": result.content,
                "is_error": result.is_error,
            })),
            ContentBlock::Opaque(block) => others.push(block.clone()),
        }
    }
    // Tool results must come first in the message that answers tool calls.
    results.extend(others);
    if results.is_empty() {
        return None;
    }
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    Some(json!({"role": role, "content": results}))
}

/// A block of the reply that is still arriving.
#[derive(Debug)]
enum Open {
    /// Text needs no state: each piece is passed on as it arrives.
    Text,
    ToolUse {
        id: String,
        name: String,
        /// The arguments, as pieces of a JSON string.
        json: String,
    },
    /// Any other block, such as the model's reasoning. Rebuilt in full so it
    /// can be sent back as it was.
    Other(Value),
}

/// Turns the bytes of a streamed reply into `ModelEvent`s.
///
/// The reply is a series of JSON events. A reply is made of blocks, and each
/// block has its own start, pieces and stop, tagged with the block's index.
/// Text is passed on at once. A tool call or any other block is passed on
/// when its stop arrives, so events keep the order of the blocks.
#[derive(Debug, Default)]
pub struct StreamAssembler {
    lines: DataLines,
    /// Blocks that have started and not stopped, by index.
    open: BTreeMap<u64, Open>,
    /// Names of tool calls whose arguments did not parse.
    broken: Vec<String>,
    stop: Option<StopReason>,
    usage: Usage,
}

impl StreamAssembler {
    /// Takes the next bytes of the reply and returns the events they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<ModelEvent>> {
        let mut events = Vec::new();
        for event in self.lines.push(bytes)? {
            self.event(&event, &mut events)?;
        }
        Ok(events)
    }

    /// Call when the reply has ended. Returns `Done`.
    pub fn finish(&mut self) -> Result<Vec<ModelEvent>> {
        let stop_reason = self
            .stop
            .take()
            .ok_or_else(|| Error::Model("the reply ended before the model finished".into()))?;
        // A reply cut off by the output limit can end inside a tool call's
        // arguments. That call is dropped; the stop reason tells the caller.
        // Broken arguments in a reply that was not cut off are an error.
        if stop_reason != StopReason::MaxTokens
            && let Some(name) = self.broken.first()
        {
            return Err(Error::Model(format!(
                "arguments of tool call {name} are not valid JSON"
            )));
        }
        Ok(vec![ModelEvent::Done {
            stop_reason,
            usage: self.usage,
        }])
    }

    fn event(&mut self, event: &Value, events: &mut Vec<ModelEvent>) -> Result<()> {
        let text = |pointer: &str| event.pointer(pointer).and_then(Value::as_str);
        let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        match text("/type").unwrap_or_default() {
            "message_start" => {
                if let Some(usage) = event.pointer("/message/usage") {
                    self.read_usage(usage);
                }
            }
            "content_block_start" => {
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                let open = match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(ModelEvent::TextDelta(text.to_string()));
                        }
                        Open::Text
                    }
                    Some("tool_use") => Open::ToolUse {
                        id: text("/content_block/id").unwrap_or_default().to_string(),
                        name: text("/content_block/name").unwrap_or_default().to_string(),
                        json: String::new(),
                    },
                    _ => Open::Other(block),
                };
                self.open.insert(index, open);
            }
            "content_block_delta" => {
                let piece = |field: &str| {
                    event
                        .pointer("/delta")
                        .and_then(|delta| delta.get(field))
                        .and_then(Value::as_str)
                };
                match (
                    text("/delta/type").unwrap_or_default(),
                    self.open.get_mut(&index),
                ) {
                    ("text_delta", _) => {
                        if let Some(text) = piece("text")
                            && !text.is_empty()
                        {
                            events.push(ModelEvent::TextDelta(text.to_string()));
                        }
                    }
                    ("input_json_delta", Some(Open::ToolUse { json, .. })) => {
                        json.push_str(piece("partial_json").unwrap_or_default());
                    }
                    // Reasoning text arrives in pieces; append each to the
                    // block's own field.
                    ("thinking_delta", Some(Open::Other(block))) => {
                        append(block, "thinking", piece("thinking").unwrap_or_default());
                    }
                    // The signature proves the reasoning is unchanged when
                    // it is sent back.
                    ("signature_delta", Some(Open::Other(block))) => {
                        block["signature"] = json!(piece("signature").unwrap_or_default());
                    }
                    _ => {}
                }
            }
            "content_block_stop" => match self.open.remove(&index) {
                Some(Open::ToolUse { id, name, json }) => {
                    let input = if json.trim().is_empty() {
                        Ok(json!({}))
                    } else {
                        serde_json::from_str(&json)
                    };
                    match input {
                        Ok(input) => {
                            events.push(ModelEvent::ToolCall(ToolCall { id, name, input }))
                        }
                        Err(_) => self.broken.push(name),
                    }
                }
                Some(Open::Other(block)) => events.push(ModelEvent::Opaque(block)),
                Some(Open::Text) | None => {}
            },
            "message_delta" => {
                if let Some(reason) = text("/delta/stop_reason") {
                    self.stop = Some(match reason {
                        "end_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "refusal" => StopReason::Refusal,
                        other => StopReason::Other(other.to_string()),
                    });
                }
                if let Some(usage) = event.get("usage") {
                    self.read_usage(usage);
                }
            }
            "error" => {
                let message = text("/error/message").unwrap_or("no message");
                return Err(Error::Model(format!("endpoint reported: {message}")));
            }
            // `message_stop`, `ping`, and event types added later.
            _ => {}
        }
        Ok(())
    }

    /// Counts arrive twice: input counts when the reply starts, the output
    /// count (a running total) when it ends. A count that is absent keeps its
    /// earlier value, and so does an input count of zero.
    ///
    /// This dialect reports three input counts that do not overlap: tokens
    /// read from the cache, tokens written to it, and the rest.
    fn read_usage(&mut self, usage: &Value) {
        let count = |field: &str| usage.get(field).and_then(Value::as_u64);
        // Some gateways send a zero here in the closing event.
        if let Some(input) = count("input_tokens").filter(|input| *input > 0) {
            self.usage.input_tokens = input;
        }
        if let Some(written) = count("cache_creation_input_tokens") {
            self.usage.cache_write_input_tokens = written;
        }
        if let Some(cached) = count("cache_read_input_tokens") {
            self.usage.cached_input_tokens = cached;
        }
        if let Some(output) = count("output_tokens") {
            self.usage.output_tokens = output;
        }
    }
}

impl Assembler for StreamAssembler {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<ModelEvent>> {
        StreamAssembler::push(self, bytes)
    }

    fn finish(&mut self) -> Result<Vec<ModelEvent>> {
        StreamAssembler::finish(self)
    }
}

/// Appends `piece` to the string field `field` of a JSON object.
fn append(block: &mut Value, field: &str, piece: &str) {
    let joined = format!(
        "{}{piece}",
        block.get(field).and_then(Value::as_str).unwrap_or_default()
    );
    block[field] = json!(joined);
}
