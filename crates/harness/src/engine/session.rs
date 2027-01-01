//! The session: one task, one agent, one loop.
//!
//! Each pass of the loop is a step: send the history to the model, run the
//! tools it asks for, add the results to the history. The loop ends when the
//! model answers without asking for a tool, a guardrail ends the session, or
//! the step limit or the time limit is reached.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::join_all;

use crate::context::budget::{TokenCounter, rough_count};
use crate::context::compaction::{self, Compaction, Strategy};
use crate::context::{ContextLimits, ContextStore, TokenBudget};
use crate::engine::workspace::{Joined, Workspaces};
use crate::engine::{
    AgentId, CallContext, ContentBlock, Message, Role, StopReason, ToolCall, ToolDef, ToolResult,
    Usage,
};
use crate::guardrails::execution::budget_manager;
use crate::guardrails::pipeline::{Outcome, Pipeline};
use crate::guardrails::{GuardEvent, Record, Verdict};
use crate::providers::limiter::RateLimiter;
use crate::providers::pricing::PriceTable;
use crate::providers::{ASSUMED_OUTPUT_TOKENS, Estimate, ModelEvent, ModelProvider, ModelRequest};
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::otlp::ERROR_ATTRIBUTE;
use crate::telemetry::{AttrValue, SpanId, SpanKind, Telemetry};
use crate::tools::NestedCalls;
use crate::tools::end::{EndTools, Ended, Means};
use crate::tools::router::ToolRouter;
use crate::{Error, Result};

/// The system prompt used when the caller sets none.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are a coding agent working in a workspace directory. \
Use the tools to inspect files, change files and run commands. Paths are relative to the \
workspace root. When the task is done, reply with a short summary of what you did.";

/// The system prompt for a session whose sandbox is a task's own image: there
/// is no workspace directory, and the task names its own paths.
pub const IMAGE_SYSTEM_PROMPT: &str = "You are an agent working in a terminal inside a Linux \
container. Use the tools to inspect files, change files and run commands. Commands start in the \
container's working directory; a path is absolute or relative to that directory. Each command \
must end within 120 seconds, so run long work in the background and check on it. When the task \
is done, reply with a short summary of what you did.";

/// The step limit used when the caller sets none.
pub const DEFAULT_MAX_STEPS: u32 = 50;

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The model gave its final answer.
    Completed,
    /// The step limit was reached before the model finished.
    StepLimit,
    /// The time limit was reached before the model finished.
    TimeLimit,
    /// The model's reply was cut off by its output token limit.
    MaxTokens,
    /// The model or the provider's safety system declined to answer.
    Refused,
    /// The model stopped for a reason the harness does not know. Holds the
    /// provider's own word for it.
    ModelStopped { reason: String },
    /// A guardrail check ended the session.
    Guardrail { check: String, reason: String },
}

impl Stop {
    /// A few words for a report.
    pub fn label(&self) -> &'static str {
        match self {
            Stop::Completed => "completed",
            Stop::StepLimit => "step limit",
            Stop::TimeLimit => "time limit",
            Stop::MaxTokens => "reply cut off",
            Stop::Refused => "refused",
            Stop::ModelStopped { .. } => "model stopped",
            Stop::Guardrail { .. } => "guardrail",
        }
    }

    /// What the label leaves out: which check ended the session and why,
    /// or the provider's word for an unknown stop.
    pub fn detail(&self) -> Option<String> {
        match self {
            Stop::Guardrail { check, reason } => Some(format!("{check}: {reason}")),
            Stop::ModelStopped { reason } => Some(reason.clone()),
            _ => None,
        }
    }
}

/// What a session produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub stop: Stop,
    /// Text of the model's last reply.
    pub final_text: String,
    /// Model calls made.
    pub steps: u32,
    pub metrics: SessionMetrics,
}

/// What a session did, also when the harness could not carry it through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measured {
    /// Why the session ended. `Err` means the harness itself failed.
    pub ended: Result<Stop>,
    /// Text of the model's last reply.
    pub final_text: String,
    /// Model calls made, a failed last one included.
    pub steps: u32,
    /// What every call that ended used. What a failed or dropped model call
    /// used is not known here, as no endpoint reported it.
    pub metrics: SessionMetrics,
}

/// How far a session has come.
#[derive(Default)]
struct Progress {
    final_text: String,
    steps: u32,
}

/// Counts for a piece of work, added to a larger count when this is dropped.
/// So they are not lost when the work fails, or is itself dropped at the time
/// limit.
struct Counted<'a, 'm> {
    metrics: SessionMetrics,
    into: &'a Mutex<&'m mut SessionMetrics>,
}

impl<'a, 'm> Counted<'a, 'm> {
    fn new(into: &'a Mutex<&'m mut SessionMetrics>) -> Self {
        Self {
            metrics: SessionMetrics::default(),
            into,
        }
    }
}

impl Drop for Counted<'_, '_> {
    fn drop(&mut self) {
        self.into
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .merge(&self.metrics);
    }
}

/// Watches a session as it runs. Every method does nothing by default, so an
/// observer implements only what it wants to see.
pub trait Observer: Send + Sync {
    /// The next piece of the model's text. When a check can refuse an
    /// answer, text comes one whole reply at a time, and a refused answer
    /// does not come at all.
    fn text(&self, _delta: &str) {}
    /// A tool call passed its checks and is about to run.
    fn tool_started(&self, _call: &ToolCall) {}
    fn tool_finished(&self, _call: &ToolCall, _result: &ToolResult) {}
    /// A check returned a verdict other than allow.
    fn guardrail(&self, _check: &str, _verdict: &Verdict) {}
    /// The history was shrunk to fit the context window.
    fn compacted(&self, _compaction: &Compaction) {}
    /// A subagent got a task.
    fn subagent_started(&self, _agent: &str, _task: &str) {}
    /// A subagent ended.
    fn subagent_finished(&self, _agent: &str, _stop: &Stop) {}
}

/// An observer that ignores everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct Silent;

impl Observer for Silent {}

/// Shows a subagent's work to the observer of its session, without the
/// subagent's text: only the main agent's text is the session's answer.
struct ForSubagent(Arc<dyn Observer>);

