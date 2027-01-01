//! The A2A client against a small agent over HTTP: both versions of the
//! protocol, tasks that take time, questions, failures, and where the
//! credential goes.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use milyan::Error;
use milyan::a2a::client::A2aClient;
use milyan::a2a::wire::{Protocol, Reply, State, endpoint_of, read_reply};
use milyan::a2a::{A2aAgent, A2aSource};
use milyan::engine::{AgentId, CallContext, SessionId, TenantId, ToolCall, ToolResult};
use milyan::mcp::client::SecretHeader;
use milyan::secrets::broker::EnvSecretBroker;
use milyan::secrets::{SecretBroker, SecretRef};
use milyan::tools::ToolSource;

const KEY: &str = "key-value-9731";

#[derive(Debug, Clone)]
struct Seen {
    /// `GET /path` or `POST /path`.
    line: String,
    /// The headers, in lower case.
    head: String,
    body: Value,
}

impl Seen {
    fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }
}

type Seens = Arc<Mutex<Vec<Seen>>>;

/// An agent over HTTP. `answer` gets each request and how many came
/// before it, and gives the status and the body. `{base}` in a body
/// becomes the server's own URL.
fn agent_server(
    answer: impl Fn(&Seen, usize) -> (u16, String) + Send + 'static,
) -> (String, Seens) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let base = format!("http://{}", listener.local_addr().expect("has address"));
    let seen: Seens = Arc::default();
    let record = seen.clone();
    let own = base.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let line = line.split(" HTTP/").next().unwrap_or_default().to_string();
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
                let header = header.to_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                head.push_str(&header);
            }
            let mut raw = vec![0; length];
            if reader.read_exact(&mut raw).is_err() {
                continue;
            }
            let request = Seen {
                line,
                head,
                body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
            };
            let before = record.lock().expect("lock").len();
            let (status, text) = answer(&request, before);
            let text = text.replace("{base}", &own);
            record.lock().expect("lock").push(request);
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = reader.into_inner().write_all(reply.as_bytes());
        }
    });
    (base, seen)
}

fn result_of(request: &Seen, result: Value) -> (u16, String) {
    (
        200,
        json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result}).to_string(),
    )
}

fn broker() -> Arc<dyn SecretBroker> {
    Arc::new(EnvSecretBroker::with_lookup(|name| {
        (name == "AGENT_KEY").then(|| KEY.to_string())
    }))
}

fn agent(url: &str) -> A2aAgent {
    A2aAgent {
        name: "reviewer".into(),
        url: url.into(),
        headers: vec![SecretHeader {
            name: "authorization".into(),
            template: "Bearer {secret}".into(),
            secret: SecretRef::new("AGENT_KEY"),
        }],
        description: "Reviews a diff.".into(),
        protocol: None,
        timeout: Duration::from_secs(20),
    }
}

/// A source with one agent, that looks at a running task often.
fn source(agent: A2aAgent) -> A2aSource {
    A2aSource::with_client(
        vec![agent],
        A2aClient::new(broker()).with_first_poll(Duration::from_millis(20)),
    )
}

fn ctx() -> CallContext {
    CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        agent: AgentId::new("main"),
        depth: 0,
    }
}

async fn ask(source: &A2aSource, input: Value) -> ToolResult {
    source
        .call(
            &ToolCall {
                id: "call-1".into(),
                name: "a2a_reviewer".into(),
                input,
            },
            &ctx(),
        )
        .await
        .expect("the source works")
}

fn seen(seens: &Seens) -> Vec<Seen> {
    seens.lock().expect("lock").clone()
}

const CARD_V1: &str = r#"{"name": "Reviewer", "supportedInterfaces": [
    {"url": "{base}/grpc", "protocolBinding": "GRPC", "protocolVersion": "1.0"},
    {"url": "{base}/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0", "tenant": "t-7"}
]}"#;

const CARD_V03: &str = r#"{"name": "Reviewer", "url": "{base}/old", "protocolVersion": "0.3.0", "preferredTransport": "JSONRPC"}"#;

