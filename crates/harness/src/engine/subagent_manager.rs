//! Starts subagents: a session inside a session, in a workspace of its own
//! when it runs beside others.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::Result;
use crate::context::budget::TokenCounter;
use crate::context::compaction::Compaction;
use crate::engine::observer::Observer;
use crate::engine::session::{Progress, Session, Stop};
use crate::engine::tool_executor::Counted;
use crate::engine::workspace::Joined;
use crate::engine::{AgentId, CallContext, ToolCall, ToolDef, ToolResult};
use crate::guardrails::Verdict;
use crate::telemetry::metrics::SessionMetrics;
use crate::telemetry::{AttrValue, SpanId};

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

/// Runs the subagents of one agent. It holds the whole session, because a
/// subagent is a session made from it.
#[derive(Clone, Copy)]
pub(super) struct SubagentManager<'a> {
    pub session: &'a Session,
    pub limits: &'a Subagents,
}

impl<'a> SubagentManager<'a> {
    /// The tool that starts a subagent, when this agent may have one.
    pub fn tool(&self) -> Option<ToolDef> {
        if self.session.ctx.depth >= self.limits.max_depth {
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
                self.limits.max_parallel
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
    pub fn runs_together(&self, calls: &[ToolCall]) -> usize {
        calls
            .iter()
            .take(self.limits.max_parallel as usize)
            .take_while(|call| call.name == SUBAGENT_TOOL)
            .count()
    }

    /// Runs a subagent on the task in `call` and gives its answer as the
    /// result of the call.
    pub fn run<'b>(
        self,
        call: &'b ToolCall,
        span: SpanId,
        metrics: &'b mut SessionMetrics,
        apart: bool,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult>> + Send + 'b>>
    where
        'a: 'b,
    {
        let Self { session, limits } = self;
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
            if session.ctx.depth >= limits.max_depth {
                return Ok(result(
                    "a subagent at this depth may not start another. Do the work yourself.".into(),
                    true,
                ));
            }
            let number = limits.started.fetch_add(1, Ordering::Relaxed) + 1;
            let agent = AgentId::new(format!("sub-{number}"));
            // Beside other subagents it works in a fork of the workspace,
            // where there is a way to make one.
            let fork = match &session.workspaces {
                Some(workspaces) if apart => workspaces.fork(&agent).await,
                _ => None,
            };
            let mut system = match &session.system {
                Some(system) => format!("{system}\n\n{SUBAGENT_SYSTEM}"),
                None => SUBAGENT_SYSTEM.to_string(),
            };
            if fork.is_some() {
                system.push_str(SUBAGENT_FORK_SYSTEM);
            }
            let child = Session {
                ctx: CallContext {
                    agent: agent.clone(),
                    depth: session.ctx.depth + 1,
                    ..session.ctx.clone()
                },
                model: session.model.clone(),
                system: Some(system),
                provider: session.provider.clone(),
                limiter: session.limiter.clone(),
                tools: match &fork {
                    Some(fork) => fork.tools.clone(),
                    None => session.tools.clone(),
                },
                workspaces: match &fork {
                    Some(fork) => Some(fork.workspaces.clone()),
                    None => session.workspaces.clone(),
                },
                // One store for the session; each agent has its own history
                // in it.
                context: session.context.clone(),
                context_limits: session.context_limits,
                tokens: TokenCounter::new(),
                subagents: session.subagents.clone(),
                // The same checks with the same state: a subagent spends the
                // session's budget and is held to the session's policy.
                guardrails: session.guardrails.clone(),
                telemetry: session.telemetry.clone(),
                prices: session.prices.clone(),
                observer: Arc::new(ForSubagent(session.observer.clone())),
                approver: session.approver.clone(),
                max_steps: session.max_steps,
                max_wall_time: session.max_wall_time,
                labels: Vec::new(),
                // A subagent answers its parent.
                end_tools: None,
                max_output_tokens: session.max_output_tokens,
            };
            session.observer.subagent_started(agent.as_str(), task);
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
            let joined = match (&session.workspaces, fork) {
                (Some(workspaces), Some(fork)) => Some(workspaces.join(fork).await),
                _ => None,
            };
            let stop = ended?;
            let final_text = progress.final_text;
            session.observer.subagent_finished(agent.as_str(), &stop);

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
                session.telemetry.set_attribute(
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
}
