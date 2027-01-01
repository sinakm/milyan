//! Helpers shared by the test files.
#![allow(dead_code)]

use serde_json::{Value, json};

use milyan::engine::{AgentId, CallContext, SessionId, TenantId};

pub fn ctx() -> CallContext {
    CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        agent: AgentId::new("main"),
        depth: 0,
    }
}

/// A streamed Chat Completions reply: one `data:` line per chunk, then the
/// end marker.
pub fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

pub fn text_chunk(text: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
}

/// The first fragment of a tool call: id and name, no arguments yet.
pub fn call_start(index: u64, id: &str, name: &str) -> Value {
    json!({"choices": [{"index": 0, "finish_reason": null, "delta": {"tool_calls": [
        {"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}
    ]}}]})
}

/// A later fragment: a piece of the arguments string.
pub fn call_arguments(index: u64, piece: &str) -> Value {
    json!({"choices": [{"index": 0, "finish_reason": null, "delta": {"tool_calls": [
        {"index": index, "function": {"arguments": piece}}
    ]}}]})
}

pub fn finish(reason: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

pub fn usage(prompt: u64, cached: u64, completion: u64) -> Value {
    json!({"choices": [], "usage": {
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "prompt_tokens_details": {"cached_tokens": cached}
    }})
}

/// A streamed Claude Messages reply: an `event:` line and a `data:` line per
/// event, as the real endpoint sends them.
pub fn claude_sse(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        let name = event["type"].as_str().unwrap_or_default();
        body.push_str(&format!("event: {name}\ndata: {event}\n\n"));
    }
    body
}

pub fn message_start(input: u64, cache_write: u64, cache_read: u64) -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "role": "assistant", "usage": {
        "input_tokens": input,
        "cache_creation_input_tokens": cache_write,
        "cache_read_input_tokens": cache_read,
        "output_tokens": 1
    }}})
}

pub fn block_start(index: u64, block: Value) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": block})
}

pub fn block_delta(index: u64, delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": delta})
}

pub fn block_stop(index: u64) -> Value {
    json!({"type": "content_block_stop", "index": index})
}

/// A whole text block.
pub fn text_block(index: u64, pieces: &[&str]) -> Vec<Value> {
    let mut events = vec![block_start(index, json!({"type": "text", "text": ""}))];
    for piece in pieces {
        events.push(block_delta(
            index,
            json!({"type": "text_delta", "text": piece}),
        ));
    }
    events.push(block_stop(index));
    events
}

/// A whole tool call block, its arguments split into `pieces`.
pub fn tool_block(index: u64, id: &str, name: &str, pieces: &[&str]) -> Vec<Value> {
    let mut events = vec![block_start(
        index,
        json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
    )];
    for piece in pieces {
        events.push(block_delta(
            index,
            json!({"type": "input_json_delta", "partial_json": piece}),
        ));
    }
    events.push(block_stop(index));
    events
}

/// The two events that close a reply.
pub fn message_end(stop_reason: &str, output: u64) -> Vec<Value> {
    vec![
        json!({"type": "message_delta", "delta": {"stop_reason": stop_reason},
            "usage": {"output_tokens": output}}),
        json!({"type": "message_stop"}),
    ]
}
pub mod mcp;
