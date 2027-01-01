//! Connections to upstream MCP servers.
//!
//! A client speaks JSON-RPC to one server, over the stdin and stdout of a
//! child process or over HTTP. It asks for the server's tools once, when it
//! connects, and then forwards calls.
//!
//! The servers run beside the harness, not inside the sandbox: they hold
//! credentials the model must not reach. A child process starts with an
//! almost empty environment, so it sees neither the model's key nor the
//! credential of another server.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use crate::engine::TenantId;
use crate::providers::wire::DataLines;
use crate::secrets::{OutboundRequest, SecretBroker, SecretRef};
use crate::{Error, Result};

/// The MCP revision the harness asks for. A server may answer with another
/// one it supports; the harness uses only what all revisions share.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The longest a server may take to start, answer the handshake and list
/// its tools. Long, because `npx` and `uvx` download a server on first use.
pub const START_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest one tool call may take, unless the config sets another
/// limit for the server.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// The largest message a server may send. A longer one ends the connection:
/// the harness would have to hold all of it in memory.
const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// How much of a child's stderr is kept, to say why it stopped.
const STDERR_KEPT: usize = 2000;

/// Variables of the harness's own environment a child process gets. All
/// others are held back: one of them is the model's key.
const PASSED_ENV: [&str; 18] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TERM",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
];

/// The value of one environment variable of a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvValue {
    /// Written in the config as it is.
    Plain(String),
    /// A credential. The secret broker sets it; this module never holds it.
    Secret(SecretRef),
}

/// A header that carries a credential to an HTTP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretHeader {
    pub name: String,
    /// The header's value with `{secret}` where the credential goes, for
    /// example `Bearer {secret}`.
    pub template: String,
    pub secret: SecretRef,
}

/// How to reach one upstream server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Start a child process and speak MCP over its stdin and stdout.
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, EnvValue)>,
    },
    /// Speak MCP over HTTP ("streamable HTTP").
    Http {
        url: String,
        headers: Vec<SecretHeader>,
    },
}

/// One upstream server from config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamConfig {
    pub name: String,
    pub transport: Transport,
    /// The longest one tool call may take. `None`: [`CALL_TIMEOUT`].
    pub call_timeout: Option<Duration>,
}

/// A tool as its server describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input.
    pub input_schema: Value,
    /// Whether a repeated call acts again, as far as the server says:
    /// `Some(true)` for a tool it declares neither read-only nor
    /// idempotent, `Some(false)` for one it declares either, `None` when it
    /// declares nothing.
    pub acts_each_time: Option<bool>,
}

/// What a tool call gave back, as text for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOutcome {
    pub content: String,
    pub is_error: bool,
}

/// A server's answer to one request.
enum Reply {
    Result(Value),
    /// The server refused the request. Holds its message.
    Refused(String),
}

fn failed(what: impl Into<String>) -> Error {
    Error::Mcp(what.into())
}

fn unreadable<E>(_: E) -> Error {
    failed("the server's answer cannot be read")
}

/// Reads the answer out of a JSON-RPC response message.
fn reply_of(mut message: Value) -> Reply {
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the server gave no reason");
        return Reply::Refused(text.to_string());
    }
    Reply::Result(
        message
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null),
    )
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
type Writer = Arc<AsyncMutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// A connection over two byte streams, one JSON message a line.
struct Pipe {
    writer: Writer,
    /// Requests that wait for their answer, by id.
    pending: Pending,
    /// Why the connection ended, once it has.
    ended: Arc<Mutex<Option<String>>>,
    /// The end of what the child wrote to stderr.
    stderr: Arc<Mutex<String>>,
    next_id: AtomicU64,
    reader: JoinHandle<()>,
    child: Option<Child>,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.reader.abort();
        // A launcher such as `npx` starts the server as its own child.
        // The whole group is asked to stop, so none is left behind. The
        // direct child is killed when `child` is dropped.
        let group = self
            .child
            .as_ref()
            .and_then(Child::id)
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        if let Some(group) = group {
            let _ = kill_process_group(group, Signal::TERM);
        }
    }
}

