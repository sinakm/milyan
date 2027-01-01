//! The OpenAI Chat Completions dialect, without a network: the request body
//! the adapter builds and the events it makes from a streamed reply.

mod common;

use serde_json::json;

use common::{call_arguments, call_start, finish, sse, text_chunk, usage};
use milyan::Error;
use milyan::engine::{
    ContentBlock, Message, Role, StopReason, ToolCall, ToolDef, ToolResult, Usage,
};
use milyan::providers::openai_compatible::{StreamAssembler, wire_request};
use milyan::providers::{ModelEvent, ModelRequest};

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: Some("Be brief.".into()),
        messages,
        tools: vec![],
        max_output_tokens: None,
    }
}

/// Feeds a whole reply to a new assembler and returns every event.
fn assemble(body: &str) -> milyan::Result<Vec<ModelEvent>> {
    let mut assembler = StreamAssembler::default();
    let mut events = assembler.push(body.as_bytes())?;
    events.extend(assembler.finish()?);
    Ok(events)
}

#[test]
fn system_prompt_becomes_the_first_message() {
    let body = wire_request(&request(vec![Message::text(Role::User, "hi")]));
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": "hi"}
        ])
    );
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert!(body.get("tools").is_none());
    assert!(body.get("max_completion_tokens").is_none());
}

#[test]
fn blocks_of_another_dialect_are_left_out() {
    let body = wire_request(&request(vec![
        Message::text(Role::User, "hi"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Opaque(json!({"type": "thinking", "thinking": "hm"})),
                ContentBlock::Text("hello".into()),
            ],
        },
    ]));
    assert_eq!(
        body["messages"][2],
        json!({"role": "assistant", "content": "hello"})
    );
}

#[test]
fn tool_call_arguments_go_out_as_a_string_and_results_as_tool_messages() {
    let call = ToolCall {
        id: "call-1".into(),
        name: "read".into(),
        input: json!({"path": "a.rs"}),
    };
    let body = wire_request(&request(vec![
        Message::text(Role::User, "read a.rs"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text("Reading.".into()),
                ContentBlock::ToolCall(call),
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult(ToolResult {
                call_id: "call-1".into(),
                content: "fn main() {}".into(),
                is_error: false,
            })],
        },
    ]));
    assert_eq!(
        body["messages"][2],
        json!({
            "role": "assistant",
            "content": "Reading.",
            "tool_calls": [{
                "id": "call-1",
                "type": "function",
                "function": {"name": "read", "arguments": "{\"path\":\"a.rs\"}"}
            }]
        })
    );
    assert_eq!(
        body["messages"][3],
        json!({"role": "tool", "tool_call_id": "call-1", "content": "fn main() {}"})
    );
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(4));
}

#[test]
fn tools_and_output_limit_are_sent_when_set() {
    let mut request = request(vec![Message::text(Role::User, "hi")]);
    request.tools = vec![ToolDef {
        name: "read".into(),
        description: "Read a file.".into(),
        input_schema: json!({"type": "object"}),
    }];
    request.max_output_tokens = Some(1024);
    let body = wire_request(&request);
    assert_eq!(
        body["tools"],
        json!([{
            "type": "function",
            "function": {"name": "read", "description": "Read a file.", "parameters": {"type": "object"}}
        }])
    );
    assert_eq!(body["max_completion_tokens"], 1024);
}

#[test]
fn text_reply_becomes_deltas_then_done() {
    let body = sse(&[
        text_chunk("Hel"),
        text_chunk("lo"),
        finish("stop"),
        usage(120, 100, 7),
    ]);
    assert_eq!(
        assemble(&body),
        Ok(vec![
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::TextDelta("lo".into()),
            ModelEvent::Done {
                stop_reason: StopReason::EndTurn,
                // 120 prompt tokens, 100 of them cached: 20 at the full rate.
                usage: Usage {
                    input_tokens: 20,
                    cached_input_tokens: 100,
                    cache_write_input_tokens: 0,
                    output_tokens: 7
                },
            },
        ])
    );
}

