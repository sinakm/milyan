//! The session: one task, one agent, one loop.
//!
//! Each pass of the loop is a step: send the history to the model, run the
//! tools it asks for, add the results to the history. The loop ends when the
//! model answers without asking for a tool, a guardrail ends the session, or
//! the step limit or the time limit is reached.
//!
//! This module decides what comes next. The work is done by the parts beside
//! it: `context_manager` picks the messages, `model_executor` calls the
//! model, `tool_executor` runs the tools, `subagent_manager` starts
//! subagents, and `checks` asks the guardrails. Each borrows from the session
//! only what it needs.

use std::sync::Arc;
use std::time::Duration;

use crate::Result;
use crate::context::budget::TokenCounter;
use crate::context::{ContextLimits, ContextStore};
use crate::engine::checks::{Answer, Checks};
use crate::engine::context_manager::ContextManager;
use crate::engine::model_executor::{ModelExecutor, Text};
use crate::engine::subagent_manager::SubagentManager;
use crate::engine::tool_executor::{Ran, ToolExecutor};
use crate::engine::workspace::Workspaces;
use crate::engine::{CallContext, ContentBlock, Message, Role, StopReason, ToolResult, count};
use crate::guardrails::execution::budget_manager;
use crate::guardrails::pipeline::Pipeline;
use crate::guardrails::{GuardEvent, Record};
use crate::providers::limiter::RateLimiter;
use crate::providers::pricing::PriceTable;
use crate::providers::{ModelProvider, ModelRequest};
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::otlp::ERROR_ATTRIBUTE;
use crate::telemetry::{AttrValue, SpanId, SpanKind, Telemetry};
use crate::tools::end::{EndTools, Ended, Means};
use crate::tools::router::ToolRouter;

pub use crate::engine::observer::{Approver, NoApprover, Observer, Silent};
pub use crate::engine::subagent_manager::{SUBAGENT_TOOL, Subagents};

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
pub(super) struct Progress {
    pub final_text: String,
    pub steps: u32,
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
    pub(super) async fn run_under(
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
        if let Some(stop) = self.checks().refused(&GuardEvent::Input(task)).await {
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
        let checks = self.checks();
        let executor = self.model_executor();
        let mut tools = self.tools.visible_tools(&self.ctx).await?;
        tools.extend(
            self.subagent_manager()
                .and_then(|subagents| subagents.tool()),
        );
        let messages = match self.context_manager().fit(&tools, span, metrics).await? {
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
        let cut_to = executor.fit_budget(&mut request);
        if let Some(stop) = checks.refused(&GuardEvent::ModelCall(&request)).await {
            return Ok(Some(stop));
        }

        let held = self.guardrails.can_refuse_output();
        let how = if held { Text::Held } else { Text::Live };
        let reply = executor.call(request, span, metrics, how).await?;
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
            let runner = self.tool_executor();
            let ran = runner.run_calls(&reply.calls, span, metrics).await?;
            let Ran {
                mut results,
                not_run,
            } = match ran {
                Ok(ran) => ran,
                Err(stop) => return Ok(Some(stop)),
            };
            let mut stop = None;
            if let Some(ended) = runner.ended() {
                stop = Some(Stop::Completed);
                // Giving up is not an answer to check.
                if ended.means == Means::Completed {
                    match checks.answer(&end_answer(&reply.text, &ended)).await {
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
                results.extend(not_run.iter().map(|call| {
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
                && matches!(checks.answer(&reply.text).await, Answer::Accepted)
            {
                accept();
            }
            return Ok(Some(stop));
        }

        match checks.answer(&reply.text).await {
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

    fn reopen(&self) {
        if let Some(tools) = &self.end_tools {
            tools.reopen();
        }
    }

    fn checks(&self) -> Checks<'_> {
        Checks {
            ctx: &self.ctx,
            guardrails: &self.guardrails,
            observer: &*self.observer,
        }
    }

    fn model_executor(&self) -> ModelExecutor<'_> {
        ModelExecutor {
            model: &self.model,
            provider: &*self.provider,
            limiter: &self.limiter,
            tokens: &self.tokens,
            guardrails: &self.guardrails,
            prices: &self.prices,
            telemetry: &*self.telemetry,
            observer: &*self.observer,
        }
    }

    fn context_manager(&self) -> ContextManager<'_> {
        ContextManager {
            agent: &self.ctx.agent,
            system: self.system.as_deref(),
            store: &*self.context,
            limits: self.context_limits,
            executor: self.model_executor(),
            checks: self.checks(),
            telemetry: &*self.telemetry,
            observer: &*self.observer,
        }
    }

    fn subagent_manager(&self) -> Option<SubagentManager<'_>> {
        self.subagents.as_ref().map(|limits| SubagentManager {
            session: self,
            limits,
        })
    }

    fn tool_executor(&self) -> ToolExecutor<'_> {
        ToolExecutor {
            ctx: &self.ctx,
            router: &self.tools,
            checks: self.checks(),
            approver: &*self.approver,
            end_tools: self.end_tools.as_deref(),
            subagents: self.subagent_manager(),
            telemetry: &*self.telemetry,
            observer: &*self.observer,
        }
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
}

/// What an agent that calls an end tool says: its text, and the input of
/// the call, which often holds the answer itself.
fn end_answer(text: &str, ended: &Ended) -> String {
    format!("{text}\n\n{}: {}", ended.tool, ended.input)
        .trim()
        .to_string()
}