async fn write_line(writer: &Writer, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    let mut writer = writer.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

/// Reads messages until the stream ends. Answers go to the request that
/// waits for them. A request from the server is refused: the harness offers
/// a server nothing but `ping`.
async fn read_messages(
    reader: impl AsyncRead + Send + Unpin,
    writer: Writer,
    pending: Pending,
    ended: Arc<Mutex<Option<String>>>,
) {
    let mut reader = BufReader::new(reader);
    let reason = loop {
        let mut line = Vec::new();
        let read = (&mut reader)
            .take(MAX_MESSAGE_BYTES as u64)
            .read_until(b'\n', &mut line)
            .await;
        match read {
            Ok(0) => break "the server closed the connection".to_string(),
            Ok(_) if !line.ends_with(b"\n") && line.len() >= MAX_MESSAGE_BYTES => {
                break format!("the server sent a message over {MAX_MESSAGE_BYTES} bytes");
            }
            Ok(_) => {}
            Err(error) => break format!("cannot read from the server: {error}"),
        }
        // A line that is not JSON is a server that logs to stdout.
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let id = message.get("id").cloned().filter(|id| !id.is_null());
        match (message.get("method").and_then(Value::as_str), id) {
            (Some(method), Some(id)) => {
                let answer = if method == "ping" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else {
                    json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32601,
                        "message": format!("the client does not support {method}"),
                    }})
                };
                if write_line(&writer, &answer).await.is_err() {
                    break "cannot write to the server".to_string();
                }
            }
            // A notification: progress, a log line, a changed tool list.
            (Some(_), None) => {}
            (None, Some(id)) => {
                let waiting = id
                    .as_u64()
                    .and_then(|id| pending.lock().expect("lock").remove(&id));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(message);
                }
            }
            (None, None) => {}
        }
    };
    *ended.lock().expect("lock") = Some(reason);
    // Dropping the senders wakes every request that still waits.
    pending.lock().expect("lock").clear();
}

/// Keeps the end of what a child writes to stderr.
async fn keep_stderr(mut stderr: impl AsyncRead + Send + Unpin, kept: Arc<Mutex<String>>) {
    let mut chunk = [0u8; 1024];
    while let Ok(read) = stderr.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        let mut kept = kept.lock().expect("lock");
        kept.push_str(&String::from_utf8_lossy(&chunk[..read]));
        if kept.len() > STDERR_KEPT {
            let mut cut = kept.len() - STDERR_KEPT;
            while !kept.is_char_boundary(cut) {
                cut += 1;
            }
            kept.drain(..cut);
        }
    }
}

impl Pipe {
    fn over(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let writer: Writer = Arc::new(AsyncMutex::new(Box::new(writer)));
        let pending = Pending::default();
        let ended = Arc::new(Mutex::new(None));
        let reader = tokio::spawn(read_messages(
            reader,
            writer.clone(),
            pending.clone(),
            ended.clone(),
        ));
        Self {
            writer,
            pending,
            ended,
            stderr: Arc::default(),
            next_id: AtomicU64::new(1),
            reader,
            child: None,
        }
    }

    /// Why the connection is over, with what the child last said.
    fn ending(&self) -> Error {
        let reason = self
            .ended
            .lock()
            .expect("lock")
            .clone()
            .unwrap_or_else(|| "the connection ended".to_string());
        let stderr = self.stderr.lock().expect("lock").trim().to_string();
        if stderr.is_empty() {
            failed(reason)
        } else {
            failed(format!("{reason}. Its last output: {stderr}"))
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        write_line(&self.writer, &message)
            .await
            .map_err(|_| self.ending())
    }

    async fn request(&self, method: &str, params: Value, limit: Duration) -> Result<Reply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().expect("lock").insert(id, sender);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if write_line(&self.writer, &message).await.is_err() {
            self.pending.lock().expect("lock").remove(&id);
            return Err(self.ending());
        }
        match tokio::time::timeout(limit, receiver).await {
            Ok(Ok(answer)) => Ok(reply_of(answer)),
            Ok(Err(_)) => Err(self.ending()),
            Err(_) => {
                self.pending.lock().expect("lock").remove(&id);
                // Tell the server to stop working on it.
                let cancel = json!({"requestId": id, "reason": "no answer in time"});
                let _ = self.notify("notifications/cancelled", cancel).await;
                Err(failed(format!(
                    "no answer to {method} in {} s",
                    limit.as_secs()
                )))
            }
        }
    }
}

