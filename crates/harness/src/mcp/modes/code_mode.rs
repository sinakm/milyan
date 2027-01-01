//! Code mode: one tool that runs a script; tools are a function inside it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

use super::deferred::{Deferred, FIND_TOOLS};
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::mcp::Upstreams;
use crate::mcp::script::{self, ChildScript, Ended, Limits, Step};
use crate::tools::builtin::cap;
use crate::tools::{NestedCalls, ToolSource};
use crate::{Error, Result};

/// The tool that runs a script.
pub const RUN_SCRIPT: &str = "mcp_run_script";

/// Shows the model two tools: one finds upstream tools and returns their
/// definitions, as in deferred mode; one runs a JavaScript script. Inside
/// the script `tool(name, args)` runs any tool of the session. Only what
/// the script prints or returns enters the context, so a script can make
/// many calls in one step and cut a large result down first.
///
/// Every call a script makes is checked like a call the model made itself:
/// allowed tools, approval, loops, budget.
#[derive(Debug, Clone)]
pub struct CodeMode {
    upstreams: Arc<Upstreams>,
    finder: Deferred,
    limits: Limits,
    runner: Runner,
}

/// Where a script runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Runner {
    /// In an interpreter inside this process.
    InProcess,
    /// In a process of its own: this program, started a second time with
    /// an empty environment.
    Process(PathBuf),
}

impl CodeMode {
    pub fn new(upstreams: Arc<Upstreams>) -> Self {
        Self {
            finder: Deferred::new(upstreams.clone()),
            upstreams,
            limits: Limits::default(),
            runner: Runner::InProcess,
        }
    }

    /// The same mode, with each script in a process of its own. `exe` is
    /// the harness's own program, which runs one script when it is started
    /// with [`script::RUNNER_COMMAND`]. The process gets no environment, so
    /// a flaw in the interpreter reaches no credential.
    pub fn in_child_process(mut self, exe: impl Into<PathBuf>) -> Self {
        self.runner = Runner::Process(exe.into());
        self
    }

    /// The same mode with other limits for its scripts.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

#[async_trait]
impl ToolSource for CodeMode {
    fn name(&self) -> &str {
        "mcp-code-mode"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        if self.finder.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![
            self.finder.find_tool(RUN_SCRIPT),
            ToolDef {
                name: RUN_SCRIPT.into(),
                description: format!(
                    "Runs a JavaScript script that calls tools. Only what the script prints \
                     or returns comes back to you. Use it to make several tool calls in one \
                     step, and to take what you need out of a large result before you read \
                     it.\n\
                     In the script:\n\
                     - tool(name, args) runs a tool and returns its result as text. Use \
                     JSON.parse on it when the result is JSON. It throws an Error when the \
                     tool fails. name is a full name from {FIND_TOOLS}, or the name of any \
                     other tool you have.\n\
                     - console.log(...) prints. `return value;` ends the script with a \
                     result.\n\
                     - Plain JavaScript only: no import, no require, no fetch, no files. \
                     tool() answers directly; await is allowed and not needed.\n\
                     Get a tool's definition from {FIND_TOOLS} before you call it. A script \
                     may make {} tool calls and run for {} seconds.",
                    self.limits.tool_calls,
                    self.limits.time.as_secs()
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "script": {
                            "type": "string",
                            "description": "The body of the script."
                        }
                    },
                    "required": ["script"]
                }),
            },
        ])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        if call.name == FIND_TOOLS {
            return Ok(self.finder.run_find(call));
        }
        // A call a script made, already checked by the session.
        if self.upstreams.entry(&call.name).is_some() {
            return Ok(self
                .upstreams
                .call(&call.id, &call.name, call.input.clone())
                .await);
        }
        Err(Error::Tool(format!(
            "{RUN_SCRIPT} needs the session to check the calls of its script"
        )))
    }

    fn runs_hidden(&self, name: &str) -> bool {
        self.upstreams.entry(name).is_some()
    }

    async fn call_with(
        &self,
        call: &ToolCall,
        ctx: &CallContext,
        nested: &dyn NestedCalls,
    ) -> Result<ToolResult> {
        if call.name != RUN_SCRIPT {
            return self.call(call, ctx).await;
        }
        let result = |content: String, is_error: bool| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error,
        };
        let Some(script) = call.input.get("script").and_then(Value::as_str) else {
            return Ok(result("missing string argument: script".into(), true));
        };

        let ended = match &self.runner {
            Runner::InProcess => self.run_inside(script, call, nested).await?,
            Runner::Process(exe) => self.run_in_child(exe, script, call, nested).await,
        };

        Ok(match ended.error {
            None if ended.output.is_empty() => {
                result("(the script printed and returned nothing)".into(), false)
            }
            None => result(cap(ended.output), false),
            Some(error) => {
                let mut content = cap(ended.output);
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&format!("The script failed: {error}"));
                result(content, true)
            }
        })
    }
}

