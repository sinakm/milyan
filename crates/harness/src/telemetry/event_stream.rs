//! Event stream: what a session does, as one JSON object per line in a
//! file, written while it happens.
//!
//! It is for a program that runs the harness and shows its work somewhere
//! else, such as a platform that keeps a transcript. Such a program reads
//! this file and never has to take the lines on stderr apart, which are
//! for people and may change.
//!
//! Every line has `type`, `seq` (from 0, without gaps) and `ms` (since the
//! stream was opened). The first line is `started` and names the format's
//! version. The last line is one of `done`, `failed` and `interrupted`; a
//! file that ends without one of them is of a harness that was killed.
//!
//! Every text goes through the redactor before it is written.

use std::fs::File;
use std::io::{LineWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::context::compaction::{Compaction, Strategy};
use crate::engine::session::{Observer, RunOutcome, Stop};
use crate::engine::{ToolCall, ToolResult};
use crate::guardrails::Verdict;
use crate::tools::end::{Ended, Means};
use crate::{Error, Result};

/// The version of the format. It goes up when a field changes its meaning
/// or goes away, not when one is added.
pub const SCHEMA: u32 = 1;

/// The most bytes of one tool result that are written. A longer one is cut
/// and marked: the reader shows the work, it does not replay it.
pub const MAX_RESULT_BYTES: usize = 64 * 1024;

/// Takes the credentials out of a text.
pub type Redact = Arc<dyn Fn(&str) -> String + Send + Sync>;

struct Inner {
    out: LineWriter<File>,
    seq: u64,
    /// The model's text since the last line, kept until something else
    /// happens: a line for each piece would be a line for each word.
    text: String,
    /// Set when a write failed. The session goes on without the stream.
    broken: bool,
}

/// Writes the events of one session to a file.
pub struct EventStream {
    inner: Mutex<Inner>,
    redact: Redact,
    opened: Instant,
}

impl EventStream {
    /// Makes the file, or empties it when it is there, and writes the
    /// `started` line.
    pub fn create(path: &Path, model: &str, redact: Redact) -> Result<Self> {
        let file = File::create(path).map_err(|error| {
            Error::Config(format!("the events file {}: {error}", path.display()))
        })?;
        let stream = Self {
            inner: Mutex::new(Inner {
                out: LineWriter::new(file),
                seq: 0,
                text: String::new(),
                broken: false,
            }),
            redact,
            opened: Instant::now(),
        };
        stream.write(
            "started",
            json!({
                "schema": SCHEMA,
                "harness": env!("CARGO_PKG_VERSION"),
                "model": model,
            }),
        );
        Ok(stream)
    }

    /// The last line of a session that ran to an end of its own.
    ///
    /// `ended`: the call to an end tool that ended the session, if one did.
    /// `completed` is then what that tool means, whatever the model wrote.
    pub fn done(&self, outcome: &RunOutcome, ended: Option<&Ended>) {
        let completed = outcome.stop == Stop::Completed
            && ended.is_none_or(|ended| ended.means == Means::Completed);
        let metrics = &outcome.metrics;
        self.write(
            "done",
            json!({
                "completed": completed,
                "ended_by": ended.map(|ended| json!({
                    "tool": ended.tool,
                    "means": match ended.means {
                        Means::Completed => "completed",
                        Means::Failed => "failed",
                    },
                    "input": self.clean_value(&ended.input),
                })),
                "stop": outcome.stop.label(),
                "detail": outcome.stop.detail(),
                "steps": outcome.steps,
                "model_calls": metrics.model_calls,
                "tool_calls": metrics.tool_calls,
                "tool_errors": metrics.tool_errors,
                "subagents": metrics.subagents,
                "input_tokens": metrics.usage.input_tokens,
                "cached_input_tokens": metrics.usage.cached_input_tokens,
                "cache_write_input_tokens": metrics.usage.cache_write_input_tokens,
                "output_tokens": metrics.usage.output_tokens,
                // Absent when the model has no price in the config: a
                // reader must not take that for free.
                "cost_micro_usd": metrics.cost(),
                "model_ms": millis(metrics.model_time),
                "tool_ms": millis(metrics.tool_time),
            }),
        );
    }

    /// The last line of a session the harness could not run to an end.
    pub fn failed(&self, error: &str) {
        self.write("failed", json!({ "error": error }));
    }

    /// The last line of a session that a signal ended.
    pub fn interrupted(&self, signal: &str) {
        self.write("interrupted", json!({ "signal": signal }));
    }

    fn clean(&self, text: &str) -> String {
        (self.redact)(text)
    }

    /// Redacted as text, so that a credential inside any value goes.
    fn clean_value(&self, value: &Value) -> Value {
        let text = self.clean(&value.to_string());
        serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
    }

    /// Writes the model's waiting text, if any, and then one line.
    fn write(&self, kind: &str, fields: Value) {
        let ms = millis(self.opened.elapsed());
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let text = std::mem::take(&mut inner.text);
        if !text.trim().is_empty() {
            let text = self.clean(&text);
            line(&mut inner, "message", json!({ "text": text }), ms);
        }
        line(&mut inner, kind, fields, ms);
    }
}

fn millis(time: std::time::Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

fn line(inner: &mut Inner, kind: &str, fields: Value, ms: u64) {
    if inner.broken {
        return;
    }
    let mut object = Map::new();
    object.insert("type".into(), kind.into());
    object.insert("seq".into(), inner.seq.into());
    object.insert("ms".into(), ms.into());
    if let Value::Object(fields) = fields {
        object.extend(fields);
    }
    inner.seq += 1;
    if writeln!(inner.out, "{}", Value::Object(object)).is_err() {
        inner.broken = true;
        eprintln!("[events] the events file cannot be written: the session goes on without it");
    }
}

/// `text` cut to at most `limit` bytes, at a character boundary, and
/// whether it was cut.
fn cut(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

impl Observer for EventStream {
    fn text(&self, delta: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.text.push_str(delta);
        }
    }

    fn tool_started(&self, call: &ToolCall) {
        let input = self.clean_value(&call.input);
        self.write(
            "tool_started",
            json!({ "id": call.id, "name": call.name, "input": input }),
        );
    }

    fn tool_finished(&self, call: &ToolCall, result: &ToolResult) {
        let content = self.clean(&result.content);
        let (content, truncated) = cut(&content, MAX_RESULT_BYTES);
        self.write(
            "tool_finished",
            json!({
                "id": call.id,
                "name": call.name,
                "is_error": result.is_error,
                "content": content,
                "truncated": truncated,
                "bytes": result.content.len(),
            }),
        );
    }

    fn guardrail(&self, check: &str, verdict: &Verdict) {
        // Not the rewritten text itself: that is the tool's result.
        let (kind, reason) = match verdict {
            Verdict::Allow => ("allow", None),
            Verdict::Block { reason } => ("block", Some(reason)),
            Verdict::Rewrite { reason, .. } => ("rewrite", Some(reason)),
            Verdict::RequireApproval { prompt } => ("require_approval", Some(prompt)),
            Verdict::Terminate { reason } => ("terminate", Some(reason)),
        };
        self.write(
            "guardrail",
            json!({
                "check": check,
                "verdict": kind,
                "reason": reason.map(|reason| self.clean(reason)),
            }),
        );
    }

    fn compacted(&self, compaction: &Compaction) {
        let strategy = match compaction.strategy {
            Strategy::DropOldToolResults => "drop_old_tool_results",
            Strategy::Summarise => "summarise",
        };
        self.write(
            "compacted",
            json!({
                "strategy": strategy,
                "changed": compaction.changed,
                "tokens_before": compaction.tokens_before,
                "tokens_after": compaction.tokens_after,
            }),
        );
    }

    fn subagent_started(&self, agent: &str, task: &str) {
        self.write(
            "subagent_started",
            json!({ "agent": agent, "task": self.clean(task) }),
        );
    }

    fn subagent_finished(&self, agent: &str, stop: &Stop) {
        self.write(
            "subagent_finished",
            json!({ "agent": agent, "stop": stop.label(), "detail": stop.detail() }),
        );
    }
}

/// Shows a session to two observers.
pub struct Tee(pub Arc<dyn Observer>, pub Arc<dyn Observer>);

impl Observer for Tee {
    fn text(&self, delta: &str) {
        self.0.text(delta);
        self.1.text(delta);
    }
    fn tool_started(&self, call: &ToolCall) {
        self.0.tool_started(call);
        self.1.tool_started(call);
    }
    fn tool_finished(&self, call: &ToolCall, result: &ToolResult) {
        self.0.tool_finished(call, result);
        self.1.tool_finished(call, result);
    }
    fn guardrail(&self, check: &str, verdict: &Verdict) {
        self.0.guardrail(check, verdict);
        self.1.guardrail(check, verdict);
    }
    fn compacted(&self, compaction: &Compaction) {
        self.0.compacted(compaction);
        self.1.compacted(compaction);
    }
    fn subagent_started(&self, agent: &str, task: &str) {
        self.0.subagent_started(agent, task);
        self.1.subagent_started(agent, task);
    }
    fn subagent_finished(&self, agent: &str, stop: &Stop) {
        self.0.subagent_finished(agent, stop);
        self.1.subagent_finished(agent, stop);
    }
}