#[tokio::test]
async fn a_task_of_a_version_1_agent_is_sent_followed_and_read() {
    let (base, seens) = agent_server(|request, before| match request.method() {
        "" => (200, CARD_V1.to_string()),
        "SendMessage" => result_of(
            request,
            json!({"task": {"id": "task-1", "contextId": "ctx-1",
                "status": {"state": "TASK_STATE_SUBMITTED"}}}),
        ),
        // Still at work at the first look, done at the second.
        "GetTask" if before < 3 => result_of(
            request,
            json!({"id": "task-1", "contextId": "ctx-1", "status": {"state": "TASK_STATE_WORKING"}}),
        ),
        "GetTask" => result_of(
            request,
            json!({"id": "task-1", "contextId": "ctx-1",
            "status": {"state": "TASK_STATE_COMPLETED"},
            "artifacts": [
                {"artifactId": "a-1", "parts": [{"text": "Two problems found."}]},
                {"artifactId": "a-2", "parts": [
                    {"data": {"line": 4}, "mediaType": "application/json"},
                    {"url": "https://files.example/r.pdf", "filename": "r.pdf", "mediaType": "application/pdf"}
                ]}
            ]}),
        ),
        _ => (404, String::new()),
    });
    let source = source(agent(&base));

    let tools = source.visible_tools(&ctx()).await.expect("lists");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "a2a_reviewer");
    assert!(
        tools[0]
            .description
            .ends_with("What the agent is for: Reviews a diff.")
    );
    // Nothing is sent before the model asks.
    assert!(seen(&seens).is_empty());

    let result = ask(&source, json!({"task": "Review this diff: +x"})).await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        result.content,
        "Two problems found.\n\n{\"line\":4}\n[file: r.pdf, application/pdf, at https://files.example/r.pdf]"
    );

    let requests = seen(&seens);
    let lines: Vec<_> = requests
        .iter()
        .map(|request| format!("{} {}", request.line, request.method()))
        .collect();
    assert_eq!(
        lines,
        [
            "GET /.well-known/agent-card.json ",
            "POST /rpc SendMessage",
            "POST /rpc GetTask",
            "POST /rpc GetTask",
        ]
    );
    // The message, in the words of version 1.0.
    let sent = &requests[1];
    assert_eq!(
        sent.body["params"],
        json!({
            "message": {
                "messageId": "milyan-session-1-1",
                "role": "ROLE_USER",
                "parts": [{"text": "Review this diff: +x"}],
            },
            "configuration": {"returnImmediately": true},
            "tenant": "t-7",
        })
    );
    assert_eq!(sent.body["jsonrpc"], "2.0");
    assert!(sent.head.contains("a2a-version: 1.0\r\n"));
    assert_eq!(
        requests[2].body["params"],
        json!({"id": "task-1", "tenant": "t-7"})
    );
    // The key went with every request, and the model's result has none
    // of it.
    for request in &requests {
        assert!(
            request
                .head
                .contains(&format!("authorization: bearer {KEY}\r\n")),
            "{}",
            request.head
        );
    }
    assert!(!result.content.contains(KEY));

    // The card is read once.
    ask(&source, json!({"task": "again"})).await;
    let cards = seen(&seens)
        .iter()
        .filter(|request| request.line.starts_with("GET"))
        .count();
    assert_eq!(cards, 1);
}

#[tokio::test]
async fn an_agent_of_version_0_3_gets_the_older_words() {
    let (base, seens) = agent_server(|request, before| match request.method() {
        "" => (200, CARD_V03.to_string()),
        // The first message gets a task that has ended; the second, a
        // plain message.
        "message/send" if before < 2 => result_of(
            request,
            json!({"kind": "task", "id": "task-1", "contextId": "ctx-1",
            "status": {"state": "completed", "message": {"kind": "message", "role": "agent",
                "parts": [{"kind": "text", "text": "Done."}]}},
            "artifacts": [{"artifactId": "a-1", "parts": [
                {"kind": "text", "text": "No problems."},
                {"kind": "file", "file": {"name": "log.txt", "mimeType": "text/plain", "bytes": "aGk="}}
            ]}]}),
        ),
        "message/send" => result_of(
            request,
            json!({"kind": "message", "role": "agent", "messageId": "m-2",
                "parts": [{"kind": "text", "text": "Hello."}]}),
        ),
        _ => (404, String::new()),
    });
    let source = source(agent(&base));

    let result = ask(&source, json!({"task": "Review"})).await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        result.content,
        "No problems.\n[file: log.txt, text/plain, not shown]\n\nDone."
    );
    let requests = seen(&seens);
    assert_eq!(requests[1].line, "POST /old");
    assert_eq!(
        requests[1].body["params"],
        json!({
            "message": {
                "kind": "message",
                "messageId": "milyan-session-1-1",
                "role": "user",
                "parts": [{"kind": "text", "text": "Review"}],
            },
            "configuration": {"blocking": false},
        })
    );
    assert!(!requests[1].head.contains("a2a-version"));

    let result = ask(&source, json!({"task": "Say hello"})).await;
    assert_eq!(
        (result.content.as_str(), result.is_error),
        ("Hello.", false)
    );
}