impl Observer for ForSubagent {
    fn tool_started(&self, call: &ToolCall) {
        self.0.tool_started(call);
    }
    fn tool_finished(&self, call: &ToolCall, result: &ToolResult) {
        self.0.tool_finished(call, result);
    }
    fn guardrail(&self, check: &str, verdict: &Verdict) {
        self.0.guardrail(check, verdict);
    }
    fn compacted(&self, compaction: &Compaction) {
        self.0.compacted(compaction);
    }
    fn subagent_started(&self, agent: &str, task: &str) {
        self.0.subagent_started(agent, task);
    }
    fn subagent_finished(&self, agent: &str, stop: &Stop) {
        self.0.subagent_finished(agent, stop);
    }
}

/// The tool with which an agent gives a task to a subagent.
pub const SUBAGENT_TOOL: &str = "run_subagent";

/// Added to the system prompt of a subagent.
const SUBAGENT_SYSTEM: &str = "You are a subagent. Another agent gave you the task below. It sees \
only your final answer, nothing of your work. Put everything it needs into that answer, with the \
exact names, paths and values. You cannot ask it questions: when something is unclear, decide, \
and say in your answer what you decided.";

/// Added for a subagent that works in a fork of the workspace.
const SUBAGENT_FORK_SYSTEM: &str = " You work in a copy of the workspace, made for you alone. \
Give paths relative to the directory you start in. When you finish, your file changes are applied \
to the workspace. Files that git ignores, such as build output, are not in your copy.";

/// Whether an agent may give tasks to subagents, and how many.
#[derive(Debug, Clone)]
pub struct Subagents {
    /// How deep subagents may be nested. 1: the main agent has subagents,
    /// and they have none.
    pub max_depth: u32,
    /// The most subagents of one agent that run at the same time.
    pub max_parallel: u32,
    /// Subagents started in this session so far, for their names.
    started: Arc<AtomicU32>,
}

impl Subagents {
    pub fn new(max_depth: u32, max_parallel: u32) -> Self {
        Self {
            max_depth,
            max_parallel: max_parallel.max(1),
            started: Arc::default(),
        }
    }
}

/// Asks a person whether something a check paused may go ahead.
#[async_trait]
pub trait Approver: Send + Sync {
    /// `prompt` says what is about to happen. True lets it happen.
    async fn approve(&self, check: &str, prompt: &str) -> bool;
}

/// Nobody can be asked: every request is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoApprover;

#[async_trait]
impl Approver for NoApprover {
    async fn approve(&self, _check: &str, _prompt: &str) -> bool {
        false
    }
}

/// A count as a span attribute.
fn count(value: u64) -> AttrValue {
    AttrValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

/// Everything one session is wired to. Build it with a struct literal; every
/// part is a trait object or plain data, so tests swap any of them.
pub struct Session {
    pub ctx: CallContext,
    /// Model id as the endpoint knows it.
    pub model: String,
    pub system: Option<String>,
    pub provider: Arc<dyn ModelProvider>,
    pub limiter: RateLimiter,
    pub tools: ToolRouter,
    pub context: Arc<dyn ContextStore>,
    /// When to shrink the history. `None`: never; a session that outgrows
    /// the model's context window fails at the endpoint.
    pub context_limits: Option<ContextLimits>,
    /// Estimates the tokens of a request, and learns from each reply.
    pub tokens: TokenCounter,
    /// `None`: the agent has no subagents.
    pub subagents: Option<Subagents>,
    /// Gives each subagent that runs beside others a workspace of its
    /// own. `None`: they share the session's.
    pub workspaces: Option<Arc<dyn Workspaces>>,
    pub guardrails: Pipeline,
    pub telemetry: Arc<dyn Telemetry>,
    pub prices: PriceTable,
    pub observer: Arc<dyn Observer>,
    /// Who is asked when a check wants a person's approval for a tool call.
    pub approver: Arc<dyn Approver>,
    /// The most model calls the session may make.
    pub max_steps: u32,
    /// The longest the session may run. At the limit the step in progress is
    /// dropped: tokens of a model call that had not finished are not
    /// counted, and a command still running in the sandbox goes on until its
    /// own limit or until [`crate::sandbox::Sandbox::stop_commands`]. `None`
    /// sets no limit.
    pub max_wall_time: Option<Duration>,
    /// Names and values written on the session's span, so a trace can be
    /// found by what the session was for: a benchmark task, a run number.
    pub labels: Vec<(&'static str, String)>,
    /// Tools by which the model says how the task ended. A call to one
    /// ends the session: no later call of the same reply runs. A call that
    /// says the task is completed is checked like an answer first, and the
    /// session goes on when a check refuses it. `None`: the model's last
    /// answer ends the session.
    pub end_tools: Option<Arc<EndTools>>,
    /// The longest reply to ask the model for, in tokens. `None`: what the
    /// endpoint gives by itself. Near the end of the budget the session asks
    /// for less.
    pub max_output_tokens: Option<u32>,
}

/// The most tokens a summary of old messages may have.
const SUMMARY_OUTPUT_TOKENS: u32 = 4000;

/// The shortest reply worth a model call. With less left the budget check
/// refuses the call.
const LEAST_REPLY_TOKENS: u32 = 256;

/// What becomes of the text of a reply while it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Text {
    /// The agent's own words, shown as they come.
    Live,
    /// The agent's own words, held back: a check may refuse them.
    Held,
    /// A summary for the history. Nobody sees it.
    Internal,
}

/// The estimate of a running model call, given back to the budget when the
/// call fails or is dropped before its end.
struct Booked<'a> {
    session: &'a Session,
    estimate: Estimate,
    settled: bool,
}

impl Booked<'_> {
    fn settle(&mut self, usage: Option<Usage>) {
        self.settled = true;
        let session = self.session;
        session.guardrails.record(&Record::ModelCall {
            model: &session.model,
            estimate: self.estimate,
            usage,
            cost_micro_usd: usage
                .and_then(|usage| session.prices.cost_micro_usd(&session.model, usage)),
        });
    }
}

impl Drop for Booked<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(None);
        }
    }
}

/// One model reply, collected from its stream.
struct Reply {
    /// All text of the reply, joined.
    text: String,
    calls: Vec<ToolCall>,
    /// Every block of the reply in the order it arrived. This, not `text`
    /// and `calls`, goes into the history: some dialects reject a reply that
    /// comes back reordered.
    content: Vec<ContentBlock>,
    stop_reason: StopReason,
}

