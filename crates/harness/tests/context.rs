//! Context: counting tokens, shrinking a history, the in-memory store.
//! Shared state is still a stub.

use futures::executor::block_on;

use serde_json::json;

use milyan::Error;
use milyan::context::budget::TokenCounter;
use milyan::context::compaction::{
    KEEP_RECENT_RESULTS, SUMMARY_MARKER, TRANSCRIPT_RESULT_CHARS, clear_old_results, summary_cut,
    task_of, transcript, with_summary,
};
use milyan::context::shared_state::SharedState;
use milyan::context::store::InMemoryContextStore;
use milyan::context::{ContextStore, TokenBudget};
use milyan::engine::{AgentId, ContentBlock, Message, Role, ToolCall, ToolResult};

const BUDGET: TokenBudget = TokenBudget {
    max_input_tokens: 1_000,
};

#[test]
fn token_counter_starts_rough_and_learns_from_what_the_endpoint_counted() {
    let counter = TokenCounter::new();
    let messages = [Message::text(Role::User, "x".repeat(4000))];
    // Four bytes a token, until something better is known.
    assert_eq!(counter.count(&messages), 1000);

    // The endpoint counted 1500 tokens where the rough count said 1000.
    counter.calibrate(1000, 1500);
    assert_eq!(counter.count(&messages), 1500);
    assert_eq!(counter.to_rough(3000), 2000);

    // A tiny request and a missing count teach nothing.
    counter.calibrate(10, 100);
    counter.calibrate(1000, 0);
    assert_eq!(counter.count(&messages), 1500);
    // One odd report cannot move the ratio without bound.
    counter.calibrate(1000, 1_000_000);
    assert_eq!(counter.count(&messages), 4000);
    counter.calibrate(1_000_000, 1000);
    assert_eq!(counter.count(&messages), 250);
}

fn call(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: id.into(),
            name: "shell".into(),
            input: json!({"command": "ls"}),
        })],
    }
}

fn result(id: &str, bytes: usize) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult(ToolResult {
            call_id: id.into(),
            content: "r".repeat(bytes),
            is_error: false,
        })],
    }
}

/// A task, then `sizes.len()` tool calls with results of these sizes.
fn history(sizes: &[usize]) -> Vec<Message> {
    let mut messages = vec![Message::text(Role::User, "the task")];
    for (n, bytes) in sizes.iter().enumerate() {
        messages.push(call(&format!("call-{n}")));
        messages.push(result(&format!("call-{n}"), *bytes));
    }
    messages
}

fn result_sizes(messages: &[Message]) -> Vec<usize> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result.content.len()),
            _ => None,
        })
        .collect()
}

fn budget(max_input_tokens: u64) -> TokenBudget {
    TokenBudget { max_input_tokens }
}

#[test]
fn old_tool_results_are_cleared_oldest_first_and_only_as_many_as_needed() {
    // Six results of 4000 bytes: about 6000 tokens.
    let messages = history(&[4000; 6]);
    assert_eq!(clear_old_results(&messages, budget(7000)), None);

    // Over a budget of 5000: clear down to three quarters of it, 3750.
    let (cleared, count) = clear_old_results(&messages, budget(5000)).expect("clears");
    assert_eq!(count, 3);
    let sizes = result_sizes(&cleared);
    assert!(sizes[..3].iter().all(|bytes| *bytes < 120), "{sizes:?}");
    assert_eq!(sizes[3..], [4000, 4000, 4000]);
    // The calls stay, and so does the pairing of result and call.
    assert_eq!(cleared.len(), messages.len());
    assert_eq!(cleared[1], messages[1]);
    let ContentBlock::ToolResult(first) = &cleared[2].content[0] else {
        panic!("a result");
    };
    assert_eq!(first.call_id, "call-0");
    assert_eq!(
        first.content,
        "[This result was removed to save context: 4000 bytes. Run the tool again if you need it.]"
    );

    // A little over: one result is enough.
    let (_, count) = clear_old_results(&messages, budget(5900)).expect("clears");
    assert_eq!(count, 2);
}

#[test]
fn the_newest_results_and_small_results_are_never_cleared() {
    // However small the budget, the newest results stay.
    let (cleared, count) = clear_old_results(&history(&[4000; 5]), budget(100)).expect("clears");
    assert_eq!(count, 5 - KEEP_RECENT_RESULTS);
    assert_eq!(result_sizes(&cleared)[2..], [4000, 4000, 4000]);
    assert_eq!(clear_old_results(&history(&[4000; 3]), budget(100)), None);

    // A small result is left as it is; the large one after it is cleared.
    let (cleared, count) =
        clear_old_results(&history(&[300, 4000, 4000, 4000, 4000]), budget(100)).expect("clears");
    assert_eq!(count, 1);
    assert_eq!(result_sizes(&cleared)[0], 300);

    // Clearing twice changes nothing more.
    assert_eq!(clear_old_results(&cleared, budget(100)), None);
}

