//! Compaction: shrinking a history that no longer fits the budget.
//!
//! Two ways, the cheap one first:
//!
//! 1. Clear old tool results. A result is replaced by a line that says it
//!    was removed. The calls stay, so the model still sees what it did.
//! 2. Summarise. A model writes a summary of the oldest messages, and the
//!    summary takes their place.
//!
//! This module holds the parts that need no model. The session makes the
//! model call for a summary, so that the call is counted, traced and
//! checked like every other.

use super::TokenBudget;
use super::budget::{rough_count, rough_tokens};
use crate::engine::{ContentBlock, Message, Role};

/// How a history was shrunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Old tool results were replaced by a note.
    DropOldToolResults,
    /// A model summarised the oldest messages.
    Summarise,
}

impl Strategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::DropOldToolResults => "cleared_tool_results",
            Self::Summarise => "summarised",
        }
    }
}

/// One shrinking of a history, for whoever watches the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compaction {
    pub strategy: Strategy,
    /// Tool results cleared, or messages summarised.
    pub changed: usize,
    /// Estimated input tokens of the next request before and after.
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// The newest tool results are never cleared: the model is working on them.
pub const KEEP_RECENT_RESULTS: usize = 3;

/// A result this small is left alone: the note would save nothing.
pub const SMALL_RESULT_BYTES: usize = 400;

/// In a transcript given to the summarising model, a long tool result is
/// cut to this many characters: its start and its end, since the end of an
/// output often says how the command went.
pub const TRANSCRIPT_RESULT_CHARS: usize = 2000;

/// Stands between the task and the summary in the first message of a
/// summarised history.
pub const SUMMARY_MARKER: &str =
    "\n\n[The earlier part of this session was summarised to save context. The summary:]\n";

/// What the summarising model is told.
pub const SUMMARY_SYSTEM: &str = "You are given the transcript of the first part of an agent's work on a task. \
Another agent goes on with the task and sees your summary in place of the transcript. Write that summary. \
Say what was asked; what was done and found, with the exact names, paths, commands and values that matter; \
what failed and why; and what is left to do. Leave out what no longer matters. Write only the summary.";

fn cleared_note(bytes: usize) -> String {
    format!(
        "[This result was removed to save context: {bytes} bytes. Run the tool again if you need it.]"
    )
}

/// Clears old tool results, oldest first, until the history is at three
/// quarters of the budget. It stops below the budget, so that the next few
/// steps do not each change the history again: a prompt cache is lost at
/// every change.
///
/// Returns the new history and how many results were cleared. `None`: the
/// history fits, or nothing could be cleared.
pub fn clear_old_results(
    messages: &[Message],
    budget: TokenBudget,
) -> Option<(Vec<Message>, usize)> {
    let mut total = rough_count(messages);
    if total <= budget.max_input_tokens {
        return None;
    }
    let target = budget.max_input_tokens / 4 * 3;
    let results = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::ToolResult(_)))
        .count();
    let mut may_clear = results.saturating_sub(KEEP_RECENT_RESULTS);
    let mut messages = messages.to_vec();
    let mut cleared = 0;
    'history: for message in &mut messages {
        for block in &mut message.content {
            let ContentBlock::ToolResult(result) = block else {
                continue;
            };
            if may_clear == 0 || total <= target {
                break 'history;
            }
            may_clear -= 1;
            let bytes = result.content.len();
            if bytes <= SMALL_RESULT_BYTES {
                continue;
            }
            result.content = cleared_note(bytes);
            total = total.saturating_sub(rough_tokens(bytes - result.content.len()));
            cleared += 1;
        }
    }
    (cleared > 0).then_some((messages, cleared))
}

/// Where to cut a history for a summary: the messages before the index are
/// summarised, the rest is kept as it is. The kept part is at most half the
/// budget when that is possible, and starts at a message of the model, so
/// that no tool result is parted from its call.
///
/// `None`: there is nothing before the cut worth a summary.
pub fn summary_cut(messages: &[Message], budget: TokenBudget) -> Option<usize> {
    let keep = budget.max_input_tokens / 2;
    let mut kept = 0u64;
    let mut cut = None;
    for (index, message) in messages.iter().enumerate().rev() {
        kept += rough_count(std::slice::from_ref(message));
        if kept > keep && cut.is_some() {
            break;
        }
        if message.role == Role::Assistant {
            cut = Some(index);
        }
    }
    // The first message is the task. A cut right after it summarises
    // nothing.
    cut.filter(|cut| *cut >= 2)
}

/// The task as the user gave it: the first message without a summary that
/// an earlier compaction put after it.
pub fn task_of(messages: &[Message]) -> String {
    let first: String = messages
        .first()
        .into_iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    match first.split_once(SUMMARY_MARKER) {
        Some((task, _)) => task.to_string(),
        None => first,
    }
}

/// The messages as text for the summarising model. Long tool results are
/// cut. When the whole is over `max_bytes`, the oldest part is left out.
pub fn transcript(messages: &[Message], max_bytes: usize) -> String {
    let mut parts = Vec::new();
    for message in messages {
        for block in &message.content {
            parts.push(match block {
                ContentBlock::Text(text) => match message.role {
                    Role::User => format!("USER:\n{text}"),
                    Role::Assistant => format!("AGENT:\n{text}"),
                },
                ContentBlock::ToolCall(call) => {
                    format!("AGENT CALLS TOOL {}:\n{}", call.name, call.input)
                }
                ContentBlock::ToolResult(result) => {
                    let status = if result.is_error { " (failed)" } else { "" };
                    format!("TOOL RESULT{status}:\n{}", ends_of(&result.content))
                }
                // Only its own dialect can read it.
                ContentBlock::Opaque(_) => continue,
            });
        }
    }
    let mut size: usize = parts.iter().map(|part| part.len() + 2).sum();
    let mut skipped = 0;
    // The first part is the task; it always stays.
    while size > max_bytes && parts.len() > 2 {
        size -= parts.remove(1).len() + 2;
        skipped += 1;
    }
    if skipped > 0 {
        parts.insert(1, format!("[{skipped} older entries left out]"));
    }
    parts.join("\n\n")
}

/// The text, or its start and its end when it is long.
fn ends_of(text: &str) -> String {
    let chars = text.chars().count();
    if chars <= TRANSCRIPT_RESULT_CHARS {
        return text.to_string();
    }
    let half = TRANSCRIPT_RESULT_CHARS / 2;
    let start: String = text.chars().take(half).collect();
    let end: String = text.chars().skip(chars - half).collect();
    format!(
        "{start}\n[... {} characters left out ...]\n{end}",
        chars - 2 * half
    )
}

/// The history after a summary: the task with the summary, then the kept
/// messages.
pub fn with_summary(task: &str, summary: &str, kept: &[Message]) -> Vec<Message> {
    let mut messages = vec![Message::text(
        Role::User,
        format!("{task}{SUMMARY_MARKER}{}", summary.trim()),
    )];
    messages.extend_from_slice(kept);
    messages
}

/// The rough tokens of what a request carries beside its messages.
pub fn rough_overhead(system: Option<&str>, tools: &[crate::engine::ToolDef]) -> u64 {
    let tools: usize = tools
        .iter()
        .map(|tool| tool.name.len() + tool.description.len() + tool.input_schema.to_string().len())
        .sum();
    rough_tokens(system.map_or(0, str::len) + tools)
}
