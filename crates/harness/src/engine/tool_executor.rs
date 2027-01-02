//! Runs the tool calls of a reply: checks each one, asks for approval where a
//! check wants it, runs it, and checks what came back.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::future::join_all;

use crate::Result;
use crate::engine::checks::{Checks, no_approval};
use crate::engine::observer::{Approver, Observer};
use crate::engine::session::Stop;
use crate::engine::subagent_manager::{SUBAGENT_TOOL, SubagentManager};
use crate::engine::{CallContext, ContentBlock, ToolCall, ToolResult};
use crate::guardrails::{GuardEvent, Record, Verdict};
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::otlp::ERROR_ATTRIBUTE;
use crate::telemetry::{AttrValue, SpanId, SpanKind, Telemetry};
use crate::tools::NestedCalls;
use crate::tools::end::{EndTools, Ended};
use crate::tools::router::ToolRouter;

/// Counts for a piece of work, added to a larger count when this is dropped.
/// So they are not lost when the work fails, or is itself dropped at the time
/// limit.
pub(super) struct Counted<'a, 'm> {
    pub metrics: SessionMetrics,
    into: &'a Mutex<&'m mut SessionMetrics>,
}

impl<'a, 'm> Counted<'a, 'm> {
    pub fn new(into: &'a Mutex<&'m mut SessionMetrics>) -> Self {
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

/// Runs the tool calls of one agent.
#[derive(Clone, Copy)]
pub(super) struct ToolExecutor<'a> {
    pub ctx: &'a CallContext,
    pub router: &'a ToolRouter,
    pub checks: Checks<'a>,
    pub approver: &'a dyn Approver,
    pub end_tools: Option<&'a EndTools>,
    /// `None`: the agent has no subagents.
    pub subagents: Option<SubagentManager<'a>>,
    pub telemetry: &'a dyn Telemetry,
    pub observer: &'a dyn Observer,
}

/// What came of the tool calls of one reply.
pub(super) struct Ran<'c> {
    /// One result for each call that was dealt with, in order.
    pub results: Vec<ContentBlock>,
    /// The calls after one that ends the session. They did not run.
    pub not_run: &'c [ToolCall],
}

impl ToolExecutor<'_> {
    /// Runs the calls of one reply, up to the first that ends the session.
    /// The inner `Err`: a check ended the session.
    pub async fn run_calls<'c>(
        &self,
        calls: &'c [ToolCall],
        span: SpanId,
        metrics: &mut SessionMetrics,
    ) -> Result<std::result::Result<Ran<'c>, Stop>> {
        let mut results = Vec::new();
        let mut rest = calls;
        while !rest.is_empty() {
            // Tasks for subagents that come one after the other in a reply
            // run at the same time. Everything else runs in turn.
            let together = self
                .subagents
                .map_or(1, |subagents| subagents.runs_together(rest));
            let (now, later) = rest.split_at(together.max(1));
            rest = later;
            // Subagents that run beside others each work in a workspace of
            // their own.
            let apart = now.len() > 1;
            // Each counts for itself, and its work is counted here however
            // it ends.
            let shared = Mutex::new(&mut *metrics);
            let ran = join_all(now.iter().map(|call| {
                let shared = &shared;
                async move {
                    let mut counted = Counted::new(shared);
                    self.run(call, span, &mut counted.metrics, apart).await
                }
            }))
            .await;
            for ran in ran {
                match ran? {
                    Ok(result) => results.push(ContentBlock::ToolResult(result)),
                    Err(stop) => return Ok(Err(stop)),
                }
            }
            if self.ended().is_some() {
                break;
            }
        }
        Ok(Ok(Ran {
            results,
            not_run: rest,
        }))
    }

    /// The call to an end tool, once there is one.
    pub fn ended(&self) -> Option<Ended> {
        self.end_tools?.ended()
    }

    /// Checks one tool call, then runs it. The inner `Err` ends the session.
    /// A call the checks refuse still yields a result, marked as failed, so
    /// the model learns why and can do something else.
    async fn run(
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
            executor: self,
            span,
            tally: Mutex::default(),
        };
        let started = Instant::now();
        let result = match self.subagents {
            // The subagent's time is counted as its own model and tool
            // time, so the call itself took none.
            Some(subagents) if judged.name == SUBAGENT_TOOL => {
                let result = subagents.run(&judged, span, metrics, apart).await;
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
            _ => self.router.call_with(call, self.ctx, &nested).await,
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
            .checks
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
        let effective = self.router.effective(call, self.ctx).await?;
        let judged_call = effective.unwrap_or_else(|| call.clone());
        let judged = self.checks.guard(&GuardEvent::ToolCall(&judged_call)).await;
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
                self.checks.guardrails.record(&Record::ToolResult {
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
    executor: &'a ToolExecutor<'a>,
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
        if self.tally().stop.is_some() || self.executor.ended().is_some() {
            return None;
        }
        let failed = |content: String| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error: true,
        };
        let judged = match self.executor.judge(&call).await {
            Ok(Judged::Run(judged)) => judged,
            Ok(Judged::Refused(result)) => return Some(result),
            Ok(Judged::End(stop)) => {
                self.tally().stop = Some(stop);
                return None;
            }
            Err(error) => return Some(failed(error.to_string())),
        };
        let span = self.executor.tool_span(&call, &judged, self.span);
        self.executor.observer.tool_started(&call);
        let started = Instant::now();
        let result = self.executor.router.call(&call, self.executor.ctx).await;
        let result = self.executor.tool_ended(&call, &judged, span, result);
        let result = result.unwrap_or_else(|error| failed(error.to_string()));
        self.tally()
            .calls
            .push((result.is_error, started.elapsed()));
        Some(result)
    }
}