/// A connection over HTTP: one POST a message.
struct Http {
    client: reqwest::Client,
    url: String,
    headers: Vec<SecretHeader>,
    tenant: TenantId,
    broker: Arc<dyn SecretBroker>,
    /// The session id the server gave at the handshake, if it gave one.
    session: Mutex<Option<String>>,
    /// The protocol revision the server chose.
    revision: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl Http {
    /// Sends one message. Returns the answer to request `id`, or `None` for
    /// a notification.
    async fn post(&self, message: &Value, id: Option<u64>) -> Result<Option<Value>> {
        let mut request = self
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .json(message);
        // The credential is put in here, as the request leaves.
        for header in &self.headers {
            let mut outbound = OutboundRequest {
                url: self.url.clone(),
                headers: vec![(header.name.clone(), header.template.clone())],
            };
            self.broker
                .apply(&self.tenant, &header.secret, &mut outbound)
                .await?;
            for (name, value) in outbound.headers {
                request = request.header(name, value);
            }
        }
        if let Some(session) = self.session.lock().expect("lock").clone() {
            request = request.header("mcp-session-id", session);
        }
        if let Some(revision) = self.revision.lock().expect("lock").clone() {
            request = request.header("mcp-protocol-version", revision);
        }
        let response = request
            .send()
            .await
            .map_err(|error| failed(format!("cannot reach the server: {}", error.without_url())))?;
        let status = response.status();
        if !status.is_success() {
            return Err(failed(format!(
                "the server answered HTTP {}",
                status.as_u16()
            )));
        }
        if let Some(session) = response.headers().get("mcp-session-id")
            && let Ok(session) = session.to_str()
        {
            *self.session.lock().expect("lock") = Some(session.to_string());
        }
        let Some(id) = id else {
            return Ok(None);
        };
        let is_ours = |message: &Value| {
            message.get("method").is_none() && message.get("id").and_then(Value::as_u64) == Some(id)
        };
        let streamed = response
            .headers()
            .get("content-type")
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        if !streamed {
            let body = response.bytes().await.map_err(unreadable)?;
            if body.len() > MAX_MESSAGE_BYTES {
                return Err(failed(format!(
                    "the server sent a message over {MAX_MESSAGE_BYTES} bytes"
                )));
            }
            let answer: Value = serde_json::from_slice(&body).map_err(unreadable)?;
            return if is_ours(&answer) {
                Ok(Some(answer))
            } else {
                Err(failed("the server answered another request"))
            };
        }
        // A stream may carry notifications before the answer.
        let mut lines = DataLines::default();
        let mut bytes = response.bytes_stream();
        let mut received = 0;
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(unreadable)?;
            received += chunk.len();
            if received > MAX_MESSAGE_BYTES {
                return Err(failed(format!(
                    "the server sent an answer over {MAX_MESSAGE_BYTES} bytes"
                )));
            }
            for payload in lines.push(&chunk).map_err(unreadable)? {
                if is_ours(&payload) {
                    return Ok(Some(payload));
                }
            }
        }
        Err(failed("the server ended its answer without the result"))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.post(&message, None).await.map(|_| ())
    }

    async fn request(&self, method: &str, params: Value, limit: Duration) -> Result<Reply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        match tokio::time::timeout(limit, self.post(&message, Some(id))).await {
            Ok(answer) => Ok(reply_of(answer?.unwrap_or(Value::Null))),
            Err(_) => Err(failed(format!(
                "no answer to {method} in {} s",
                limit.as_secs()
            ))),
        }
    }
}

enum Connection {
    Pipe(Pipe),
    Http(Http),
}

impl Connection {
    async fn request(&self, method: &str, params: Value, limit: Duration) -> Result<Reply> {
        match self {
            Self::Pipe(pipe) => pipe.request(method, params, limit).await,
            Self::Http(http) => http.request(method, params, limit).await,
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        match self {
            Self::Pipe(pipe) => pipe.notify(method, params).await,
            Self::Http(http) => http.notify(method, params).await,
        }
    }
}

/// An open connection to one upstream server, with the list of its tools.
pub struct McpClient {
    name: String,
    connection: Connection,
    tools: Vec<McpTool>,
    call_timeout: Duration,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("name", &self.name)
            .field("tools", &self.tools.len())
            .finish()
    }
}