/// What the session said to one call of a script.
enum Said {
    Result(String, bool),
    /// The session is ending.
    Ending,
}

impl CodeMode {
    /// Gives one call of a script to the session. `made` counts them, for
    /// their ids.
    async fn ask(
        &self,
        name: String,
        arguments: Value,
        made: &mut u32,
        outer: &ToolCall,
        nested: &dyn NestedCalls,
    ) -> Said {
        if name == RUN_SCRIPT {
            return Said::Result("a script cannot run another script".into(), true);
        }
        *made += 1;
        let inner = ToolCall {
            id: format!("{}.{made}", outer.id),
            name,
            input: arguments,
        };
        match nested.run(inner).await {
            Some(done) => Said::Result(done.content, done.is_error),
            None => Said::Ending,
        }
    }

    /// Runs the script in an interpreter inside this process.
    async fn run_inside(
        &self,
        script: &str,
        call: &ToolCall,
        nested: &dyn NestedCalls,
    ) -> Result<Ended> {
        // The interpreter blocks its thread while it computes, so it gets a
        // thread of its own. Its tool calls come here one at a time.
        let (requests, mut incoming) = unbounded_channel();
        let script = script.to_string();
        let limits = self.limits;
        let running = tokio::task::spawn_blocking(move || script::run(&script, requests, limits));
        let mut made = 0u32;
        let mut session_ended = false;
        while let Some(request) = incoming.recv().await {
            if session_ended {
                // Sent before the channel was closed. It is not run.
                continue;
            }
            match self
                .ask(request.name, request.arguments, &mut made, call, nested)
                .await
            {
                Said::Result(content, is_error) => {
                    let _ = request.reply.send((content, is_error));
                }
                // The channel is closed first, so that the script can make
                // no other call; then its call fails, and with the channel
                // closed it cannot go on computing either.
                Said::Ending => {
                    session_ended = true;
                    incoming.close();
                    drop(request.reply);
                }
            }
        }
        running
            .await
            .map_err(|error| Error::Tool(format!("the script's thread failed: {error}")))
    }

    /// Runs the script in a process of its own.
    async fn run_in_child(
        &self,
        exe: &Path,
        script: &str,
        call: &ToolCall,
        nested: &dyn NestedCalls,
    ) -> Ended {
        let mut child = match ChildScript::start(exe, script, self.limits).await {
            Ok(child) => child,
            Err(error) => {
                return Ended {
                    output: String::new(),
                    error: Some(error),
                };
            }
        };
        let mut made = 0u32;
        let mut session_ended = false;
        loop {
            match child.next().await {
                Step::Ended(ended) => return ended,
                // Sent after the session ended. It is not run, and gets no
                // answer.
                Step::Call { .. } if session_ended => {}
                Step::Call { name, arguments } => {
                    match self.ask(name, arguments, &mut made, call, nested).await {
                        Said::Result(content, is_error) => child.answer(content, is_error).await,
                        Said::Ending => {
                            session_ended = true;
                            child.end();
                        }
                    }
                }
            }
        }
    }
}
