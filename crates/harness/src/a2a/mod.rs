//! A2A (Agent2Agent): outside agents the model can hand a task to.
//!
//! Outbound only. Each agent listed in config appears to the model as one
//! tool, `a2a_<name>`; an agent that is not listed cannot be reached. The
//! harness holds the agent's credential and adds it as the request leaves,
//! so the model never sees it.
//!
//! What the outside agent spends is not known here: A2A has no field for
//! cost. The session's budget counts the call, not the agent's tokens.

pub mod client;
pub mod wire;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::OnceCell;

use crate::Result;
use crate::engine::{CallContext, TenantId, ToolCall, ToolDef, ToolResult};
use crate::mcp::client::SecretHeader;
use crate::secrets::SecretBroker;
use crate::tools::ToolSource;
use crate::tools::builtin::cap;

use client::{A2aClient, Ended, Failure};
use wire::{Endpoint, Outgoing, Protocol, Reply, State, Task};

/// How long an agent has for one task when the config sets no limit.
pub const TASK_TIMEOUT: Duration = Duration::from_secs(300);

/// One outside agent from config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aAgent {
    pub name: String,
    /// Where the agent is. Its card is read from under this URL, unless
    /// `protocol` is set: then requests go to this URL as it is.
    pub url: String,
    /// Headers that carry a credential. The secret broker fills them in.
    pub headers: Vec<SecretHeader>,
    /// What the agent is good for; shown to the model.
    pub description: String,
    /// Set: do not read the agent's card, speak this version to `url`.
    pub protocol: Option<Protocol>,
    /// The longest one task may take.
    pub timeout: Duration,
}

/// Prefix of every A2A tool name, so the router can tell them apart.
pub const TOOL_PREFIX: &str = "a2a_";

struct Known {
    agent: A2aAgent,
    /// Found at the first call and kept. A failed search is not kept.
    endpoint: OnceCell<Endpoint>,
}

/// The A2A tool source.
pub struct A2aSource {
    agents: Vec<Known>,
    client: A2aClient,
    /// Tasks that wait for an answer from us, with their context.
    waiting: Mutex<HashMap<String, Option<String>>>,
    messages: AtomicU64,
}

impl A2aSource {
    pub fn new(agents: Vec<A2aAgent>, broker: Arc<dyn SecretBroker>) -> Self {
        Self::with_client(agents, A2aClient::new(broker))
    }

    pub fn with_client(agents: Vec<A2aAgent>, client: A2aClient) -> Self {
        Self {
            agents: agents
                .into_iter()
                .map(|agent| Known {
                    agent,
                    endpoint: OnceCell::new(),
                })
                .collect(),
            client,
            waiting: Mutex::default(),
            messages: AtomicU64::new(1),
        }
    }

    /// The names of the tools, one for each agent.
    pub fn tool_names(&self) -> Vec<String> {
        self.agents
            .iter()
            .map(|known| format!("{TOOL_PREFIX}{}", known.agent.name))
            .collect()
    }

    /// Checks that the credential of every agent is there, without
    /// contacting any agent. A session should not start and then find out.
    pub async fn check(&self, tenant: &TenantId) -> Result<()> {
        for known in &self.agents {
            self.client.check(&known.agent, tenant).await?;
        }
        Ok(())
    }

    fn agent_for(&self, tool_name: &str) -> Option<&Known> {
        let agent_name = tool_name.strip_prefix(TOOL_PREFIX)?;
        self.agents
            .iter()
            .find(|known| known.agent.name == agent_name)
    }