#[test]
fn a_summary_cut_keeps_the_newest_work_and_never_parts_a_result_from_its_call() {
    // 1 task + 6 pairs, a little over 1000 tokens a pair. Budget 4100:
    // keep about 2050, which is two pairs.
    let messages = history(&[4000; 6]);
    let cut = summary_cut(&messages, budget(4100)).expect("cuts");
    assert_eq!(cut, 9);
    assert_eq!(messages[cut].role, Role::Assistant);

    // One pair alone is over half the budget: it is kept all the same.
    assert_eq!(summary_cut(&messages, budget(1000)), Some(11));
    // Nothing but the task would be summarised.
    assert_eq!(summary_cut(&history(&[4000]), budget(1000)), None);
    assert_eq!(summary_cut(&history(&[]), budget(1000)), None);
}

#[test]
fn a_summarised_history_keeps_the_task_word_for_word_through_every_summary() {
    let messages = history(&[4000; 4]);
    let once = with_summary(&task_of(&messages), "  Listed files.\n", &messages[7..]);
    assert_eq!(once.len(), 3);
    assert_eq!(
        once[0],
        Message::text(Role::User, format!("the task{SUMMARY_MARKER}Listed files."))
    );
    assert_eq!(once[1..], messages[7..]);

    // A second summary replaces the first; the task is not summarised.
    assert_eq!(task_of(&once), "the task");
    let twice = with_summary(&task_of(&once), "Listed files twice.", &[]);
    assert_eq!(
        twice,
        [Message::text(
            Role::User,
            format!("the task{SUMMARY_MARKER}Listed files twice.")
        )]
    );
}

#[test]
fn a_transcript_shows_the_work_and_cuts_what_is_long() {
    let mut messages = history(&[10, 5000]);
    messages.push(Message::text(Role::Assistant, "Two files."));
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult(ToolResult {
            call_id: "call-9".into(),
            content: "no such file".into(),
            is_error: true,
        })],
    });
    let text = transcript(&messages, usize::MAX);
    assert!(text.starts_with(
        "USER:\nthe task\n\nAGENT CALLS TOOL shell:\n{\"command\":\"ls\"}\n\nTOOL RESULT:\nrrrrrrrrrr\n\n"
    ));
    // A long result keeps its start and its end.
    let half = "r".repeat(TRANSCRIPT_RESULT_CHARS / 2);
    assert!(text.contains(&format!(
        "TOOL RESULT:\n{half}\n[... 3000 characters left out ...]\n{half}\n\nAGENT:"
    )));
    assert!(text.ends_with("AGENT:\nTwo files.\n\nTOOL RESULT (failed):\nno such file"));

    // Too long for the model that reads it: the oldest entries go, the
    // task stays.
    let short = transcript(&messages, 300);
    assert!(short.len() < 400, "{}", short.len());
    assert!(short.starts_with("USER:\nthe task\n\n[4 older entries left out]\n\n"));
    assert!(short.ends_with("TOOL RESULT (failed):\nno such file"));
}

#[test]
fn a_store_takes_a_shrunk_history_in_place_of_the_old_one() {
    let store = InMemoryContextStore::new();
    let main = AgentId::new("main");
    let built = block_on(async {
        for message in history(&[4000; 2]) {
            store.append(&main, message).await.expect("appends");
        }
        let short = vec![Message::text(Role::User, "the task, summarised")];
        store.replace(&main, short).await.expect("replaces");
        store
            .append(&main, Message::text(Role::Assistant, "next"))
            .await
            .expect("appends");
        store.build(&main, BUDGET).await.expect("builds")
    });
    assert_eq!(
        built,
        [
            Message::text(Role::User, "the task, summarised"),
            Message::text(Role::Assistant, "next")
        ]
    );
}

#[test]
fn shared_state_is_a_stub() {
    let state = SharedState::new();
    let missing = Error::NotImplemented("shared state");
    assert_eq!(state.get("findings"), Err(missing.clone()));
    assert_eq!(
        state.put(&AgentId::new("sub-1"), "findings", "none"),
        Err(missing.clone())
    );
    assert_eq!(state.keys(), Err(missing));
}

#[test]
fn context_store_keeps_one_history_per_agent() {
    let store: Box<dyn ContextStore> = Box::new(InMemoryContextStore::new());
    let (main, sub) = (AgentId::new("main"), AgentId::new("sub-1"));
    let (main_history, sub_history, stranger_history) = block_on(async {
        store
            .append(&main, Message::text(Role::User, "task"))
            .await
            .expect("appends");
        store
            .append(&main, Message::text(Role::Assistant, "done"))
            .await
            .expect("appends");
        store
            .append(&sub, Message::text(Role::User, "subtask"))
            .await
            .expect("appends");
        (
            store.build(&main, BUDGET).await.expect("builds"),
            store.build(&sub, BUDGET).await.expect("builds"),
            store
                .build(&AgentId::new("nobody"), BUDGET)
                .await
                .expect("builds"),
        )
    });
    assert_eq!(
        main_history,
        [
            Message::text(Role::User, "task"),
            Message::text(Role::Assistant, "done")
        ]
    );
    assert_eq!(sub_history, [Message::text(Role::User, "subtask")]);
    assert!(stranger_history.is_empty());
}