impl McpClient {
    /// Connects, completes the MCP handshake and asks for the tools.
    ///
    /// A child process gets the variables in [`PASSED_ENV`] and the ones
    /// its config entry sets, nothing else.
    pub async fn connect(
        config: UpstreamConfig,
        tenant: &TenantId,
        broker: Arc<dyn SecretBroker>,
    ) -> Result<Self> {
        let name = config.name;
        let call_timeout = config.call_timeout.unwrap_or(CALL_TIMEOUT);
        let connection = match config.transport {
            Transport::Stdio { command, args, env } => {
                let mut process = Command::new(&command);
                process.args(&args).env_clear();
                for passed in PASSED_ENV {
                    if let Ok(value) = std::env::var(passed) {
                        process.env(passed, value);
                    }
                }
                for (variable, value) in &env {
                    match value {
                        EnvValue::Plain(value) => {
                            process.env(variable, value);
                        }
                        EnvValue::Secret(secret) => {
                            broker
                                .apply_env(tenant, secret, variable, &mut process)
                                .await?;
                        }
                    }
                }
                process
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0)
                    .kill_on_drop(true);
                let mut child = process
                    .spawn()
                    .map_err(|error| failed(format!("{name}: cannot start {command}: {error}")))?;
                let (Some(stdin), Some(stdout), Some(stderr)) =
                    (child.stdin.take(), child.stdout.take(), child.stderr.take())
                else {
                    return Err(failed(format!("{name}: cannot reach the process")));
                };
                let mut pipe = Pipe::over(stdout, stdin);
                tokio::spawn(keep_stderr(stderr, pipe.stderr.clone()));
                pipe.child = Some(child);
                Connection::Pipe(pipe)
            }
            Transport::Http { url, headers } => Connection::Http(Http {
                // A redirect is not followed: it would carry the credential
                // to another address.
                client: reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|error| failed(format!("cannot build HTTP client: {error}")))?,
                url,
                headers,
                tenant: tenant.clone(),
                broker,
                session: Mutex::default(),
                revision: Mutex::default(),
                next_id: AtomicU64::new(1),
            }),
        };
        let mut client = Self::start(name, connection).await?;
        client.call_timeout = call_timeout;
        Ok(client)
    }

    /// A client over two byte streams that already reach a server. Used by
    /// tests; `connect` is the way from a config entry.
    pub async fn over(
        name: impl Into<String>,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Result<Self> {
        Self::start(name.into(), Connection::Pipe(Pipe::over(reader, writer))).await
    }

    async fn start(name: String, connection: Connection) -> Result<Self> {
        let named = |error: Error| match error {
            Error::Mcp(what) => failed(format!("{name}: {what}")),
            other => other,
        };
        let started = async {
            let hello = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "milyan", "version": env!("CARGO_PKG_VERSION")},
            });
            let server = match connection
                .request("initialize", hello, START_TIMEOUT)
                .await?
            {
                Reply::Result(server) => server,
                Reply::Refused(why) => {
                    return Err(failed(format!("the server refused the handshake: {why}")));
                }
            };
            if let (Connection::Http(http), Some(revision)) = (
                &connection,
                server.get("protocolVersion").and_then(Value::as_str),
            ) {
                *http.revision.lock().expect("lock") = Some(revision.to_string());
            }
            connection
                .notify("notifications/initialized", json!({}))
                .await?;

            let mut tools = Vec::new();
            let mut cursor: Option<String> = None;
            // A server gives its tools in pages. 100 pages is a server
            // that never ends.
            for _ in 0..100 {
                let params = match &cursor {
                    Some(cursor) => json!({"cursor": cursor}),
                    None => json!({}),
                };
                let page = match connection
                    .request("tools/list", params, START_TIMEOUT)
                    .await?
                {
                    Reply::Result(page) => page,
                    Reply::Refused(why) => {
                        return Err(failed(format!("the server did not list its tools: {why}")));
                    }
                };
                for tool in page
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(tool_name) = tool.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let hint = |name: &str| {
                        tool.get("annotations")
                            .and_then(|annotations| annotations.get(name))
                            .and_then(Value::as_bool)
                    };
                    let acts_each_time = match (hint("readOnlyHint"), hint("idempotentHint")) {
                        (None, None) => None,
                        (read_only, idempotent) => {
                            Some(read_only != Some(true) && idempotent != Some(true))
                        }
                    };
                    tools.push(McpTool {
                        acts_each_time,
                        name: tool_name.to_string(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input_schema: tool
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                    });
                }
                cursor = page
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if cursor.is_none() {
                    break;
                }
            }
            Ok(tools)
        };
        // One limit for the whole start, whatever the server does.
        let tools = match tokio::time::timeout(START_TIMEOUT, started).await {
            Ok(tools) => tools.map_err(named)?,
            Err(_) => {
                return Err(failed(format!(
                    "{name}: the server was not ready in {} s",
                    START_TIMEOUT.as_secs()
                )));
            }
        };
        Ok(Self {
            name,
            connection,
            tools,
            call_timeout: CALL_TIMEOUT,
        })
    }

    /// The upstream's name from config.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tools the server listed when the client connected. A list that
    /// changes later is not read again: a session's tools stay the same.
    pub fn tools(&self) -> &[McpTool] {
        &self.tools
    }

    /// Runs one tool. `Ok` holds what the server said, also when the tool
    /// failed or the server refused the call. `Err` means no answer came.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<CallOutcome> {
        self.call_within(tool, arguments, self.call_timeout).await
    }

    /// [`McpClient::call`] with another time limit.
    pub async fn call_within(
        &self,
        tool: &str,
        arguments: Value,
        limit: Duration,
    ) -> Result<CallOutcome> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let params = json!({"name": tool, "arguments": arguments});
        Ok(
            match self.connection.request("tools/call", params, limit).await? {
                Reply::Result(result) => outcome(&result),
                Reply::Refused(why) => CallOutcome {
                    content: why,
                    is_error: true,
                },
            },
        )
    }
}