    /// What the model reads about a task that ended, and whether it counts
    /// as a failed call.
    fn told(&self, tool: &str, ended: Ended) -> (String, bool) {
        let both = |task: &Task| match (task.produced.is_empty(), task.said.is_empty()) {
            (false, false) => format!("{}\n\n{}", task.produced, task.said),
            (false, true) => task.produced.clone(),
            (true, _) => task.said.clone(),
        };
        let or_nothing = |text: String, nothing: &str| {
            if text.trim().is_empty() {
                nothing.to_string()
            } else {
                text
            }
        };
        match ended {
            Ended::Reply(Reply::Message(text)) => {
                (or_nothing(text, "(the agent answered with no text)"), false)
            }
            Ended::Reply(Reply::Task(task)) => match &task.state {
                State::Completed => (
                    or_nothing(both(&task), "(the agent finished and gave no text)"),
                    false,
                ),
                State::InputRequired => {
                    self.waiting
                        .lock()
                        .expect("lock")
                        .insert(task.id.clone(), task.context.clone());
                    (
                        format!(
                            "The agent has not finished. It asks:\n{}\n\nTo answer, call {tool} \
                             again with your answer as `task` and with `reply_to` set to \
                             \"{}\".",
                            or_nothing(both(&task), "(it did not say what it needs)"),
                            task.id
                        ),
                        false,
                    )
                }
                State::AuthRequired => (
                    format!(
                        "The agent stopped: it asks for a sign-in that this harness cannot \
                         give. {}",
                        both(&task)
                    )
                    .trim_end()
                    .to_string(),
                    true,
                ),
                state => {
                    let how = match state {
                        State::Failed => "failed".to_string(),
                        State::Canceled => "was canceled".to_string(),
                        State::Rejected => "was refused by the agent".to_string(),
                        State::Other(name) => format!("ended in the state {name}"),
                        _ => "ended".to_string(),
                    };
                    (
                        format!(
                            "The agent's task {how}. {}",
                            or_nothing(both(&task), "It gave no reason.")
                        ),
                        true,
                    )
                }
            },
            Ended::TimedOut(task) => (
                format!(
                    "The agent did not finish in time. The harness asked it to cancel the \
                     task. {}",
                    both(&task)
                )
                .trim_end()
                .to_string(),
                true,
            ),
        }
    }
}

#[async_trait]
impl ToolSource for A2aSource {
    fn name(&self) -> &str {
        "a2a"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(self
            .agents
            .iter()
            .map(|known| ToolDef {
                name: format!("{TOOL_PREFIX}{}", known.agent.name),
                description: format!(
                    "Gives a task to an outside agent and waits for its result. The agent \
                     sees only what you write in `task`: no files, nothing of this \
                     conversation. What the agent is for: {}",
                    known.agent.description
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task": {
                            "type": "string",
                            "description": "What the agent should do, with everything it needs to know.",
                        },
                        "reply_to": {
                            "type": "string",
                            "description": "Only to answer a question of the agent: the id it gave with the question.",
                        },
                    },
                    "required": ["task"],
                }),
            })
            .collect())
    }

    async fn call(&self, call: &ToolCall, ctx: &CallContext) -> Result<ToolResult> {
        let result = |content: String, is_error: bool| ToolResult {
            call_id: call.id.clone(),
            content: cap(content),
            is_error,
        };
        let Some(known) = self.agent_for(&call.name) else {
            return Ok(result(
                format!("no A2A agent is configured for tool {}", call.name),
                true,
            ));
        };
        let Some(text) = call.input.get("task").and_then(|task| task.as_str()) else {
            return Ok(result(
                "input must have a string field named task".into(),
                true,
            ));
        };
        let reply_to = call.input.get("reply_to").and_then(|id| id.as_str());
        let context = match reply_to {
            None => None,
            Some(id) => match self.waiting.lock().expect("lock").get(id) {
                Some(context) => Some(context.clone()),
                None => {
                    return Ok(result(
                        format!(
                            "no task with the id {id} waits for an answer. Leave `reply_to` \
                             out to start a new task."
                        ),
                        true,
                    ));
                }
            },
        };
        let fails = |failure: Failure| match failure {
            Failure::Agent(what) => Ok(result(
                format!("The agent {} gave no result: {what}.", known.agent.name),
                true,
            )),
            Failure::Harness(error) => Err(error),
        };

        let endpoint = match known
            .endpoint
            .get_or_try_init(|| self.client.find(&known.agent, &ctx.tenant))
            .await
        {
            Ok(endpoint) => endpoint,
            Err(failure) => return fails(failure),
        };
        let message_id = format!(
            "milyan-{}-{}",
            ctx.session.as_str(),
            self.messages.fetch_add(1, Ordering::Relaxed)
        );
        let outgoing = Outgoing {
            message_id: &message_id,
            text,
            task: reply_to.map(|id| (id, context.as_ref().and_then(|context| context.as_deref()))),
        };
        let ended = match self
            .client
            .send(
                &known.agent,
                &ctx.tenant,
                endpoint,
                &outgoing,
                known.agent.timeout,
            )
            .await
        {
            Ok(ended) => ended,
            Err(failure) => return fails(failure),
        };
        // The question is answered; the task may ask another.
        if let Some(id) = reply_to {
            self.waiting.lock().expect("lock").remove(id);
        }
        let (content, is_error) = self.told(&call.name, ended);
        Ok(result(content, is_error))
    }
}
