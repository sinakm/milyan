//! Adapter for the OpenAI Chat Completions dialect.
//!
//! Three parts: [`wire_request`] turns a `ModelRequest` into the JSON the
//! endpoint expects, [`StreamAssembler`] turns the streamed reply back into
//! `ModelEvent`s, and [`OpenAiCompatibleProvider`] does the HTTP between them.
//! The first two touch no network, so tests cover them with fixed input.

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

/// Talks to an endpoint that speaks the OpenAI Chat Completions dialect.
///
/// The API key never passes through this type: the secret broker writes it
/// into the request headers just before the request is sent.
#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    endpoint: Endpoint,
    tenant: TenantId,
    broker: Arc<dyn SecretBroker>,
    http: reqwest::Client,
}

impl OpenAiCompatibleProvider {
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
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn url(&self) -> String {
        format!(
            "{}/chat/completions",
            self.endpoint.base_url.trim_end_matches('/')
        )
    }
}

impl fmt::Debug for OpenAiCompatibleProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatibleProvider")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    fn name(&self) -> &str {
        &self.endpoint.name
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream> {
        let outbound = OutboundRequest {
            url: self.url(),
            headers: vec![(
                "authorization".to_string(),
                format!("Bearer {SECRET_PLACEHOLDER}"),
            )],
        };
        wire::send(
            &self.http,
            &self.broker,
            &self.tenant,
            &self.endpoint,
            outbound,
            &wire_request(&request),
            StreamAssembler::default(),
        )
        .await
    }
}

/// The request body in the Chat Completions dialect.
///
/// What changes on the way out: the system prompt becomes the first message,
/// each tool result becomes its own message with role `tool`, and tool call
/// arguments become a JSON string.
pub fn wire_request(request: &ModelRequest) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = &request.system {
        messages.push(json!({"role": "system", "content": system}));
    }
    for message in &request.messages {
        wire_message(message, &mut messages);
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        // Without this the stream carries no token counts.
        "stream_options": {"include_usage": true},
    });
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    if let Some(max) = request.max_output_tokens {
        body["max_completion_tokens"] = json!(max);
    }
    body
}

fn wire_message(message: &Message, out: &mut Vec<Value>) {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(piece) => text.push_str(piece),
            ContentBlock::ToolCall(call) => tool_calls.push(json!({
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": call.input.to_string()},
            })),
            ContentBlock::ToolResult(result) => tool_results.push(json!({
                "role": "tool",
                "tool_call_id": result.call_id,
                "content": result.content,
            })),
            // Written by another dialect; this one has no place for it.
            ContentBlock::Opaque(_) => {}
        }
    }
    // Tool results must directly follow the assistant message that asked for
    // them, so they go out before any text in the same message.
    out.extend(tool_results);
    match message.role {
        Role::User => {
            if !text.is_empty() {
                out.push(json!({"role": "user", "content": text}));
            }
        }
        Role::Assistant => {
            let mut wire = json!({"role": "assistant"});
            wire["content"] = if text.is_empty() {
                Value::Null
            } else {
                Value::String(text)
            };
            if !tool_calls.is_empty() {
                wire["tool_calls"] = Value::Array(tool_calls);
            }
            out.push(wire);
        }
    }
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// Turns the bytes of a streamed reply into `ModelEvent`s.
///
/// The reply is a series of JSON chunks. Text arrives a few
/// characters at a time. A tool call arrives in fragments: its name first,
/// then its arguments as pieces of a JSON string. The assembler passes text
/// on at once and holds tool calls back until the reply ends, when their
/// arguments are complete.
#[derive(Debug, Default)]
pub struct StreamAssembler {
    lines: DataLines,
    /// Tool calls by their position in the reply.
    calls: BTreeMap<u64, PartialCall>,
    stop: Option<StopReason>,
    usage: Usage,
}

impl StreamAssembler {
    /// Takes the next bytes of the reply and returns the events they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<ModelEvent>> {
        let mut events = Vec::new();
        for chunk in self.lines.push(bytes)? {
            self.chunk(&chunk, &mut events)?;
        }
        Ok(events)
    }

    /// Call when the reply has ended. Returns the tool calls, then `Done`.
    pub fn finish(&mut self) -> Result<Vec<ModelEvent>> {
        let stop = self
            .stop
            .take()
            .ok_or_else(|| Error::Model("the reply ended before the model finished".into()))?;
        let mut events = Vec::new();
        for (_, call) in std::mem::take(&mut self.calls) {
            let input = if call.arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&call.arguments).map_err(|_| {
                    Error::Model(format!(
                        "arguments of tool call {} are not valid JSON",
                        call.name
                    ))
                })?
            };
            events.push(ModelEvent::ToolCall(ToolCall {
                id: call.id,
                name: call.name,
                input,
            }));
        }
        // Some endpoints report `stop` even when the reply holds tool calls.
        let stop_reason = if events.is_empty() {
            stop
        } else {
            StopReason::ToolUse
        };
        events.push(ModelEvent::Done {
            stop_reason,
            usage: self.usage,
        });
        Ok(events)
    }

    fn chunk(&mut self, chunk: &Value, events: &mut Vec<ModelEvent>) -> Result<()> {
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Err(Error::Model(format!("endpoint reported: {message}")));
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.usage = wire_usage(usage);
        }
        let Some(choice) = chunk.pointer("/choices/0") else {
            return Ok(());
        };
        if let Some(text) = choice.pointer("/delta/content").and_then(Value::as_str)
            && !text.is_empty()
        {
            events.push(ModelEvent::TextDelta(text.to_string()));
        }
        if let Some(fragments) = choice
            .pointer("/delta/tool_calls")
            .and_then(Value::as_array)
        {
            for fragment in fragments {
                let index = fragment.get("index").and_then(Value::as_u64).unwrap_or(0);
                let call = self.calls.entry(index).or_default();
                if let Some(id) = fragment.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    call.id = id.to_string();
                }
                if let Some(name) = fragment.pointer("/function/name").and_then(Value::as_str) {
                    call.name.push_str(name);
                }
                if let Some(arguments) = fragment
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                {
                    call.arguments.push_str(arguments);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.stop = Some(match reason {
                "stop" => StopReason::EndTurn,
                "tool_calls" => StopReason::ToolUse,
                "length" => StopReason::MaxTokens,
                "content_filter" => StopReason::Refusal,
                other => StopReason::Other(other.to_string()),
            });
        }
        Ok(())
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

/// This dialect counts cached tokens inside `prompt_tokens`; the harness
/// keeps the two apart, so the cached part is subtracted.
fn wire_usage(usage: &Value) -> Usage {
    let count = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    let prompt = count("/prompt_tokens");
    let cached = count("/prompt_tokens_details/cached_tokens");
    Usage {
        input_tokens: prompt.saturating_sub(cached),
        cached_input_tokens: cached,
        cache_write_input_tokens: 0,
        output_tokens: count("/completion_tokens"),
    }
}