/// Turns a `tools/call` result into text. The model reads text only, so a
/// picture or a sound is named, not shown.
fn outcome(result: &Value) -> CallOutcome {
    let text_of = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut parts = Vec::new();
    for block in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = text_of(block, "type");
        match kind.as_str() {
            "text" => parts.push(text_of(block, "text")),
            "image" | "audio" => {
                let bytes = text_of(block, "data").len() / 4 * 3;
                parts.push(format!(
                    "[{kind}: {}, about {bytes} bytes, not shown]",
                    text_of(block, "mimeType")
                ));
            }
            "resource" => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                match resource.get("text").and_then(Value::as_str) {
                    Some(text) => parts.push(text.to_string()),
                    None => parts.push(format!(
                        "[resource: {}, not shown]",
                        text_of(resource, "uri")
                    )),
                }
            }
            "resource_link" => parts.push(format!("[resource link: {}]", text_of(block, "uri"))),
            _ => {}
        }
    }
    // A server may give its result as data only.
    if parts.is_empty()
        && let Some(data) = result
            .get("structuredContent")
            .filter(|data| !data.is_null())
    {
        parts.push(data.to_string());
    }
    CallOutcome {
        content: parts.join("\n"),
        is_error: result.get("isError").and_then(Value::as_bool) == Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_becomes_text_and_names_what_it_cannot_show() {
        let result = json!({"content": [
            {"type": "text", "text": "first"},
            {"type": "image", "data": "AAAAAAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "inside"}},
            {"type": "resource", "resource": {"uri": "file:///a.bin", "blob": "AAAA"}},
            {"type": "resource_link", "uri": "file:///b.txt", "name": "b"},
            {"type": "something-new"},
        ]});
        assert_eq!(
            outcome(&result),
            CallOutcome {
                content: "first\n[image: image/png, about 6 bytes, not shown]\ninside\n\
                          [resource: file:///a.bin, not shown]\n[resource link: file:///b.txt]"
                    .into(),
                is_error: false,
            }
        );
    }

    #[test]
    fn a_failed_tool_and_a_result_of_data_only_are_read() {
        let failed =
            json!({"content": [{"type": "text", "text": "no such issue"}], "isError": true});
        assert_eq!(
            outcome(&failed),
            CallOutcome {
                content: "no such issue".into(),
                is_error: true
            }
        );
        let data = json!({"content": [], "structuredContent": {"count": 3}});
        assert_eq!(outcome(&data).content, r#"{"count":3}"#);
        assert_eq!(outcome(&json!({})).content, "");
    }

    #[test]
    fn a_refusal_carries_the_servers_message() {
        let refused = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "Unknown tool: x"}});
        assert!(matches!(reply_of(refused), Reply::Refused(why) if why == "Unknown tool: x"));
        let answered = json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}});
        assert!(matches!(reply_of(answered), Reply::Result(result) if result["ok"] == true));
    }
}