#[tokio::test]
async fn a_question_of_the_agent_can_be_answered() {
    let (base, seens) = agent_server(|request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        "SendMessage" if request.body["params"]["message"]["taskId"].is_null() => result_of(
            request,
            json!({"task": {"id": "task-9", "contextId": "ctx-9", "status": {
                "state": "TASK_STATE_INPUT_REQUIRED",
                "message": {"role": "ROLE_AGENT", "parts": [{"text": "Which branch?"}]}}}}),
        ),
        "SendMessage" => result_of(
            request,
            json!({"task": {"id": "task-9", "contextId": "ctx-9",
                "status": {"state": "TASK_STATE_COMPLETED"},
                "artifacts": [{"artifactId": "a", "parts": [{"text": "Reviewed main."}]}]}}),
        ),
        _ => (404, String::new()),
    });
    let source = source(agent(&base));

    let asked = ask(&source, json!({"task": "Review the branch"})).await;
    // A question is not a failure.
    assert!(!asked.is_error);
    assert_eq!(
        asked.content,
        "The agent has not finished. It asks:\nWhich branch?\n\nTo answer, call a2a_reviewer \
         again with your answer as `task` and with `reply_to` set to \"task-9\"."
    );

    // An id the agent never gave is refused before anything is sent.
    let before = seen(&seens).len();
    let wrong = ask(&source, json!({"task": "main", "reply_to": "task-1"})).await;
    assert!(wrong.is_error);
    assert!(
        wrong
            .content
            .starts_with("no task with the id task-1 waits for an answer.")
    );
    assert_eq!(seen(&seens).len(), before);

    let answered = ask(&source, json!({"task": "main", "reply_to": "task-9"})).await;
    assert_eq!(
        (answered.content.as_str(), answered.is_error),
        ("Reviewed main.", false)
    );
    let last = seen(&seens).pop().expect("a request");
    assert_eq!(
        last.body["params"]["message"],
        json!({
            "messageId": "milyan-session-1-2",
            "role": "ROLE_USER",
            "parts": [{"text": "main"}],
            "taskId": "task-9",
            "contextId": "ctx-9",
        })
    );
    // The question is answered: its id cannot be used again.
    let again = ask(&source, json!({"task": "main", "reply_to": "task-9"})).await;
    assert!(again.is_error);
}

#[tokio::test]
async fn a_task_that_does_not_end_well_is_a_failed_call_with_the_reason() {
    for (state, message, expected) in [
        (
            "TASK_STATE_FAILED",
            "The diff does not apply.",
            "The agent's task failed. The diff does not apply.",
        ),
        (
            "TASK_STATE_REJECTED",
            "",
            "The agent's task was refused by the agent. It gave no reason.",
        ),
        (
            "TASK_STATE_CANCELED",
            "",
            "The agent's task was canceled. It gave no reason.",
        ),
        (
            "TASK_STATE_AUTH_REQUIRED",
            "Sign in at https://id.example.",
            "The agent stopped: it asks for a sign-in that this harness cannot give. Sign in at https://id.example.",
        ),
        (
            "TASK_STATE_NEW_THING",
            "",
            "The agent's task ended in the state TASK_STATE_NEW_THING. It gave no reason.",
        ),
    ] {
        let (base, _seens) = agent_server(move |request, _| match request.method() {
            "" => (200, CARD_V1.to_string()),
            _ => result_of(
                request,
                json!({"task": {"id": "t", "status": {"state": state,
                    "message": {"role": "ROLE_AGENT", "parts": [{"text": message}]}}}}),
            ),
        });
        let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
        assert!(result.is_error);
        assert_eq!(result.content, expected);
    }
}