#[test]
fn tool_call_fragments_are_joined_into_whole_calls() {
    let body = sse(&[
        call_start(0, "call-a", "edit"),
        call_arguments(0, "{\"path\":"),
        call_start(1, "call-b", "shell"),
        call_arguments(0, "\"a.txt\"}"),
        call_arguments(1, "{\"command\":\"ls\"}"),
        finish("tool_calls"),
    ]);
    assert_eq!(
        assemble(&body),
        Ok(vec![
            ModelEvent::ToolCall(ToolCall {
                id: "call-a".into(),
                name: "edit".into(),
                input: json!({"path": "a.txt"}),
            }),
            ModelEvent::ToolCall(ToolCall {
                id: "call-b".into(),
                name: "shell".into(),
                input: json!({"command": "ls"}),
            }),
            ModelEvent::Done {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ])
    );
}

#[test]
fn reply_cut_at_any_byte_gives_the_same_events() {
    // The network delivers bytes in pieces of any size; a piece can end in
    // the middle of a line or of a multi-byte character.
    let body = sse(&[
        text_chunk("naïve — ok"),
        call_start(0, "call-a", "shell"),
        call_arguments(0, "{\"command\":\"ls\"}"),
        finish("tool_calls"),
        usage(10, 0, 5),
    ]);
    let whole = assemble(&body).expect("assembles");
    let bytes = body.as_bytes();
    for cut in 1..bytes.len() {
        let mut assembler = StreamAssembler::default();
        let mut events = assembler.push(&bytes[..cut]).expect("first part");
        events.extend(assembler.push(&bytes[cut..]).expect("second part"));
        events.extend(assembler.finish().expect("finishes"));
        assert_eq!(events, whole, "cut at byte {cut}");
    }
}

#[test]
fn stop_with_tool_calls_is_reported_as_tool_use() {
    let body = sse(&[call_start(0, "call-a", "shell"), finish("stop")]);
    let events = assemble(&body).expect("assembles");
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Done {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default()
        })
    );
    // No arguments at all means an empty object.
    assert!(matches!(&events[0], ModelEvent::ToolCall(call) if call.input == json!({})));
}

#[test]
fn other_finish_reasons_are_mapped() {
    let reason = |word: &str| match assemble(&sse(&[finish(word)])).expect("assembles").pop() {
        Some(ModelEvent::Done { stop_reason, .. }) => stop_reason,
        other => panic!("expected Done, got {other:?}"),
    };
    assert_eq!(reason("length"), StopReason::MaxTokens);
    assert_eq!(reason("content_filter"), StopReason::Refusal);
    assert_eq!(
        reason("function_call"),
        StopReason::Other("function_call".into())
    );
}

#[test]
fn keep_alive_lines_and_carriage_returns_are_ignored() {
    let body = format!(
        ": keep-alive\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
        text_chunk("ok"),
        finish("stop")
    );
    let events = assemble(&body).expect("assembles");
    assert_eq!(events[0], ModelEvent::TextDelta("ok".into()));
    assert_eq!(events.len(), 2);
}

#[test]
fn broken_replies_are_errors() {
    let message = |body: &str| match assemble(body) {
        Err(Error::Model(message)) => message,
        other => panic!("expected a model error, got {other:?}"),
    };
    assert_eq!(
        message(&sse(&[text_chunk("half an ans")])),
        "the reply ended before the model finished"
    );
    assert_eq!(
        message(&sse(&[
            call_start(0, "call-a", "shell"),
            call_arguments(0, "{\"command\":"),
            finish("tool_calls")
        ])),
        "arguments of tool call shell are not valid JSON"
    );
    assert_eq!(
        message("data: {not json}\n\n"),
        "a line of the reply is not valid JSON"
    );
    assert_eq!(
        message(&sse(&[json!({"error": {"message": "overloaded"}})])),
        "endpoint reported: overloaded"
    );
}