impl Session {
    /// Runs the task to its end. `Err` means the harness itself failed: the
    /// endpoint was unreachable, a tool source broke. A task the model could
    /// not finish is `Ok` with a [`Stop`] that says why.
    pub async fn run(&self, task: &str) -> Result<RunOutcome> {
        let measured = self.run_measured(task).await;
        Ok(RunOutcome {
            stop: measured.ended?,
            final_text: measured.final_text,
            steps: measured.steps,
            metrics: measured.metrics,
        })
    }

    /// [`Session::run`] for a caller that also wants to know what a failed
    /// session used.
    pub async fn run_measured(&self, task: &str) -> Measured {
        let mut progress = Progress::default();
        let mut metrics = SessionMetrics::default();
        let ended = self
            .run_under(task, None, &mut progress, &mut metrics)
            .await;
        Measured {
            ended,
            final_text: progress.final_text,
            steps: progress.steps,
            metrics,
        }
    }

    /// Runs the task with the span the session's span belongs under: the
    /// tool call that started a subagent. `progress` and `metrics` are kept
    /// up to date as it runs.
    async fn run_under(
        &self,
        task: &str,
        parent: Option<SpanId>,
        progress: &mut Progress,
        metrics: &mut SessionMetrics,
    ) -> Result<Stop> {
        let telemetry = &self.telemetry;
        let agent = self.ctx.agent.as_str();
        let span =
            telemetry.start_span(SpanKind::Session, &format!("invoke_agent {agent}"), parent);
        let text = |value: &str| AttrValue::Str(value.to_string());
        telemetry.set_attribute(span, "gen_ai.operation.name", text("invoke_agent"));
        telemetry.set_attribute(span, "gen_ai.agent.name", text(agent));
        telemetry.set_attribute(span, "gen_ai.request.model", text(&self.model));
        telemetry.set_attribute(
            span,
            "gen_ai.conversation.id",
            text(self.ctx.session.as_str()),
        );
        for (key, value) in &self.labels {
            telemetry.set_attribute(span, key, text(value));
        }
        let ended = self.run_steps(task, span, progress, metrics).await;
        self.count_judge(metrics);
        let usage = metrics.usage;
        telemetry.set_attribute(span, "milyan.steps", count(u64::from(progress.steps)));
        telemetry.set_attribute(span, "milyan.tool_calls", count(metrics.tool_calls));
        telemetry.set_attribute(span, "gen_ai.usage.input_tokens", count(usage.input_tokens));
        telemetry.set_attribute(
            span,
            "milyan.usage.cached_input_tokens",
            count(usage.cached_input_tokens),
        );
        telemetry.set_attribute(
            span,
            "gen_ai.usage.output_tokens",
            count(usage.output_tokens),
        );
        if let Some(cost) = metrics.cost() {
            telemetry.set_attribute(span, "milyan.cost_micro_usd", count(cost));
        }
        if metrics.judge_calls > 0 {
            telemetry.set_attribute(span, "milyan.judge.calls", count(metrics.judge_calls));
            telemetry.set_attribute(span, "milyan.judge.tokens", count(metrics.judge_tokens));
        }
        match &ended {
            Ok(stop) => {
                telemetry.set_attribute(span, "milyan.stop", text(stop.label()));
                // A session that did not complete is worth finding in a
                // backend, so it is marked as failed there.
                if *stop != Stop::Completed {
                    telemetry.set_attribute(span, ERROR_ATTRIBUTE, text(stop.label()));
                }
            }
            Err(_) => telemetry.set_attribute(span, ERROR_ATTRIBUTE, text("harness_error")),
        }
        telemetry.end_span(span);
        ended
    }

    async fn run_steps(
        &self,
        task: &str,
        session_span: SpanId,
        progress: &mut Progress,
        metrics: &mut SessionMetrics,
    ) -> Result<Stop> {
        let agent = &self.ctx.agent;
        if let Some(stop) = self.refused(&GuardEvent::Input(task)).await {
            return Ok(stop);
        }
        self.guardrails.record(&Record::Task {
            ctx: &self.ctx,
            text: task,
        });
        self.context
            .append(agent, Message::text(Role::User, task))
            .await?;

        let deadline = self
            .max_wall_time
            .map(|limit| tokio::time::Instant::now() + limit);
        while progress.steps < self.max_steps {
            progress.steps += 1;
            let step_span = self.telemetry.start_span(
                SpanKind::Step,
                &format!("step {}", progress.steps),
                Some(session_span),
            );
            // Closes the step span on every way out of this pass.
            let step = self.step(step_span, metrics, &mut progress.final_text);
            let step = match deadline {
                None => Some(step.await),
                Some(deadline) => tokio::time::timeout_at(deadline, step).await.ok(),
            };
            self.telemetry.end_span(step_span);
            let Some(step) = step else {
                return Ok(Stop::TimeLimit);
            };
            if let Some(stop) = step? {
                return Ok(stop);
            }
        }
        Ok(Stop::StepLimit)
    }

