//! The Claude Messages dialect, without a network: the request body the
//! adapter builds and the events it makes from a streamed reply.

mod common;

use serde_json::{Value, json};

use common::{
    block_delta, block_start, block_stop, claude_sse, message_end, message_start, text_block,
    tool_block,
};
use milyan::Error;
use milyan::engine::{
    ContentBlock, Message, Role, StopReason, ToolCall, ToolDef, ToolResult, Usage,
};
use milyan::providers::anthropic::{
    DEFAULT_MAX_OUTPUT_TOKENS, StreamAssembler, add_cache_markers, wire_request,
};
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
fn assemble(events: Vec<Vec<Value>>) -> milyan::Result<Vec<ModelEvent>> {
    let body = claude_sse(&events.concat());
    let mut assembler = StreamAssembler::default();
    let mut out = assembler.push(body.as_bytes())?;
    out.extend(assembler.finish()?);
    Ok(out)
}

fn thinking_block() -> Vec<Value> {
    vec![
        block_start(
            0,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        block_delta(0, json!({"type": "thinking_delta", "thinking": "Read "})),
        block_delta(0, json!({"type": "thinking_delta", "thinking": "first."})),
        block_delta(0, json!({"type": "signature_delta", "signature": "sig-1"})),
        block_stop(0),
    ]
}

#[test]
fn system_prompt_is_a_field_and_an_output_limit_is_always_sent() {
    let body = wire_request(&request(vec![Message::text(Role::User, "hi")]));
    assert_eq!(body["system"], "Be brief.");
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], DEFAULT_MAX_OUTPUT_TOKENS);
    assert!(body.get("tools").is_none());

    let mut limited = request(vec![Message::text(Role::User, "hi")]);
    limited.system = None;
    limited.max_output_tokens = Some(512);
    let body = wire_request(&limited);
    assert_eq!(body["max_tokens"], 512);
    assert!(body.get("system").is_none());
}

#[test]
fn tool_calls_and_results_go_out_as_blocks() {
    let call = ToolCall {
        id: "toolu_1".into(),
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
            content: vec![
                ContentBlock::Text("and hurry".into()),
                ContentBlock::ToolResult(ToolResult {
                    call_id: "toolu_1".into(),
                    content: "no such file".into(),
                    is_error: true,
                }),
            ],
        },
    ]));
    assert_eq!(
        body["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a.rs"}}
        ]})
    );
    // The result goes before the text, whatever order they were stored in.
    assert_eq!(
        body["messages"][2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "no such file",
                "is_error": true},
            {"type": "text", "text": "and hurry"}
        ]})
    );
}

#[test]
fn opaque_blocks_go_back_unchanged_and_empty_messages_are_left_out() {
    let thinking = json!({"type": "thinking", "thinking": "Read first.", "signature": "sig-1"});
    let body = wire_request(&request(vec![
        Message::text(Role::User, "go"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Opaque(thinking.clone()),
                ContentBlock::Text("ok".into()),
            ],
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text(String::new())],
        },
    ]));
    let messages = body["messages"].as_array().expect("array");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["content"][0], thinking);
}

#[test]
fn cache_markers_go_on_the_system_prompt_and_the_request() {
    let marker = json!({"type": "ephemeral"});
    let mut body = wire_request(&request(vec![Message::text(Role::User, "hi")]));
    let messages = body["messages"].clone();
    add_cache_markers(&mut body);
    assert_eq!(
        body["system"],
        json!([{"type": "text", "text": "Be brief.", "cache_control": marker}])
    );
    assert_eq!(body["cache_control"], marker);
    // The conversation itself is not touched: the endpoint places that marker.
    assert_eq!(body["messages"], messages);

    let mut no_system = request(vec![Message::text(Role::User, "hi")]);
    no_system.system = None;
    let mut body = wire_request(&no_system);
    add_cache_markers(&mut body);
    assert!(body.get("system").is_none());
    assert_eq!(body["cache_control"], marker);
}

#[test]
fn tools_are_listed_with_their_schema() {
    let mut with_tools = request(vec![Message::text(Role::User, "hi")]);
    let schema = json!({"type": "object", "properties": {"path": {"type": "string"}}});
    with_tools.tools = vec![ToolDef {
        name: "read".into(),
        description: "Reads a file.".into(),
        input_schema: schema.clone(),
    }];
    assert_eq!(
        wire_request(&with_tools)["tools"],
        json!([{"name": "read", "description": "Reads a file.", "input_schema": schema}])
    );
}

#[test]
fn text_reply_becomes_deltas_then_done() {
    let events = assemble(vec![
        vec![message_start(40, 0, 0), json!({"type": "ping"})],
        text_block(0, &["Hel", "lo"]),
        message_end("end_turn", 7),
    ])
    .expect("assembles");
    assert_eq!(
        events,
        vec![
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::TextDelta("lo".into()),
            ModelEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 40,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 7
                },
            },
        ]
    );
}