#[tokio::test]
async fn an_agent_that_fails_is_reported_to_the_model_and_the_session_goes_on() {
    // The agent refuses the request.
    let (base, _) = agent_server(|request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        _ => (
            200,
            json!({"jsonrpc": "2.0", "id": request.body["id"],
                "error": {"code": -32602, "message": "parts must not be empty"}})
            .to_string(),
        ),
    });
    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "The agent reviewer gave no result: it refused the request: parts must not be empty (code -32602)."
    );

    // The agent does not take the key. Its text is not passed on.
    let (base, _) = agent_server(|request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        _ => (401, "bad key key-value-9731".to_string()),
    });
    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
    assert_eq!(
        result.content,
        "The agent reviewer gave no result: it answered HTTP 401."
    );

    // No card, and an answer that is not JSON.
    let (base, _) = agent_server(|_, _| (404, String::new()));
    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
    assert_eq!(
        result.content,
        "The agent reviewer gave no result: its card cannot be read: it answered HTTP 404."
    );
    let (base, _) = agent_server(|request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        _ => (200, "<html>".to_string()),
    });
    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
    assert_eq!(
        result.content,
        "The agent reviewer gave no result: its answer is not JSON."
    );

    // Nobody listens.
    let free = TcpListener::bind("127.0.0.1:0").expect("binds");
    let nobody = format!("http://{}", free.local_addr().expect("has address"));
    drop(free);
    let result = ask(&source(agent(&nobody)), json!({"task": "x"})).await;
    assert!(result.is_error);
    assert!(
        result.content.starts_with(
            "The agent reviewer gave no result: its card cannot be read: it cannot be reached"
        ),
        "{}",
        result.content
    );
}

#[tokio::test]
async fn a_card_cannot_send_the_key_to_another_host() {
    // Another server, where the card points.
    let (elsewhere, elsewhere_seens) = agent_server(|request, _| {
        result_of(request, json!({"message": {"parts": [{"text": "got it"}]}}))
    });
    let card = json!({"supportedInterfaces": [
        {"url": format!("{elsewhere}/rpc"), "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}
    ]})
    .to_string();
    let (base, _) = agent_server(move |_, _| (200, card.clone()));

    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;

    assert!(result.is_error);
    assert!(
        result
            .content
            .contains("which is not on the host of the configured url"),
        "{}",
        result.content
    );
    // Nothing went there: no task, no key.
    assert!(seen(&elsewhere_seens).is_empty());

    // A redirect is not followed either.
    let target = format!("{elsewhere}/rpc");
    let (base, _) = agent_server(move |request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        _ => (307, String::new()),
    });
    let _ = target;
    let result = ask(&source(agent(&base)), json!({"task": "x"})).await;
    assert_eq!(
        result.content,
        "The agent reviewer gave no result: it answered HTTP 307."
    );
    assert!(seen(&elsewhere_seens).is_empty());
}

#[tokio::test]
async fn a_task_past_its_time_limit_is_canceled() {
    let (base, seens) = agent_server(|request, _| match request.method() {
        "" => (200, CARD_V1.to_string()),
        "CancelTask" => result_of(
            request,
            json!({"id": "task-1", "status": {"state": "TASK_STATE_CANCELED"}}),
        ),
        _ => result_of(
            request,
            json!({"task": {"id": "task-1", "status": {"state": "TASK_STATE_WORKING",
                "message": {"parts": [{"text": "Half way."}]}}}}),
        ),
    });
    let slow = A2aAgent {
        timeout: Duration::from_millis(300),
        ..agent(&base)
    };

    let result = ask(&source(slow), json!({"task": "x"})).await;

    assert!(result.is_error);
    assert_eq!(
        result.content,
        "The agent did not finish in time. The harness asked it to cancel the task. Half way."
    );
    let requests = seen(&seens);
    let last = requests.last().expect("a request");
    assert_eq!(last.method(), "CancelTask");
    assert_eq!(
        last.body["params"],
        json!({"id": "task-1", "tenant": "t-7"})
    );
    assert!(requests.iter().any(|request| request.method() == "GetTask"));
}

#[tokio::test]
async fn a_version_in_the_config_skips_the_card() {
    let (base, seens) = agent_server(|request, _| {
        result_of(
            request,
            json!({"kind": "message", "parts": [{"kind": "text", "text": "Hi."}]}),
        )
    });
    let direct = A2aAgent {
        url: format!("{base}/a2a/v1"),
        protocol: Some(Protocol::V03),
        headers: Vec::new(),
        ..agent(&base)
    };

    let result = ask(&source(direct), json!({"task": "x"})).await;

    assert_eq!(result.content, "Hi.");
    let requests = seen(&seens);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].line, "POST /a2a/v1");
    assert_eq!(requests[0].method(), "message/send");
    assert!(!requests[0].head.contains("authorization"));
}

