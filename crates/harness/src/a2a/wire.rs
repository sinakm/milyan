//! The A2A messages, as JSON-RPC over HTTP, in the two forms that agents
//! speak today.
//!
//! Version 1.0 of the protocol renamed the methods (`SendMessage` for
//! `message/send`), the roles and the task states, and dropped the `kind`
//! field. Agents of both versions are in use, so requests are written in
//! the agent's version, and answers are read in either form.

use reqwest::Url;
use serde_json::{Value, json};

/// Where an agent publishes its card, under its URL.
pub const CARD_PATH: &str = ".well-known/agent-card.json";

/// The version of the protocol an agent speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// 1.0 and later.
    V1,
    /// 0.2 and 0.3.
    V03,
}

impl Protocol {
    /// From a version as a card or the config gives it: `1.0`, `0.3.0`.
    pub fn from_version(version: &str) -> Option<Self> {
        let version = version.trim();
        if version == "1" || version.starts_with("1.") {
            Some(Self::V1)
        } else if version.starts_with("0.3") || version.starts_with("0.2") {
            Some(Self::V03)
        } else {
            None
        }
    }

    /// The value of the `A2A-Version` header. An agent takes a request
    /// without the header as 0.3.
    pub fn header(self) -> Option<&'static str> {
        match self {
            Self::V1 => Some("1.0"),
            Self::V03 => None,
        }
    }

    pub fn send_method(self) -> &'static str {
        match self {
            Self::V1 => "SendMessage",
            Self::V03 => "message/send",
        }
    }

    pub fn get_method(self) -> &'static str {
        match self {
            Self::V1 => "GetTask",
            Self::V03 => "tasks/get",
        }
    }

    pub fn cancel_method(self) -> &'static str {
        match self {
            Self::V1 => "CancelTask",
            Self::V03 => "tasks/cancel",
        }
    }
}

/// Where and how to send requests to one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub protocol: Protocol,
    /// Goes into every request when the agent's card names one.
    pub tenant: Option<String>,
}

/// The URL of the card of the agent at `base`.
pub fn card_url(base: &str) -> String {
    format!("{}/{CARD_PATH}", base.trim_end_matches('/'))
}

/// Reads from an agent's card where its JSON-RPC interface is.
///
/// The interface must be on the same host and port as `base`, the URL from
/// the config: the credential for the agent goes to that interface, and a
/// card must not be able to send it elsewhere.
pub fn endpoint_of(card: &Value, base: &str) -> Result<Endpoint, String> {
    let text =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let json_rpc =
        |name: Option<String>| name.is_none_or(|name| name.eq_ignore_ascii_case("JSONRPC"));
    let mut found = None;
    let mut others = Vec::new();

    // 1.0: a list of interfaces, the agent's preferred one first.
    for interface in card
        .get("supportedInterfaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let binding = text(interface, "protocolBinding");
        let version = text(interface, "protocolVersion").unwrap_or_else(|| "1.0".into());
        match (text(interface, "url"), Protocol::from_version(&version)) {
            (Some(url), Some(protocol)) if json_rpc(binding.clone()) => {
                found = Some(Endpoint {
                    url,
                    protocol,
                    tenant: text(interface, "tenant").filter(|tenant| !tenant.is_empty()),
                });
                break;
            }
            _ => others.push(format!("{} {version}", binding.unwrap_or_default())),
        }
    }
    // 0.3 and before: one URL at the top, and more in a list.
    if found.is_none()
        && let Some(url) = text(card, "url")
    {
        let version = text(card, "protocolVersion").unwrap_or_else(|| "0.3".into());
        let protocol = Protocol::from_version(&version);
        if json_rpc(text(card, "preferredTransport")) {
            match protocol {
                Some(protocol) => {
                    found = Some(Endpoint {
                        url,
                        protocol,
                        tenant: None,
                    });
                }
                None => others.push(format!("JSONRPC {version}")),
            }
        } else {
            others.extend(text(card, "preferredTransport").map(|name| format!("{name} {version}")));
            let listed = card
                .get("additionalInterfaces")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|interface| json_rpc(Some(text(interface, "transport").unwrap_or_default())))
                .and_then(|interface| text(interface, "url"));
            if let (Some(url), Some(protocol)) = (listed, protocol) {
                found = Some(Endpoint {
                    url,
                    protocol,
                    tenant: None,
                });
            }
        }
    }

    let Some(endpoint) = found else {
        return Err(if others.is_empty() {
            "its card names no interface".to_string()
        } else {
            format!(
                "its card has no JSON-RPC interface of version 0.3 or 1.x (it has: {})",
                others.join(", ")
            )
        });
    };
    let origin = |url: &str| Url::parse(url).ok().map(|url| url.origin());
    match (origin(&endpoint.url), origin(base)) {
        (Some(theirs), Some(ours)) if theirs == ours => Ok(endpoint),
        (None, _) => Err(format!(
            "its card gives a URL that cannot be read: {}",
            endpoint.url
        )),
        _ => Err(format!(
            "its card sends requests to {}, which is not on the host of the configured url. \
             Requests and the credential go to the configured host only. If {} is right, \
             make it the url in the config",
            endpoint.url, endpoint.url
        )),
    }
}

/// What a new message to the agent needs.
pub struct Outgoing<'a> {
    pub message_id: &'a str,
    pub text: &'a str,
    /// The task and its context, when this message answers a question of
    /// that task.
    pub task: Option<(&'a str, Option<&'a str>)>,
}