#[test]
fn blocks_keep_their_order_and_tool_arguments_are_joined() {
    let events = assemble(vec![
        vec![message_start(40, 0, 0)],
        thinking_block(),
        text_block(1, &["Reading."]),
        tool_block(2, "toolu_1", "read", &["{\"path\":", " \"a.rs\"}"]),
        tool_block(3, "toolu_2", "shell", &[]),
        message_end("tool_use", 30),
    ])
    .expect("assembles");
    assert_eq!(
        events[..4],
        [
            ModelEvent::Opaque(
                json!({"type": "thinking", "thinking": "Read first.", "signature": "sig-1"})
            ),
            ModelEvent::TextDelta("Reading.".into()),
            ModelEvent::ToolCall(ToolCall {
                id: "toolu_1".into(),
                name: "read".into(),
                input: json!({"path": "a.rs"}),
            }),
            // No argument pieces at all means no arguments.
            ModelEvent::ToolCall(ToolCall {
                id: "toolu_2".into(),
                name: "shell".into(),
                input: json!({}),
            }),
        ]
    );
    assert!(matches!(
        &events[4],
        ModelEvent::Done {
            stop_reason: StopReason::ToolUse,
            ..
        }
    ));
}

#[test]
fn a_block_of_an_unknown_type_is_kept_whole() {
    let block = json!({"type": "redacted_thinking", "data": "abc"});
    let events = assemble(vec![
        vec![block_start(0, block.clone()), block_stop(0)],
        message_end("end_turn", 1),
    ])
    .expect("assembles");
    assert_eq!(events[0], ModelEvent::Opaque(block));
}

#[test]
fn the_three_kinds_of_input_tokens_are_kept_apart() {
    let events = assemble(vec![
        vec![message_start(100, 20, 300)],
        text_block(0, &["ok"]),
        message_end("end_turn", 5),
    ])
    .expect("assembles");
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 100,
                cached_input_tokens: 300,
                cache_write_input_tokens: 20,
                output_tokens: 5
            },
        })
    );
}

#[test]
fn stop_reasons_are_translated() {
    let stop = |reason: &str| {
        let events = assemble(vec![message_end(reason, 1)]).expect("assembles");
        match events.last() {
            Some(ModelEvent::Done { stop_reason, .. }) => stop_reason.clone(),
            other => panic!("expected Done, got {other:?}"),
        }
    };
    assert_eq!(stop("end_turn"), StopReason::EndTurn);
    assert_eq!(stop("tool_use"), StopReason::ToolUse);
    assert_eq!(stop("max_tokens"), StopReason::MaxTokens);
    assert_eq!(stop("refusal"), StopReason::Refusal);
    assert_eq!(stop("pause_turn"), StopReason::Other("pause_turn".into()));
}

#[test]
fn reply_split_at_any_byte_gives_the_same_events() {
    let events = vec![
        vec![message_start(40, 0, 0)],
        thinking_block(),
        text_block(1, &["héllo"]),
        tool_block(2, "toolu_1", "read", &["{\"path\":", " \"a.rs\"}"]),
        message_end("tool_use", 30),
    ];
    let whole = assemble(events.clone()).expect("assembles");
    let body = claude_sse(&events.concat());
    for cut in 1..body.len() {
        let mut assembler = StreamAssembler::default();
        let mut out = assembler.push(&body.as_bytes()[..cut]).expect("first");
        out.extend(assembler.push(&body.as_bytes()[cut..]).expect("second"));
        out.extend(assembler.finish().expect("finish"));
        assert_eq!(out, whole, "cut at byte {cut}");
    }
}

#[test]
fn a_call_cut_off_by_the_output_limit_is_dropped() {
    let cut_off = |reason: &str| {
        assemble(vec![
            text_block(0, &["Writing."]),
            tool_block(1, "toolu_1", "edit", &["{\"path\": \"a.rs\", \"new_te"]),
            message_end(reason, 9),
        ])
    };
    let events = cut_off("max_tokens").expect("assembles");
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[1],
        ModelEvent::Done {
            stop_reason: StopReason::MaxTokens,
            ..
        }
    ));
    // The same broken arguments in a reply that was not cut off are a fault.
    assert_eq!(
        cut_off("tool_use").err(),
        Some(Error::Model(
            "arguments of tool call edit are not valid JSON".into()
        ))
    );
}

#[test]
fn faults_in_the_reply_are_errors() {
    let error =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
    assert_eq!(
        assemble(vec![text_block(0, &["Hi"]), vec![error]]).err(),
        Some(Error::Model("endpoint reported: Overloaded".into()))
    );
    assert_eq!(
        assemble(vec![text_block(0, &["Hi"])]).err(),
        Some(Error::Model(
            "the reply ended before the model finished".into()
        ))
    );
    let mut assembler = StreamAssembler::default();
    assert_eq!(
        assembler.push(b"data: {not json}\n").err(),
        Some(Error::Model("a line of the reply is not valid JSON".into()))
    );
}