    /// One pass of the loop. `Some(stop)` ends the session.
    async fn step(
        &self,
        span: SpanId,
        metrics: &mut SessionMetrics,
        final_text: &mut String,
    ) -> Result<Option<Stop>> {
        let agent = &self.ctx.agent;
        let mut tools = self.tools.visible_tools(&self.ctx).await?;
        tools.extend(self.subagent_tool());
        let messages = match self.fit(&tools, span, metrics).await? {
            Ok(messages) => messages,
            Err(stop) => return Ok(Some(stop)),
        };
        let mut request = ModelRequest {
            model: self.model.clone(),
            system: self.system.clone(),
            messages,
            tools,
            max_output_tokens: self.max_output_tokens,
        };
        let cut_to = self.fit_budget(&mut request);
        if let Some(stop) = self.refused(&GuardEvent::ModelCall(&request)).await {
            return Ok(Some(stop));
        }

        let held = self.guardrails.can_refuse_output();
        let how = if held { Text::Held } else { Text::Live };
        let reply = self.call_model(request, span, metrics, how).await?;
        let mut accept = || {
            if held && !reply.text.is_empty() {
                self.observer.text(&reply.text);
            }
            *final_text = reply.text.clone();
        };
        if !held {
            accept();
        }

        self.context
            .append(
                agent,
                Message {
                    role: Role::Assistant,
                    content: reply.content,
                },
            )
            .await?;

        if !reply.calls.is_empty() {
            // Text beside an end tool call is part of an answer. Scripts can
            // call end tools too, so only the end of the calls tells.
            let wait = held && self.end_tools.is_some();
            if held && !wait {
                accept();
            }
            let mut refused = false;
            let mut results = Vec::new();
            let mut rest = &reply.calls[..];
            while !rest.is_empty() {
                // Tasks for subagents that come one after the other in a
                // reply run at the same time. Everything else runs in turn.
                let together = self.runs_together(rest);
                let (now, later) = rest.split_at(together.max(1));
                rest = later;
                // Subagents that run beside others each work in a
                // workspace of their own.
                let apart = now.len() > 1;
                // Each counts for itself, and its work is counted here
                // however it ends.
                let shared = Mutex::new(&mut *metrics);
                let ran = join_all(now.iter().map(|call| {
                    let shared = &shared;
                    async move {
                        let mut counted = Counted::new(shared);
                        self.run_tool(call, span, &mut counted.metrics, apart).await
                    }
                }))
                .await;
                for ran in ran {
                    match ran? {
                        Ok(result) => results.push(ContentBlock::ToolResult(result)),
                        Err(stop) => return Ok(Some(stop)),
                    }
                }
                if self.ended().is_some() {
                    break;
                }
            }
            let mut stop = None;
            if let Some(ended) = self.ended() {
                stop = Some(Stop::Completed);
                // Giving up is not an answer to check.
                if ended.means == Means::Completed {
                    match self.judge_answer(&end_answer(&reply.text, &ended)).await {
                        Answer::Accepted => {}
                        Answer::Again(note) => {
                            refused = true;
                            stop = None;
                            self.reopen();
                            // In place of the result that said the session
                            // ends now.
                            if let Some(ContentBlock::ToolResult(result)) = results.last_mut() {
                                result.content = note;
                                result.is_error = true;
                            }
                        }
                        Answer::End(why) => {
                            refused = true;
                            stop = Some(why);
                            self.reopen();
                        }
                    }
                }
                // Endpoints want a result for every call of a reply.
                results.extend(rest.iter().map(|call| {
                    ContentBlock::ToolResult(ToolResult {
                        call_id: call.id.clone(),
                        content: format!(
                            "Not run: it came after a call that ends the session. Calls that \
                             are still needed go before it, {} included.",
                            call.name
                        ),
                        is_error: true,
                    })
                }));
            }
            if wait && !refused {
                accept();
            }
            self.context
                .append(
                    agent,
                    Message {
                        role: Role::User,
                        content: results,
                    },
                )
                .await?;
            return Ok(stop);
        }

        // Only a reply the model chose to end counts as an answer.
        let broken_off = match reply.stop_reason {
            // `ToolUse` with no tool call: some endpoints say so when the
            // model changed its mind. Treat what it wrote as its answer.
            StopReason::EndTurn | StopReason::ToolUse => None,
            StopReason::MaxTokens => Some(match cut_to {
                None => Stop::MaxTokens,
                Some(tokens) => Stop::Guardrail {
                    check: budget_manager::NAME.into(),
                    reason: format!(
                        "the budget had room for a reply of {tokens} tokens, and the reply \
                             was cut off there"
                    ),
                },
            }),
            StopReason::Refusal => Some(Stop::Refused),
            StopReason::Other(reason) => Some(Stop::ModelStopped { reason }),
        };
        if let Some(stop) = broken_off {
            // It ends the session either way. The checks only decide
            // whether anyone sees what there is of it.
            if held
                && !reply.text.is_empty()
                && matches!(self.judge_answer(&reply.text).await, Answer::Accepted)
            {
                accept();
            }
            return Ok(Some(stop));
        }

        match self.judge_answer(&reply.text).await {
            Answer::Accepted => {
                if held {
                    accept();
                }
                Ok(Some(Stop::Completed))
            }
            Answer::Again(note) => {
                self.context
                    .append(agent, Message::text(Role::User, note))
                    .await?;
                Ok(None)
            }
            Answer::End(stop) => Ok(Some(stop)),
        }
    }

    /// Lowers the longest reply the request allows to what the budget has
    /// room for. `Some` is the new limit, when it is lower.
    fn fit_budget(&self, request: &mut ModelRequest) -> Option<u32> {
        let wanted = request.max_output_tokens.unwrap_or(ASSUMED_OUTPUT_TOKENS);
        let room = u32::try_from(self.guardrails.output_room(request)?).unwrap_or(u32::MAX);
        if room >= wanted {
            return None;
        }
        let limit = room.max(LEAST_REPLY_TOKENS.min(wanted));
        request.max_output_tokens = Some(limit);
        Some(limit)
    }

    /// Runs the output checks on what the agent wants to end with.
    async fn judge_answer(&self, answer: &str) -> Answer {
        let judged = self.guard(&GuardEvent::Output(answer)).await;
        let check = judged.decided_by.unwrap_or_default();
        match judged.verdict {
            Verdict::Allow => Answer::Accepted,
            Verdict::Block { reason } | Verdict::Rewrite { reason, .. } => Answer::Again(format!(
                "Your answer was not accepted by check {check}: {reason}"
            )),
            Verdict::RequireApproval { prompt } => Answer::End(Stop::Guardrail {
                check,
                reason: no_approval(&prompt),
            }),
            Verdict::Terminate { reason } => Answer::End(Stop::Guardrail { check, reason }),
        }
    }

    /// The call to an end tool, once there is one.
    fn ended(&self) -> Option<Ended> {
        self.end_tools.as_ref()?.ended()
    }

    fn reopen(&self) {
        if let Some(tools) = &self.end_tools {
            tools.reopen();
        }
    }