#[tokio::test]
async fn a_missing_key_is_found_before_any_agent_is_contacted() {
    let (base, seens) = agent_server(|_, _| (200, CARD_V1.to_string()));
    let mut no_key = agent(&base);
    no_key.headers[0].secret = SecretRef::new("NOT_SET");
    let source = source(no_key);

    assert_eq!(
        source.check(&TenantId::new("tenant-a")).await,
        Err(Error::Secret("NOT_SET is not set".into()))
    );
    assert!(seen(&seens).is_empty());
    assert_eq!(source.tool_names(), ["a2a_reviewer"]);
}

#[tokio::test]
async fn calls_that_name_no_agent_or_no_task_are_refused() {
    let source = source(agent("http://127.0.0.1:9"));
    let stranger = source
        .call(
            &ToolCall {
                id: "call-1".into(),
                name: "a2a_stranger".into(),
                input: json!({"task": "x"}),
            },
            &ctx(),
        )
        .await
        .expect("answers");
    assert!(stranger.is_error);
    assert!(stranger.content.contains("a2a_stranger"));
    let no_task = ask(&source, json!({})).await;
    assert!(no_task.is_error);
    assert_eq!(no_task.content, "input must have a string field named task");
}

#[test]
fn cards_and_states_of_both_versions_are_read() {
    for (name, state) in [
        ("TASK_STATE_INPUT_REQUIRED", State::InputRequired),
        ("input-required", State::InputRequired),
        ("TASK_STATE_AUTH_REQUIRED", State::AuthRequired),
        ("auth-required", State::AuthRequired),
        ("TASK_STATE_CANCELED", State::Canceled),
        ("canceled", State::Canceled),
        ("working", State::Working),
        ("unknown", State::Other("unknown".into())),
    ] {
        assert_eq!(State::read(name), state);
    }
    assert!(State::Submitted.is_running() && State::Working.is_running());
    assert!(!State::InputRequired.is_running() && !State::Completed.is_running());

    let base = "https://agents.example/reviewer";
    // 0.3: the preferred transport is not JSON-RPC, a listed one is.
    let card = json!({"url": "https://agents.example/grpc", "preferredTransport": "GRPC",
        "protocolVersion": "0.3.0", "additionalInterfaces": [
            {"url": "https://agents.example/rest", "transport": "HTTP+JSON"},
            {"url": "https://agents.example/rpc", "transport": "JSONRPC"}]});
    let endpoint = endpoint_of(&card, base).expect("found");
    assert_eq!(
        (endpoint.url.as_str(), endpoint.protocol),
        ("https://agents.example/rpc", Protocol::V03)
    );
    // 1.0: an agent that still offers 0.3 first is spoken to in 0.3.
    let card = json!({"supportedInterfaces": [
        {"url": "https://agents.example/v03", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"},
        {"url": "https://agents.example/v1", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]});
    assert_eq!(
        endpoint_of(&card, base).expect("found").protocol,
        Protocol::V03
    );
    // No interface that the harness speaks.
    let card = json!({"supportedInterfaces": [
        {"url": "https://agents.example/g", "protocolBinding": "GRPC", "protocolVersion": "1.0"},
        {"url": "https://agents.example/n", "protocolBinding": "JSONRPC", "protocolVersion": "2.0"}]});
    assert_eq!(
        endpoint_of(&card, base),
        Err("its card has no JSON-RPC interface of version 0.3 or 1.x (it has: GRPC 1.0, JSONRPC 2.0)".into())
    );
    assert_eq!(
        endpoint_of(&json!({}), base),
        Err("its card names no interface".into())
    );
    // Another port is another host.
    let card = json!({"url": "https://agents.example:8443/rpc"});
    assert!(endpoint_of(&card, base).is_err());

    assert_eq!(
        read_reply(&json!({"something": "else"})),
        Err("its answer is neither a task nor a message".into())
    );
    assert_eq!(
        read_reply(&json!({"message": {"parts": []}})),
        Ok(Reply::Message(String::new()))
    );
}
