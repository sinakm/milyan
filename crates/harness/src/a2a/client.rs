//! Client side of the A2A protocol: find the agent's interface, send a
//! message, follow the task it starts, and collect the result.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::A2aAgent;
use super::wire::{
    Endpoint, Outgoing, Protocol, Reply, Task, card_url, endpoint_of, read_reply, read_task,
    send_params, task_params,
};
use crate::engine::TenantId;
use crate::secrets::{OutboundRequest, SecretBroker};
use crate::{Error, Result};

/// The largest answer read from an agent.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// How long the agent has to say where its interface is.
const CARD_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the agent has to confirm that it canceled a task.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest wait between two looks at a task that still runs.
const SLOWEST_POLL: Duration = Duration::from_secs(5);

/// Why a request to an agent gave no result.
#[derive(Debug)]
pub enum Failure {
    /// The agent, or the way to it, failed. The model is told; the session
    /// goes on.
    Agent(String),
    /// The harness itself cannot do this, for example the secret is not
    /// there. The session ends.
    Harness(Error),
}

fn agent(what: impl Into<String>) -> Failure {
    Failure::Agent(what.into())
}

/// How a task stood when the harness stopped following it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Reply(Reply),
    /// It still ran at the time limit. The harness asked the agent to
    /// cancel it.
    TimedOut(Task),
}

/// Sends tasks to outside agents.
pub struct A2aClient {
    http: reqwest::Client,
    broker: Arc<dyn SecretBroker>,
    next_id: AtomicU64,
    /// The wait before the first look at a task that still runs. Later
    /// waits grow.
    first_poll: Duration,
}

impl A2aClient {
    pub fn new(broker: Arc<dyn SecretBroker>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                // A redirect could carry the credential to another host.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            broker,
            next_id: AtomicU64::new(1),
            first_poll: Duration::from_millis(100),
        }
    }

    pub fn with_first_poll(mut self, first_poll: Duration) -> Self {
        self.first_poll = first_poll;
        self
    }

    /// Checks that every credential of the agent can be applied, without
    /// sending anything.
    pub async fn check(&self, agent: &A2aAgent, tenant: &TenantId) -> Result<()> {
        self.headers(agent, tenant).await.map(|_| ())
    }

    /// The agent's headers with the credentials in them.
    async fn headers(&self, agent: &A2aAgent, tenant: &TenantId) -> Result<Vec<(String, String)>> {
        let mut headers = Vec::new();
        for header in &agent.headers {
            let mut outbound = OutboundRequest {
                url: agent.url.clone(),
                headers: vec![(header.name.clone(), header.template.clone())],
            };
            self.broker
                .apply(tenant, &header.secret, &mut outbound)
                .await?;
            headers.extend(outbound.headers);
        }
        Ok(headers)
    }

    async fn read(
        &self,
        request: reqwest::RequestBuilder,
        agent_headers: Vec<(String, String)>,
        limit: Duration,
    ) -> std::result::Result<Value, Failure> {
        let mut request = request.timeout(limit);
        for (name, value) in agent_headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| {
            agent(if error.is_timeout() {
                format!("it did not answer within {} s", limit.as_secs().max(1))
            } else {
                format!("it cannot be reached: {}", error.without_url())
            })
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(agent(format!("it answered HTTP {}", status.as_u16())));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| agent(format!("its answer broke off: {}", error.without_url())))?;
        if body.len() > MAX_ANSWER_BYTES {
            return Err(agent(format!(
                "its answer is over {MAX_ANSWER_BYTES} bytes"
            )));
        }
        serde_json::from_slice(&body).map_err(|_| agent("its answer is not JSON"))
    }

    /// Where the agent's interface is: from the config when that names the
    /// protocol version, else from the agent's card.
    pub async fn find(
        &self,
        agent_config: &A2aAgent,
        tenant: &TenantId,
    ) -> std::result::Result<Endpoint, Failure> {
        if let Some(protocol) = agent_config.protocol {
            return Ok(Endpoint {
                url: agent_config.url.clone(),
                protocol,
                tenant: None,
            });
        }
        let headers = self
            .headers(agent_config, tenant)
            .await
            .map_err(Failure::Harness)?;
        let request = self
            .http
            .get(card_url(&agent_config.url))
            .header("accept", "application/json");
        let card =
            self.read(request, headers, CARD_TIMEOUT)
                .await
                .map_err(|failure| match failure {
                    Failure::Agent(what) => agent(format!("its card cannot be read: {what}")),
                    other => other,
                })?;
        endpoint_of(&card, &agent_config.url).map_err(agent)
    }

    /// One JSON-RPC request. Returns its `result`.
    async fn request(
        &self,
        agent_config: &A2aAgent,
        tenant: &TenantId,
        endpoint: &Endpoint,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> std::result::Result<Value, Failure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let headers = self
            .headers(agent_config, tenant)
            .await
            .map_err(Failure::Harness)?;
        let mut request = self
            .http
            .post(&endpoint.url)
            .header("accept", "application/json")
            .json(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        if let Some(version) = endpoint.protocol.header() {
            request = request.header("a2a-version", version);
        }
        let mut answer = self.read(request, headers, limit).await?;
        if let Some(error) = answer.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no reason given");
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            return Err(agent(format!(
                "it refused the request: {message} (code {code})"
            )));
        }
        match answer.get_mut("result").map(Value::take) {
            Some(result) if !result.is_null() => Ok(result),
            _ => Err(agent("its answer has no result")),
        }
    }

    /// Sends one message and follows the task it starts until the task
    /// ends, asks for something, or `limit` passes.
    pub async fn send(
        &self,
        agent_config: &A2aAgent,
        tenant: &TenantId,
        endpoint: &Endpoint,
        outgoing: &Outgoing<'_>,
        limit: Duration,
    ) -> std::result::Result<Ended, Failure> {
        let deadline = Instant::now() + limit;
        let left = || deadline.saturating_duration_since(Instant::now());
        let protocol: Protocol = endpoint.protocol;
        let sent = self
            .request(
                agent_config,
                tenant,
                endpoint,
                protocol.send_method(),
                send_params(endpoint, outgoing),
                limit,
            )
            .await?;
        let mut task = match read_reply(&sent).map_err(agent)? {
            Reply::Task(task) if task.state.is_running() => task,
            ended => return Ok(Ended::Reply(ended)),
        };
        // The agent answered before the task ended. Look again until it
        // has.
        let mut wait = self.first_poll;
        loop {
            if left().is_zero() {
                // Best effort: the agent may not allow it, or not answer.
                let _ = self
                    .request(
                        agent_config,
                        tenant,
                        endpoint,
                        protocol.cancel_method(),
                        task_params(endpoint, &task.id),
                        CANCEL_TIMEOUT,
                    )
                    .await;
                return Ok(Ended::TimedOut(task));
            }
            tokio::time::sleep(wait.min(left())).await;
            wait = (wait * 3 / 2).min(SLOWEST_POLL);
            let now = self
                .request(
                    agent_config,
                    tenant,
                    endpoint,
                    protocol.get_method(),
                    task_params(endpoint, &task.id),
                    left().max(Duration::from_secs(1)),
                )
                .await?;
            task = read_task(&now).map_err(agent)?;
            if !task.state.is_running() {
                return Ok(Ended::Reply(Reply::Task(task)));
            }
        }
    }
}