    /// The tool that starts a subagent, when this agent may have one.
    fn subagent_tool(&self) -> Option<ToolDef> {
        let subagents = self.subagents.as_ref()?;
        if self.ctx.depth >= subagents.max_depth {
            return None;
        }
        Some(ToolDef {
            name: SUBAGENT_TOOL.into(),
            description: format!(
                "Gives a task to another agent. It works in the same workspace with the same \
                 tools, in a context of its own, and you get only its final answer. Use it for \
                 work that takes much reading or many steps and whose details you do not need: \
                 finding something in a large codebase, looking into one question, a change \
                 that stands on its own. Do the small things yourself: a subagent starts from \
                 nothing.\n\
                 The subagent knows nothing of this conversation. Put everything it needs into \
                 `task`: what to do, where, what you already know, and what to report back.\n\
                 Several calls in one reply run at the same time, at most {}. They share the \
                 files of the workspace: give tasks that run together different files to change.",
                subagents.max_parallel
            ),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "The whole task, for an agent that has no other context."
                    }
                },
                "required": ["task"]
            }),
        })
    }

    /// How many calls at the start of `calls` run at the same time: tasks
    /// for subagents, as far as the limit allows. 0 or 1: the first call
    /// runs alone.
    fn runs_together(&self, calls: &[ToolCall]) -> usize {
        let Some(subagents) = &self.subagents else {
            return 1;
        };
        calls
            .iter()
            .take(subagents.max_parallel as usize)
            .take_while(|call| call.name == SUBAGENT_TOOL)
            .count()
    }

    /// Runs a subagent on the task in `call` and gives its answer as the
    /// result of the call.
    fn run_subagent<'a>(
        &'a self,
        call: &'a ToolCall,
        subagents: &'a Subagents,
        span: SpanId,
        metrics: &'a mut SessionMetrics,
        apart: bool,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult>> + Send + 'a>> {
        // A session inside a session: the future is boxed and its type
        // written out, or it would contain itself.
        Box::pin(async move {
            let result = |content: String, is_error: bool| ToolResult {
                call_id: call.id.clone(),
                content,
                is_error,
            };
            let Some(task) = call.input.get("task").and_then(serde_json::Value::as_str) else {
                return Ok(result("missing string argument: task".into(), true));
            };
            if self.ctx.depth >= subagents.max_depth {
                return Ok(result(
                    "a subagent at this depth may not start another. Do the work yourself.".into(),
                    true,
                ));
            }
            let number = subagents.started.fetch_add(1, Ordering::Relaxed) + 1;
            let agent = AgentId::new(format!("sub-{number}"));
            // Beside other subagents it works in a fork of the workspace,
            // where there is a way to make one.
            let fork = match &self.workspaces {
                Some(workspaces) if apart => workspaces.fork(&agent).await,
                _ => None,
            };
            let mut system = match &self.system {
                Some(system) => format!("{system}\n\n{SUBAGENT_SYSTEM}"),
                None => SUBAGENT_SYSTEM.to_string(),
            };
            if fork.is_some() {
                system.push_str(SUBAGENT_FORK_SYSTEM);
            }
            let child = Session {
                ctx: CallContext {
                    agent: agent.clone(),
                    depth: self.ctx.depth + 1,
                    ..self.ctx.clone()
                },
                model: self.model.clone(),
                system: Some(system),
                provider: self.provider.clone(),
                limiter: self.limiter.clone(),
                tools: match &fork {
                    Some(fork) => fork.tools.clone(),
                    None => self.tools.clone(),
                },
                workspaces: match &fork {
                    Some(fork) => Some(fork.workspaces.clone()),
                    None => self.workspaces.clone(),
                },
                // One store for the session; each agent has its own history
                // in it.
                context: self.context.clone(),
                context_limits: self.context_limits,
                tokens: TokenCounter::new(),
                subagents: self.subagents.clone(),
                // The same checks with the same state: a subagent spends the
                // session's budget and is held to the session's policy.
                guardrails: self.guardrails.clone(),
                telemetry: self.telemetry.clone(),
                prices: self.prices.clone(),
                observer: Arc::new(ForSubagent(self.observer.clone())),
                approver: self.approver.clone(),
                max_steps: self.max_steps,
                max_wall_time: self.max_wall_time,
                labels: Vec::new(),
                // A subagent answers its parent.
                end_tools: None,
                max_output_tokens: self.max_output_tokens,
            };
            self.observer.subagent_started(agent.as_str(), task);
            metrics.subagents += 1;
            let mut progress = Progress::default();
            let ended = {
                let shared = Mutex::new(&mut *metrics);
                let mut counted = Counted::new(&shared);
                child
                    .run_under(task, Some(span), &mut progress, &mut counted.metrics)
                    .await
            };
            // Whatever became of the subagent, its fork is brought back
            // and removed.
            let joined = match (&self.workspaces, fork) {
                (Some(workspaces), Some(fork)) => Some(workspaces.join(fork).await),
                _ => None,
            };
            let stop = ended?;
            let final_text = progress.final_text;
            self.observer.subagent_finished(agent.as_str(), &stop);

            // What became of its file changes is part of the answer.
            let (files, files_lost) = match &joined {
                None | Some(Joined::Unchanged) => (String::new(), false),
                Some(Joined::Applied { files }) => (
                    format!(
                        "\n\n[The subagent worked in a copy of the workspace. Its changes to \
                         {files} file(s) are now in the workspace.]"
                    ),
                    false,
                ),
                Some(Joined::Conflict { patch, why }) => (
                    format!(
                        "\n\n[The subagent worked in a copy of the workspace. Its file changes \
                         were NOT applied: they do not fit what the workspace has become \
                         ({why}). They are saved as a patch in the file {patch}. Read it, and \
                         make the changes that are still wanted yourself.]"
                    ),
                    true,
                ),
                Some(Joined::Failed(why)) => (
                    format!(
                        "\n\n[The subagent worked in a copy of the workspace. Its file changes \
                         are lost: they could not be brought back ({why}).]"
                    ),
                    true,
                ),
            };
            if let Some(joined) = &joined {
                let label = match joined {
                    Joined::Unchanged => "unchanged",
                    Joined::Applied { .. } => "applied",
                    Joined::Conflict { .. } => "conflict",
                    Joined::Failed(_) => "failed",
                };
                self.telemetry.set_attribute(
                    span,
                    "milyan.subagent.workspace",
                    AttrValue::Str(label.into()),
                );
            }
            let result =
                |content: String, is_error: bool| result(content + &files, is_error || files_lost);

            Ok(match &stop {
                Stop::Completed if final_text.trim().is_empty() => {
                    result("(the subagent finished and gave no answer)".into(), true)
                }
                Stop::Completed => result(final_text, false),
                stop => {
                    let why = match stop.detail() {
                        Some(detail) => format!("{} ({detail})", stop.label()),
                        None => stop.label().to_string(),
                    };
                    let mut content = format!("The subagent stopped before it finished: {why}.");
                    if !final_text.trim().is_empty() {
                        content.push_str("\nWhat it last said:\n");
                        content.push_str(&final_text);
                    }
                    result(content, true)
                }
            })
        })
    }

    /// The messages for the next request, shrunk when they would take more
    /// of the context window than the limits allow. The inner `Err` ends
    /// the session.
    async fn fit(
        &self,
        tools: &[ToolDef],
        step_span: SpanId,
        metrics: &mut SessionMetrics,
    ) -> Result<std::result::Result<Vec<Message>, Stop>> {
        let agent = &self.ctx.agent;
        let Some(limits) = self.context_limits else {
            let all = TokenBudget {
                max_input_tokens: u64::MAX,
            };
            return Ok(Ok(self.context.build(agent, all).await?));
        };
        // The system prompt and the tool definitions take their share of
        // the window first.
        let overhead = compaction::rough_overhead(self.system.as_deref(), tools);
        let allowed = limits.window_tokens / 100 * u64::from(limits.compact_at_percent);
        let budget = TokenBudget {
            max_input_tokens: self.tokens.to_rough(allowed).saturating_sub(overhead),
        };
        let mut messages = self.context.build(agent, budget).await?;
        let estimate = |messages: &[Message]| self.tokens.scale(rough_count(messages) + overhead);
        let report = |compaction: Compaction| {
            self.observer.compacted(&compaction);
            let attribute = |name, value| self.telemetry.set_attribute(step_span, name, value);
            attribute(
                "milyan.context.compaction",
                AttrValue::Str(compaction.strategy.label().into()),
            );
            attribute(
                "milyan.context.tokens_before",
                count(compaction.tokens_before),
            );
            attribute(
                "milyan.context.tokens_after",
                count(compaction.tokens_after),
            );
        };

        if let Some((cleared, changed)) = compaction::clear_old_results(&messages, budget) {
            report(Compaction {
                strategy: Strategy::DropOldToolResults,
                changed,
                tokens_before: estimate(&messages),
                tokens_after: estimate(&cleared),
            });
            self.context.replace(agent, cleared.clone()).await?;
            messages = cleared;
        }
        if !limits.summarise || rough_count(&messages) <= budget.max_input_tokens {
            return Ok(Ok(messages));
        }
        let Some(cut) = compaction::summary_cut(&messages, budget) else {
            return Ok(Ok(messages));
        };

        // The transcript must fit the window of the model that reads it.
        let room = self.tokens.to_rough(allowed).saturating_mul(4);
        let mut request = ModelRequest {
            model: self.model.clone(),
            system: Some(compaction::SUMMARY_SYSTEM.to_string()),
            messages: vec![Message::text(
                Role::User,
                compaction::transcript(
                    &messages[..cut],
                    usize::try_from(room).unwrap_or(usize::MAX),
                ),
            )],
            tools: Vec::new(),
            max_output_tokens: Some(SUMMARY_OUTPUT_TOKENS),
        };
        self.fit_budget(&mut request);
        if let Some(stop) = self.refused(&GuardEvent::ModelCall(&request)).await {
            return Ok(Err(stop));
        }
        let summary = self
            .call_model(request, step_span, metrics, Text::Internal)
            .await?
            .text;
        if summary.trim().is_empty() {
            // Nothing to put in the place of the old messages. Go on with
            // what there is; the endpoint decides whether it fits.
            return Ok(Ok(messages));
        }
        let summarised =
            compaction::with_summary(&compaction::task_of(&messages), &summary, &messages[cut..]);
        report(Compaction {
            strategy: Strategy::Summarise,
            changed: cut,
            tokens_before: estimate(&messages),
            tokens_after: estimate(&summarised),
        });
        self.context.replace(agent, summarised.clone()).await?;
        Ok(Ok(summarised))
    }

    /// Sends one request, which the checks have allowed, and collects the
    /// streamed reply.
    async fn call_model(
        &self,
        request: ModelRequest,
        step_span: SpanId,
        metrics: &mut SessionMetrics,
        how: Text,
    ) -> Result<Reply> {
        let own_reply = how != Text::Internal;
        let mut booked = Booked {
            session: self,
            estimate: request.estimate(),
            settled: false,
        };
        let span = self.telemetry.start_span(
            SpanKind::ModelCall,
            &format!("chat {}", self.model),
            Some(step_span),
        );
        let text = |value: &str| AttrValue::Str(value.to_string());
        self.telemetry
            .set_attribute(span, "gen_ai.operation.name", text("chat"));
        self.telemetry
            .set_attribute(span, "gen_ai.request.model", text(&self.model));
        self.telemetry
            .set_attribute(span, "milyan.endpoint", text(self.provider.name()));
        // Held until the reply is complete, so the limiter counts this
        // call as in flight for its whole length.
        let Estimate {
            input_tokens: estimated_input,
            output_tokens: allowed_output,
        } = booked.estimate;
        // An agent's reply is rarely near its limit. Booking the limit would
        // hold back other calls for tokens that nobody uses.
        let permit = self
            .limiter
            .acquire(estimated_input + if own_reply { 0 } else { allowed_output })
            .await;
        metrics.rate_limit_wait += permit.waited();
        self.telemetry.set_attribute(
            span,
            "milyan.rate_limit.wait_ms",
            count(u64::try_from(permit.waited().as_millis()).unwrap_or(u64::MAX)),
        );
        let started = Instant::now();
        let reply = async {
            let mut stream = self.provider.stream(request).await?;
            let mut text = String::new();
            let mut calls = Vec::new();
            let mut content = Vec::new();
            while let Some(event) = stream.next().await {
                match event? {
                    ModelEvent::TextDelta(delta) => {
                        if how == Text::Live {
                            self.observer.text(&delta);
                        }
                        text.push_str(&delta);
                        // Pieces of one text block arrive in a row.
                        if let Some(ContentBlock::Text(last)) = content.last_mut() {
                            last.push_str(&delta);
                        } else if !delta.is_empty() {
                            content.push(ContentBlock::Text(delta));
                        }
                    }
                    ModelEvent::ToolCall(call) => {
                        content.push(ContentBlock::ToolCall(call.clone()));
                        calls.push(call);
                    }
                    ModelEvent::Opaque(block) => content.push(ContentBlock::Opaque(block)),
                    ModelEvent::Done { stop_reason, usage } => {
                        return Ok((
                            Reply {
                                text,
                                calls,
                                content,
                                stop_reason,
                            },
                            usage,
                        ));
                    }
                }
            }
            Err(Error::Model(
                "the reply stream ended without a result".into(),
            ))
        }
        .await;
        let took = started.elapsed();
        let usage = reply.as_ref().ok().map(|(_, usage)| *usage);
        booked.settle(usage);
        match &reply {
            Ok((reply, usage)) => {
                // A summary's request is one block of text, unlike the
                // requests the count is for.
                if own_reply {
                    self.tokens.calibrate(
                        estimated_input,
                        usage.input_tokens
                            + usage.cached_input_tokens
                            + usage.cache_write_input_tokens,
                    );
                }
                // The estimate gives way to what the endpoint counted.
                permit.settle(
                    usage.input_tokens
                        + usage.cached_input_tokens
                        + usage.cache_write_input_tokens
                        + usage.output_tokens,
                );
                let cost = self.prices.cost_micro_usd(&self.model, *usage);
                metrics.record_model_call(*usage, cost, took);
                self.telemetry.set_attribute(
                    span,
                    "gen_ai.usage.input_tokens",
                    count(usage.input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.usage.cached_input_tokens",
                    count(usage.cached_input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.usage.cache_write_input_tokens",
                    count(usage.cache_write_input_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "gen_ai.usage.output_tokens",
                    count(usage.output_tokens),
                );
                self.telemetry.set_attribute(
                    span,
                    "milyan.tool_calls_requested",
                    count(reply.calls.len() as u64),
                );
                if let Some(cost) = cost {
                    self.telemetry
                        .set_attribute(span, "milyan.cost_micro_usd", count(cost));
                }
            }
            Err(_) => {
                self.telemetry
                    .set_attribute(span, ERROR_ATTRIBUTE, text("model_call_failed"))
            }
        }
        self.telemetry.end_span(span);
        reply.map(|(reply, _)| reply)
    }

    /// Checks one tool call, then runs it. The inner `Err` ends the session.
    /// A call the checks refuse still yields a result, marked as failed, so
    /// the model learns why and can do something else.
    async fn run_tool(
        &self,
        call: &ToolCall,
        step_span: SpanId,
        metrics: &mut SessionMetrics,
        apart: bool,
    ) -> Result<std::result::Result<ToolResult, Stop>> {
        let judged = match self.judge(call).await? {
            Judged::Run(judged) => judged,
            Judged::Refused(result) => return Ok(Ok(result)),
            Judged::End(stop) => return Ok(Err(stop)),
        };
        let span = self.tool_span(call, &judged, step_span);
        self.observer.tool_started(call);
        // A tool that runs a script makes calls of its own. Each comes back
        // here to be checked.
        let nested = Nested {
            session: self,
            span,
            tally: Mutex::default(),
        };
        let started = Instant::now();
        let result = match &self.subagents {
            // The subagent's time is counted as its own model and tool
            // time, so the call itself took none.
            Some(subagents) if judged.name == SUBAGENT_TOOL => {
                let result = self
                    .run_subagent(&judged, subagents, span, metrics, apart)
                    .await;
                if let Ok(result) = &result {
                    metrics.record_tool_call(result.is_error, Duration::ZERO);
                }
                let (result, stop) = self.screened(&judged, result).await;
                let result = self.tool_ended(call, &judged, span, result);
                if let Some(stop) = stop {
                    return Ok(Err(stop));
                }
                return Ok(Ok(result?));
            }
            _ => self.tools.call_with(call, &self.ctx, &nested).await,
        };
        let tally = nested
            .tally
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (is_error, took) in &tally.calls {
            metrics.record_tool_call(*is_error, *took);
        }
        // The time of the calls inside is counted with those calls.
        let inside: Duration = tally.calls.iter().map(|(_, took)| *took).sum();
        if let Ok(result) = &result {
            metrics.record_tool_call(result.is_error, started.elapsed().saturating_sub(inside));
        }
        let (result, stop) = self.screened(&judged, result).await;
        let result = self.tool_ended(call, &judged, span, result);
        if let Some(stop) = tally.stop.or(stop) {
            return Ok(Err(stop));
        }
        Ok(Ok(result?))
    }

    /// Runs the checks on what a tool returned, before anything else sees
    /// it. Text a check refuses is replaced by a note that says so; the
    /// model gets the note, never the text. `Some(stop)` ends the session.
    async fn screened(
        &self,
        call: &ToolCall,
        result: Result<ToolResult>,
    ) -> (Result<ToolResult>, Option<Stop>) {
        let Ok(result) = result else {
            return (result, None);
        };
        let judged = self
            .guard(&GuardEvent::ToolResult {
                call,
                result: &result,
            })
            .await;
        let check = judged.decided_by.unwrap_or_default();
        let (why, stop) = match judged.verdict {
            Verdict::Allow => return (Ok(result), None),
            // The check's own version of the text: what it left, and its
            // note on what it took out.
            Verdict::Rewrite { text, .. } => {
                let rewritten = ToolResult {
                    content: text,
                    ..result
                };
                return (Ok(rewritten), None);
            }
            Verdict::Block { reason } => (reason, None),
            Verdict::RequireApproval { prompt } => (no_approval(&prompt), None),
            Verdict::Terminate { reason } => {
                let stop = Stop::Guardrail {
                    check: check.clone(),
                    reason: reason.clone(),
                };
                (reason, Some(stop))
            }
        };
        let withheld = ToolResult {
            call_id: result.call_id,
            content: format!(
                "[The harness withheld what this tool returned. Check {check}: {why} The call \
                 itself ran. Do not repeat it to get the text. Go on with the task without it, \
                 and say in your answer that it was withheld.]"
            ),
            is_error: true,
        };
        (Ok(withheld), stop)
    }

    /// Runs the checks for one tool call and asks for approval when they
    /// want it.
    async fn judge(&self, call: &ToolCall) -> Result<Judged> {
        let refuse = |content: String| {
            Judged::Refused(ToolResult {
                call_id: call.id.clone(),
                content,
                is_error: true,
            })
        };
        // A tool that runs another tool by name is judged as that tool.
        let effective = self.tools.effective(call, &self.ctx).await?;
        let judged_call = effective.unwrap_or_else(|| call.clone());
        let judged = self.guard(&GuardEvent::ToolCall(&judged_call)).await;
        let check = judged.decided_by.unwrap_or_default();
        Ok(match judged.verdict {
            Verdict::Allow => Judged::Run(judged_call),
            Verdict::Block { reason } | Verdict::Rewrite { reason, .. } => {
                refuse(format!("Blocked by check {check}: {reason}"))
            }
            Verdict::RequireApproval { prompt } => {
                if self.approver.approve(&check, &prompt).await {
                    Judged::Run(judged_call)
                } else {
                    refuse(format!(
                        "Refused by check {check}: a person's approval is needed to {prompt}, \
                         and it was not given. Do not try this call again."
                    ))
                }
            }
            Verdict::Terminate { reason } => Judged::End(Stop::Guardrail { check, reason }),
        })
    }

    /// Starts the span of a tool call that passed its checks. `judged` is
    /// the call the checks saw: `call` itself, or the call it forwards.
    fn tool_span(&self, call: &ToolCall, judged: &ToolCall, parent: SpanId) -> SpanId {
        let span = self.telemetry.start_span(
            SpanKind::ToolCall,
            &format!("execute_tool {}", judged.name),
            Some(parent),
        );
        let text = |value: &str| AttrValue::Str(value.to_string());
        self.telemetry
            .set_attribute(span, "gen_ai.operation.name", text("execute_tool"));
        self.telemetry
            .set_attribute(span, "gen_ai.tool.name", text(&judged.name));
        self.telemetry
            .set_attribute(span, "gen_ai.tool.call.id", text(&call.id));
        span
    }

    /// Tells the checks, the trace and the observer how a tool call ended.
    fn tool_ended(
        &self,
        call: &ToolCall,
        judged: &ToolCall,
        span: SpanId,
        result: Result<ToolResult>,
    ) -> Result<ToolResult> {
        let text = |value: &str| AttrValue::Str(value.to_string());
        match &result {
            Ok(result) => {
                self.guardrails.record(&Record::ToolResult {
                    call: judged,
                    result,
                });
                if result.is_error {
                    self.telemetry
                        .set_attribute(span, ERROR_ATTRIBUTE, text("tool_error"));
                }
                self.observer.tool_finished(call, result);
            }
            Err(_) => {
                self.telemetry
                    .set_attribute(span, ERROR_ATTRIBUTE, text("tool_source_failed"))
            }
        }
        self.telemetry.end_span(span);
        result
    }

    /// Runs the checks for one event and tells the observer about any
    /// verdict other than allow.
    async fn guard(&self, event: &GuardEvent<'_>) -> Outcome {
        let judged = self.guardrails.run(event, &self.ctx).await;
        if let Some(check) = &judged.decided_by {
            self.observer.guardrail(check, &judged.verdict);
        }
        judged
    }

    /// Adds what the judge did to the totals of the session. The judge is
    /// one for all agents of the session, so only the main agent counts it.
    fn count_judge(&self, metrics: &mut SessionMetrics) {
        if self.ctx.depth != 0 {
            return;
        }
        if let Some(judge) = self.guardrails.judge() {
            let totals = judge.totals();
            let cost = self.prices.cost_micro_usd(judge.model(), totals.usage);
            metrics.record_judge(totals, cost);
        }
    }

    /// For the two hook points where any verdict other than allow ends the
    /// session: the task itself and a model call.
    async fn refused(&self, event: &GuardEvent<'_>) -> Option<Stop> {
        let judged = self.guard(event).await;
        let check = judged.decided_by.unwrap_or_default();
        let reason = match judged.verdict {
            Verdict::Allow => return None,
            Verdict::Block { reason }
            | Verdict::Rewrite { reason, .. }
            | Verdict::Terminate { reason } => reason,
            Verdict::RequireApproval { prompt } => no_approval(&prompt),
        };
        Some(Stop::Guardrail { check, reason })
    }
}

/// Only a tool call can wait for a person. Anywhere else a request for
/// approval is a refusal that says so.
fn no_approval(prompt: &str) -> String {
    format!("approval is needed ({prompt}) and cannot be asked for at this point")
}

/// What the checks decided about the agent's answer.
enum Answer {
    Accepted,
    /// The answer is refused, not the session: the model is told why and
    /// tries again.
    Again(String),
    End(Stop),
}

/// What an agent that calls an end tool says: its text, and the input of
/// the call, which often holds the answer itself.
fn end_answer(text: &str, ended: &Ended) -> String {
    format!("{text}\n\n{}: {}", ended.tool, ended.input)
        .trim()
        .to_string()
}

/// What the checks decided about one tool call.
enum Judged {
    /// Run it. Holds the call the checks saw.
    Run(ToolCall),
    /// Do not run it; the model gets this result.
    Refused(ToolResult),
    /// End the session.
    End(Stop),
}

/// What the calls inside one tool call came to.
#[derive(Default)]
struct Tally {
    /// Each call that ran: whether it failed, and how long it took.
    calls: Vec<(bool, Duration)>,
    /// Set when a check ended the session during a call inside.
    stop: Option<Stop>,
}

/// Runs the calls a tool makes for the model, each under the checks of the
/// session, as children of that tool's span.
struct Nested<'a> {
    session: &'a Session,
    span: SpanId,
    tally: Mutex<Tally>,
}

impl Nested<'_> {
    fn tally(&self) -> std::sync::MutexGuard<'_, Tally> {
        self.tally.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl NestedCalls for Nested<'_> {
    async fn run(&self, call: ToolCall) -> Option<ToolResult> {
        if self.tally().stop.is_some() || self.session.ended().is_some() {
            return None;
        }
        let failed = |content: String| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error: true,
        };
        let judged = match self.session.judge(&call).await {
            Ok(Judged::Run(judged)) => judged,
            Ok(Judged::Refused(result)) => return Some(result),
            Ok(Judged::End(stop)) => {
                self.tally().stop = Some(stop);
                return None;
            }
            Err(error) => return Some(failed(error.to_string())),
        };
        let span = self.session.tool_span(&call, &judged, self.span);
        self.session.observer.tool_started(&call);
        let started = Instant::now();
        let result = self.session.tools.call(&call, &self.session.ctx).await;
        let result = self.session.tool_ended(&call, &judged, span, result);
        let result = result.unwrap_or_else(|error| failed(error.to_string()));
        self.tally()
            .calls
            .push((result.is_error, started.elapsed()));
        Some(result)
    }
}