/// The params of a request that sends a message.
///
/// It asks the agent to answer at once with the task, not to hold the
/// request open until the task ends. A request that stays open for minutes
/// is cut by many proxies, and until the answer comes the task has no id,
/// so it could not be canceled. An agent that holds the request anyway is
/// read the same way.
pub fn send_params(endpoint: &Endpoint, outgoing: &Outgoing<'_>) -> Value {
    let (mut message, configuration) = match endpoint.protocol {
        Protocol::V1 => (
            json!({
                "messageId": outgoing.message_id,
                "role": "ROLE_USER",
                "parts": [{"text": outgoing.text}],
            }),
            json!({"returnImmediately": true}),
        ),
        Protocol::V03 => (
            json!({
                "kind": "message",
                "messageId": outgoing.message_id,
                "role": "user",
                "parts": [{"kind": "text", "text": outgoing.text}],
            }),
            json!({"blocking": false}),
        ),
    };
    if let Some((task, context)) = outgoing.task {
        message["taskId"] = json!(task);
        if let Some(context) = context {
            message["contextId"] = json!(context);
        }
    }
    with_tenant(
        endpoint,
        json!({"message": message, "configuration": configuration}),
    )
}

/// The params of a request about one task: read it, or cancel it.
pub fn task_params(endpoint: &Endpoint, task: &str) -> Value {
    with_tenant(endpoint, json!({"id": task}))
}

fn with_tenant(endpoint: &Endpoint, mut params: Value) -> Value {
    if let Some(tenant) = &endpoint.tenant {
        params["tenant"] = json!(tenant);
    }
    params
}

/// Where a task is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Submitted,
    Working,
    Completed,
    Failed,
    Canceled,
    Rejected,
    /// The agent waits for an answer from us.
    InputRequired,
    /// The agent waits for a sign-in.
    AuthRequired,
    Other(String),
}

impl State {
    /// Reads `TASK_STATE_INPUT_REQUIRED` (1.0) and `input-required` (0.3).
    pub fn read(name: &str) -> Self {
        let plain = name
            .strip_prefix("TASK_STATE_")
            .unwrap_or(name)
            .to_ascii_lowercase()
            .replace('_', "-");
        match plain.as_str() {
            "submitted" => Self::Submitted,
            "working" => Self::Working,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "canceled" | "cancelled" => Self::Canceled,
            "rejected" => Self::Rejected,
            "input-required" => Self::InputRequired,
            "auth-required" => Self::AuthRequired,
            _ => Self::Other(name.to_string()),
        }
    }

    /// The agent still works; ask again later.
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Submitted | Self::Working)
    }
}

/// A task, as much of it as the harness uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub context: Option<String>,
    pub state: State,
    /// What the agent said about the state: a question, a reason.
    pub said: String,
    /// The text of what the task produced.
    pub produced: String,
}

/// The answer to a sent message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The agent started a task. It may have ended already.
    Task(Task),
    /// The agent answered at once, with no task.
    Message(String),
}

/// Reads the result of a request that sent a message.
pub fn read_reply(result: &Value) -> Result<Reply, String> {
    // 1.0 wraps: {"task": {...}} or {"message": {...}}.
    if let Some(task) = result.get("task").filter(|task| task.is_object()) {
        return read_task(task).map(Reply::Task);
    }
    if let Some(message) = result.get("message").filter(|message| message.is_object()) {
        return Ok(Reply::Message(text_of(message)));
    }
    // 0.3 says which it is in `kind`.
    if result.get("status").is_some() {
        return read_task(result).map(Reply::Task);
    }
    if result.get("parts").is_some() {
        return Ok(Reply::Message(text_of(result)));
    }
    Err("its answer is neither a task nor a message".to_string())
}

/// Reads a task, bare or wrapped.
pub fn read_task(value: &Value) -> Result<Task, String> {
    let task = value
        .get("task")
        .filter(|task| task.is_object())
        .unwrap_or(value);
    let text = |key: &str| task.get(key).and_then(Value::as_str).map(str::to_string);
    let Some(id) = text("id") else {
        return Err("its answer is a task with no id".to_string());
    };
    let status = task.get("status").unwrap_or(&Value::Null);
    let Some(state) = status.get("state").and_then(Value::as_str) else {
        return Err("its answer is a task with no state".to_string());
    };
    let produced: Vec<String> = task
        .get("artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(text_of)
        .filter(|text| !text.is_empty())
        .collect();
    Ok(Task {
        id,
        context: text("contextId"),
        state: State::read(state),
        said: status.get("message").map(text_of).unwrap_or_default(),
        produced: produced.join("\n\n"),
    })
}

/// The parts of a message or an artifact, as text. The model reads text
/// only, so a file is named, not shown.
fn text_of(holder: &Value) -> String {
    let mut texts = Vec::new();
    for part in holder
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        if let Some(said) = part.get("text").and_then(Value::as_str) {
            texts.push(said.to_string());
        } else if let Some(data) = part.get("data") {
            texts.push(data.to_string());
        } else {
            // 1.0 has the file's fields in the part; 0.3 in `file`.
            let file = part.get("file").unwrap_or(part);
            let name = [text(file, "filename"), text(file, "name")]
                .into_iter()
                .find(|name| !name.is_empty())
                .unwrap_or_else(|| "unnamed".into());
            let kind = [text(file, "mediaType"), text(file, "mimeType")]
                .into_iter()
                .find(|kind| !kind.is_empty())
                .unwrap_or_else(|| "unknown type".into());
            let place = [text(file, "url"), text(file, "uri")]
                .into_iter()
                .find(|place| !place.is_empty());
            texts.push(match place {
                Some(place) => format!("[file: {name}, {kind}, at {place}]"),
                None => format!("[file: {name}, {kind}, not shown]"),
            });
        }
    }
    texts.join("\n")
}
