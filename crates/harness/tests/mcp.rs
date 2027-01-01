//! MCP: the client, the list of all tools, and the modes.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use common::ctx;
use common::mcp::{Answer, Seen, serve, text, tool};
use milyan::Error;
use milyan::engine::ToolResult;
use milyan::engine::{TenantId, ToolCall};
use milyan::mcp::client::{
    CALL_TIMEOUT, EnvValue, McpClient, SecretHeader, Transport, UpstreamConfig,
};
use milyan::mcp::modes::code_mode::RUN_SCRIPT;
use milyan::mcp::modes::deferred::{CALL_TOOL, FIND_TOOLS};
use milyan::mcp::modes::{CodeMode, Deferred, FlowCortex, Regular};
use milyan::mcp::script::{self, Ended, Limits};
use milyan::mcp::{Upstreams, is_upstream_name};
use milyan::secrets::broker::EnvSecretBroker;
use milyan::secrets::{SecretBroker, SecretRef};
use milyan::tools::NestedCalls;
use milyan::tools::ToolSource;

fn methods(seen: &Seen) -> Vec<String> {
    seen.lock()
        .expect("lock")
        .iter()
        .map(|message| message["method"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn echo(name: &str, arguments: &Value) -> Answer {
    Answer::Result(text(&format!("{name} got {arguments}")))
}

fn call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input,
    }
}

// ---- the client ----

#[tokio::test]
async fn the_client_shakes_hands_and_reads_every_page_of_tools() {
    let tools = vec![
        tool("read_issue", "Reads an issue."),
        tool("create_issue", "Creates an issue."),
        tool("merge_pull_request", "Merges a pull request."),
    ];
    let (client, seen) = serve("github", tools, echo).await;

    assert_eq!(client.name(), "github");
    let names: Vec<&str> = client
        .tools()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, ["read_issue", "create_issue", "merge_pull_request"]);
    assert_eq!(client.tools()[0].description, "Reads an issue.");
    assert_eq!(client.tools()[0].input_schema["type"], "object");

    // Handshake, the note that it is done, then two pages.
    assert_eq!(
        methods(&seen),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list"
        ]
    );
    let hello = seen.lock().expect("lock")[0]["params"].clone();
    assert_eq!(hello["protocolVersion"], "2025-06-18");
    assert_eq!(hello["clientInfo"]["name"], "milyan");
}

#[tokio::test]
async fn a_call_gives_what_the_server_said_also_when_the_tool_failed() {
    let (client, seen) =
        serve(
            "github",
            vec![tool("read_issue", "")],
            |name, arguments| match arguments["id"].as_i64() {
                Some(1) => Answer::Result(text(&format!("{name}: issue 1"))),
                Some(2) => Answer::Result(json!({
                "content": [{"type": "text", "text": "no such issue"}], "isError": true})),
                _ => Answer::Refuse("Invalid arguments: id is required"),
            },
        )
        .await;

    let found = client
        .call("read_issue", json!({"id": 1}))
        .await
        .expect("answers");
    assert_eq!(
        (found.content.as_str(), found.is_error),
        ("read_issue: issue 1", false)
    );
    let missing = client
        .call("read_issue", json!({"id": 2}))
        .await
        .expect("answers");
    assert_eq!(
        (missing.content.as_str(), missing.is_error),
        ("no such issue", true)
    );
    // A call the server refuses is a failed call the model can read.
    let refused = client
        .call("read_issue", Value::Null)
        .await
        .expect("answers");
    assert_eq!(
        (refused.content.as_str(), refused.is_error),
        ("Invalid arguments: id is required", true)
    );
    // No arguments are sent as an empty object.
    let last = seen.lock().expect("lock").last().expect("a call")["params"].clone();
    assert_eq!(last, json!({"name": "read_issue", "arguments": {}}));
}

#[tokio::test]
async fn what_a_server_sends_before_its_answer_does_not_confuse_the_client() {
    let (client, seen) = serve("noisy", vec![tool("work", "")], |_, _| {
        Answer::Noisy(text("done"))
    })
    .await;

    let outcome = client.call("work", json!({})).await.expect("answers");
    assert_eq!(outcome.content, "done");

    // The server's `ping` got an answer; its other request was refused.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let seen = seen.lock().expect("lock");
    let answer_to = |id: &str| {
        seen.iter()
            .find(|message| message["id"] == id)
            .cloned()
            .expect("answered")
    };
    assert_eq!(answer_to("srv-1")["result"], json!({}));
    assert_eq!(answer_to("srv-2")["error"]["code"], -32601);
}

#[tokio::test(start_paused = true)]
async fn a_call_without_an_answer_ends_at_the_time_limit() {
    let (client, seen) = serve("slow", vec![tool("work", "")], |_, arguments| {
        if arguments["id"] == 1 {
            Answer::Silent
        } else {
            Answer::Result(text("quick"))
        }
    })
    .await;

    let started = tokio::time::Instant::now();
    let error = client
        .call("work", json!({"id": 1}))
        .await
        .expect_err("times out");
    assert_eq!(error, Error::Mcp("no answer to tools/call in 120 s".into()));
    assert_eq!(started.elapsed(), CALL_TIMEOUT);

    // The server is told to stop, and the connection still works.
    let quick = client
        .call("work", json!({"id": 2}))
        .await
        .expect("answers");
    assert_eq!(quick.content, "quick");
    assert!(methods(&seen).contains(&"notifications/cancelled".to_string()));
}

#[tokio::test]
async fn a_server_that_goes_away_fails_the_call_that_waits_and_the_next() {
    let (client, _) = serve("gone", vec![tool("work", "")], |_, _| Answer::Close).await;
    let expected = Error::Mcp("the server closed the connection".into());
    assert_eq!(
        client.call("work", json!({})).await.expect_err("fails"),
        expected
    );
    assert_eq!(
        client.call("work", json!({})).await.expect_err("fails"),
        expected
    );
}

#[tokio::test]
async fn what_a_server_declares_about_repeating_a_tool_is_read() {
    use common::mcp::{acting_tool, reading_tool};
    let mut idempotent = tool("set_label", "");
    idempotent["annotations"] = json!({"idempotentHint": true});
    let mut titled = tool("search", "");
    titled["annotations"] = json!({"title": "Search"});
    let (client, _) = serve(
        "github",
        vec![
            acting_tool("create_issue", ""),
            reading_tool("read_issue", ""),
            idempotent,
            titled,
            tool("unknown", ""),
        ],
        echo,
    )
    .await;
    let declared: Vec<Option<bool>> = client
        .tools()
        .iter()
        .map(|tool| tool.acts_each_time)
        .collect();
    // Acts each time; read-only; idempotent; and two that say nothing.
    assert_eq!(declared, [Some(true), Some(false), Some(false), None, None]);
}

// ---- a server as a child process ----

/// An MCP server in Python. Its tool `env` returns the process's
/// environment; `pid` its process id.
const SERVER: &str = r#"
import json, os, sys
if os.environ.get("FAIL_AT_START"):
    sys.stderr.write("fake server: the token is not valid\n")
    sys.exit(3)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
             "serverInfo": {"name": "py", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "env", "inputSchema": {"type": "object"}},
                       {"name": "pid", "inputSchema": {"type": "object"}}]}
    elif m["params"]["name"] == "env":
        r = {"content": [{"type": "text", "text": json.dumps(dict(os.environ))}]}
    else:
        r = {"content": [{"type": "text", "text": str(os.getpid())}]}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n")
    sys.stdout.flush()
"#;

fn broker() -> Arc<dyn SecretBroker> {
    Arc::new(EnvSecretBroker::with_lookup(|name| {
        (name == "GITHUB_TOKEN").then(|| "ghp-value".to_string())
    }))
}

fn python_server(dir: &TempDir, env: Vec<(String, EnvValue)>) -> UpstreamConfig {
    let script = dir.path().join("server.py");
    std::fs::write(&script, SERVER).expect("writes");
    UpstreamConfig {
        name: "py".into(),
        transport: Transport::Stdio {
            command: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env,
        },
        call_timeout: None,
    }
}

#[tokio::test]
async fn a_child_process_gets_its_own_variables_and_not_the_harnesss() {
    let dir = TempDir::new().expect("temp dir");
    let config = python_server(
        &dir,
        vec![
            ("TOOLSETS".into(), EnvValue::Plain("issues".into())),
            (
                "GITHUB_PERSONAL_ACCESS_TOKEN".into(),
                EnvValue::Secret(SecretRef::new("GITHUB_TOKEN")),
            ),
        ],
    );
    let client = McpClient::connect(config, &TenantId::new("tenant-a"), broker())
        .await
        .expect("connects");

    let outcome = client.call("env", json!({})).await.expect("answers");
    let env: Value = serde_json::from_str(&outcome.content).expect("JSON");
    assert_eq!(env["TOOLSETS"], "issues");
    assert_eq!(env["GITHUB_PERSONAL_ACCESS_TOKEN"], "ghp-value");
    assert!(env["PATH"].is_string());
    // Cargo sets this for the test process. The child must not have it: in
    // the same way it does not get the model's key.
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
    assert!(env.get("CARGO_MANIFEST_DIR").is_none(), "{env}");
}

#[tokio::test]
async fn a_child_process_ends_with_its_client() {
    let dir = TempDir::new().expect("temp dir");
    let client = McpClient::connect(python_server(&dir, vec![]), &TenantId::new("t"), broker())
        .await
        .expect("connects");
    let pid = client
        .call("pid", json!({}))
        .await
        .expect("answers")
        .content;
    let alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("runs")
            .success()
    };
    assert!(alive(&pid));

    drop(client);

    for _ in 0..50 {
        if !alive(&pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the server process {pid} still runs");
}

#[tokio::test]
async fn a_server_that_does_not_start_says_why() {
    let tenant = TenantId::new("t");
    let missing = UpstreamConfig {
        name: "github".into(),
        transport: Transport::Stdio {
            command: "no-such-mcp-server".into(),
            args: vec![],
            env: vec![],
        },
        call_timeout: None,
    };
    let Error::Mcp(why) = McpClient::connect(missing, &tenant, broker())
        .await
        .expect_err("fails")
    else {
        panic!("an MCP error");
    };
    assert!(
        why.starts_with("github: cannot start no-such-mcp-server: "),
        "{why}"
    );

    // A server that stops at once: what it wrote to stderr is the reason.
    let dir = TempDir::new().expect("temp dir");
    let stops = python_server(
        &dir,
        vec![("FAIL_AT_START".into(), EnvValue::Plain("1".into()))],
    );
    let error = McpClient::connect(stops, &tenant, broker())
        .await
        .expect_err("fails");
    assert_eq!(
        error,
        Error::Mcp(
            "py: the server closed the connection. Its last output: \
             fake server: the token is not valid"
                .into()
        )
    );

    // A secret that is not set: the server is not started.
    let dir = TempDir::new().expect("temp dir");
    let no_secret = python_server(
        &dir,
        vec![("TOKEN".into(), EnvValue::Secret(SecretRef::new("NOT_SET")))],
    );
    assert_eq!(
        McpClient::connect(no_secret, &tenant, broker())
            .await
            .expect_err("fails"),
        Error::Secret("NOT_SET is not set".into())
    );
}

// ---- a server over HTTP ----

struct HttpSeen {
    head: String,
    body: Value,
}

/// An MCP server over HTTP that answers each request on its own connection.
/// The handshake gives a session id; the tool list comes as a stream with a
/// notification before the answer.
fn http_server(status_of_calls: u16) -> (String, Arc<Mutex<Vec<HttpSeen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let url = format!("http://{}/mcp", listener.local_addr().expect("has address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let line = line.to_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut raw = vec![0; length];
            if reader.read_exact(&mut raw).is_err() {
                continue;
            }
            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let id = body["id"].clone();
            let answer = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
            let (status, kind, extra, text) = match body["method"].as_str() {
                Some("initialize") => (
                    200,
                    "application/json",
                    "mcp-session-id: session-7\r\n",
                    answer(json!({"protocolVersion": "2025-03-26", "capabilities": {}}))
                        .to_string(),
                ),
                Some("tools/list") => (
                    200,
                    "text/event-stream",
                    "",
                    format!(
                        "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                        json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}}),
                        answer(json!({"tools": [{"name": "search", "description": "Searches."}]}))
                    ),
                ),
                Some("tools/call") if status_of_calls == 200 => (
                    200,
                    "application/json",
                    "",
                    answer(json!({"content": [{"type": "text", "text": "3 pages"}]})).to_string(),
                ),
                Some("tools/call") => (status_of_calls, "text/plain", "", "no".to_string()),
                _ => (202, "text/plain", "", String::new()),
            };
            record.lock().expect("lock").push(HttpSeen { head, body });
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = reader.into_inner().write_all(reply.as_bytes());
        }
    });
    (url, seen)
}

fn http_upstream(url: &str) -> UpstreamConfig {
    UpstreamConfig {
        name: "docs".into(),
        transport: Transport::Http {
            url: url.into(),
            headers: vec![SecretHeader {
                name: "authorization".into(),
                template: "Bearer {secret}".into(),
                secret: SecretRef::new("GITHUB_TOKEN"),
            }],
        },
        call_timeout: None,
    }
}

#[tokio::test]
async fn the_client_speaks_mcp_over_http_with_the_credential_in_a_header() {
    let (url, seen) = http_server(200);
    let client = McpClient::connect(http_upstream(&url), &TenantId::new("t"), broker())
        .await
        .expect("connects");

    assert_eq!(client.tools().len(), 1);
    assert_eq!(client.tools()[0].name, "search");
    // A server that gives no schema takes any object.
    assert_eq!(client.tools()[0].input_schema, json!({"type": "object"}));
    let outcome = client
        .call("search", json!({"query": "limits"}))
        .await
        .expect("answers");
    assert_eq!(outcome.content, "3 pages");

    let seen = seen.lock().expect("lock");
    let methods: Vec<&str> = seen
        .iter()
        .map(|request| request.body["method"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
    for request in seen.iter() {
        assert!(
            request.head.contains("authorization: bearer ghp-value"),
            "{}",
            request.head
        );
        assert!(
            request
                .head
                .contains("accept: application/json, text/event-stream")
        );
    }
    // The session id and the revision the server chose go on every request
    // after the handshake.
    assert!(!seen[0].head.contains("mcp-session-id"));
    for request in &seen[1..] {
        assert!(
            request.head.contains("mcp-session-id: session-7"),
            "{}",
            request.head
        );
        assert!(request.head.contains("mcp-protocol-version: 2025-03-26"));
    }
}

#[tokio::test]
async fn an_http_server_that_turns_a_call_away_fails_the_call() {
    let (url, _) = http_server(401);
    let client = McpClient::connect(http_upstream(&url), &TenantId::new("t"), broker())
        .await
        .expect("connects");
    assert_eq!(
        client.call("search", json!({})).await.expect_err("fails"),
        Error::Mcp("the server answered HTTP 401".into())
    );
}

// ---- the list of all tools ----

async fn two_upstreams() -> (Arc<Upstreams>, Seen, Seen) {
    let (github, github_seen) = serve(
        "github",
        vec![
            tool("read_issue", "Reads one issue of a repository."),
            tool("create_issue", "Creates an issue in a repository."),
            tool("merge_pull_request", "Merges a pull request."),
        ],
        echo,
    )
    .await;
    let (slack, slack_seen) = serve(
        "slack",
        vec![
            tool("post_message", "Posts a message to a channel."),
            tool("read_channel", "Reads the last messages of a channel."),
        ],
        echo,
    )
    .await;
    (
        Arc::new(Upstreams::new(vec![github, slack])),
        github_seen,
        slack_seen,
    )
}

#[tokio::test]
async fn a_tool_is_named_after_its_upstream_and_goes_to_it_under_its_own_name() {
    let (upstreams, github_seen, slack_seen) = two_upstreams().await;

    let names: Vec<&str> = upstreams
        .entries()
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "github__read_issue",
            "github__create_issue",
            "github__merge_pull_request",
            "slack__post_message",
            "slack__read_channel"
        ]
    );
    assert_eq!(
        upstreams.summary(),
        [("github".to_string(), 3), ("slack".to_string(), 2)]
    );

    let result = upstreams
        .call("call-1", "slack__post_message", json!({"id": 4}))
        .await;
    assert_eq!(result.call_id, "call-1");
    assert_eq!(result.content, r#"post_message got {"id":4}"#);
    assert!(!result.is_error);
    assert!(methods(&slack_seen).contains(&"tools/call".to_string()));
    assert!(!methods(&github_seen).contains(&"tools/call".to_string()));

    let unknown = upstreams
        .call("call-2", "slack__delete_channel", json!({}))
        .await;
    assert_eq!(
        (unknown.content.as_str(), unknown.is_error),
        ("unknown tool: slack__delete_channel", true)
    );
    let wrong = upstreams
        .call("call-3", "slack__post_message", json!("hello"))
        .await;
    assert_eq!(
        wrong.content,
        "the arguments of slack__post_message must be an object"
    );
}

#[tokio::test]
async fn a_tool_whose_name_no_model_endpoint_takes_is_left_out_and_said() {
    let long = "x".repeat(60);
    let (client, _) = serve(
        "files",
        vec![
            tool("read", ""),
            tool("fs.write", ""),
            tool(&long, ""),
            tool("read", ""),
        ],
        echo,
    )
    .await;
    let upstreams = Upstreams::new(vec![client]);

    assert_eq!(upstreams.entries().len(), 1);
    assert_eq!(upstreams.entries()[0].name, "files__read");
    assert_eq!(
        upstreams.notes(),
        [
            "the tool fs.write of files is left out: a model endpoint accepts only letters, \
             digits, _ and - in a name"
                .to_string(),
            format!(
                "the tool {long} of files is left out: the name is over 64 characters with \
                 the upstream's name"
            ),
            "the tool read of files is left out: the server lists the name twice".to_string(),
        ]
    );
}

#[test]
fn an_upstream_name_cannot_hold_the_separator() {
    for good in ["github", "docs-v2", "my_server", "A1"] {
        assert!(is_upstream_name(good), "{good}");
    }
    for bad in ["", "my__server", "git hub", "docs.v2", "a/b"] {
        assert!(!is_upstream_name(bad), "{bad}");
    }
}

#[tokio::test]
async fn a_server_that_gives_no_answer_is_a_failed_call_not_a_failed_session() {
    let (client, _) = serve("gone", vec![tool("work", "")], |_, _| Answer::Close).await;
    let upstreams = Upstreams::new(vec![client]);
    let result = upstreams.call("call-1", "gone__work", json!({})).await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "the MCP server gone gave no result: MCP server error: the server closed the connection"
    );
}

#[tokio::test]
async fn a_long_result_is_cut_like_the_output_of_any_tool() {
    let (client, _) = serve("big", vec![tool("dump", "")], |_, _| {
        Answer::Result(text(&"x".repeat(200_000)))
    })
    .await;
    let upstreams = Upstreams::new(vec![client]);
    let result = upstreams.call("call-1", "big__dump", json!({})).await;
    assert!(result.content.len() < 70_000);
    assert!(
        result
            .content
            .ends_with("[output cut: 65536 of 200000 bytes shown]"),
        "{}",
        &result.content[result.content.len() - 60..]
    );
}

// ---- regular mode ----

#[tokio::test]
async fn regular_mode_shows_every_definition_and_runs_a_call_as_it_is() {
    let (upstreams, _, _) = two_upstreams().await;
    let regular = Regular::new(upstreams);

    let tools = regular.visible_tools(&ctx()).await.expect("lists");
    assert_eq!(tools.len(), 5);
    assert_eq!(tools[2].name, "github__merge_pull_request");
    assert_eq!(tools[2].description, "Merges a pull request.");
    assert_eq!(tools[2].input_schema["properties"]["id"]["type"], "integer");

    let asked = call("github__read_issue", json!({"id": 7}));
    assert_eq!(regular.effective(&asked), None);
    let result = regular.call(&asked, &ctx()).await.expect("runs");
    assert_eq!(result.content, r#"read_issue got {"id":7}"#);
}

// ---- deferred mode ----

#[tokio::test]
async fn deferred_mode_shows_two_tools_and_the_names_of_all() {
    let (upstreams, _, _) = two_upstreams().await;
    let deferred = Deferred::new(upstreams.clone());

    let tools = deferred.visible_tools(&ctx()).await.expect("lists");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, [FIND_TOOLS, CALL_TOOL]);
    assert!(
        tools[0].description.ends_with(
            "The tools, by service:\n\
             github__read_issue, github__create_issue, github__merge_pull_request\n\
             slack__post_message, slack__read_channel"
        ),
        "{}",
        tools[0].description
    );
    // No schema of an upstream tool is shown.
    let shown = format!("{tools:?}");
    assert!(!shown.contains("Merges a pull request"));

    // The two definitions are smaller than the five they stand for.
    let size = |tools: &[milyan::engine::ToolDef]| {
        tools
            .iter()
            .map(|tool| tool.description.len() + tool.input_schema.to_string().len())
            .sum::<usize>()
    };
    let regular = Regular::new(upstreams)
        .visible_tools(&ctx())
        .await
        .expect("lists");
    assert!(size(&tools) > 0 && size(&regular) > 0);

    // Without upstream tools there is nothing to find.
    let (empty, _) = serve("empty", vec![], echo).await;
    let none = Deferred::new(Arc::new(Upstreams::new(vec![empty])));
    assert!(none.visible_tools(&ctx()).await.expect("lists").is_empty());
}

async fn found(deferred: &Deferred, input: Value) -> Vec<String> {
    let result = deferred
        .call(&call(FIND_TOOLS, input), &ctx())
        .await
        .expect("runs");
    assert!(!result.is_error, "{}", result.content);
    let definitions: Vec<Value> = serde_json::from_str(&result.content).expect("JSON");
    for definition in &definitions {
        assert!(definition["description"].is_string());
        assert_eq!(definition["inputSchema"]["type"], "object");
    }
    definitions
        .iter()
        .map(|definition| definition["name"].as_str().expect("name").to_string())
        .collect()
}

#[tokio::test]
async fn deferred_mode_finds_tools_by_need_and_by_name() {
    let (upstreams, _, _) = two_upstreams().await;
    let deferred = Deferred::new(upstreams);

    // By what the tool does. A word of the name counts more than a word of
    // the description.
    assert_eq!(
        found(&deferred, json!({"query": "merge the pull request"})).await,
        ["github__merge_pull_request"]
    );
    assert_eq!(
        found(&deferred, json!({"query": "issue"})).await,
        ["github__read_issue", "github__create_issue"]
    );
    assert_eq!(
        found(&deferred, json!({"query": "post to a channel"})).await,
        ["slack__post_message", "slack__read_channel"]
    );
    // By name, full or as the server has it; a named tool comes first.
    assert_eq!(
        found(
            &deferred,
            json!({"query": "slack__read_channel, github__read_issue"})
        )
        .await[..2],
        ["github__read_issue", "slack__read_channel"]
    );
    assert_eq!(
        found(&deferred, json!({"query": "read_channel"})).await[0],
        "slack__read_channel"
    );
    // No more than asked for.
    assert_eq!(
        found(&deferred, json!({"query": "read", "limit": 1})).await,
        ["github__read_issue"]
    );

    let nothing = deferred
        .call(&call(FIND_TOOLS, json!({"query": "kubernetes"})), &ctx())
        .await
        .expect("runs");
    assert!(
        nothing
            .content
            .starts_with(r#"No tool matches "kubernetes"."#)
    );
    let wrong = deferred
        .call(&call(FIND_TOOLS, json!({})), &ctx())
        .await
        .expect("runs");
    assert_eq!(
        (wrong.content.as_str(), wrong.is_error),
        ("missing string argument: query", true)
    );
}

#[tokio::test]
async fn deferred_mode_runs_a_tool_by_name_and_the_checks_see_that_tool() {
    let (upstreams, _, slack_seen) = two_upstreams().await;
    let deferred = Deferred::new(upstreams);

    let asked = call(
        CALL_TOOL,
        json!({"name": "slack__post_message", "arguments": {"id": 9}}),
    );
    // What the checks judge: the tool that runs, with its own arguments.
    assert_eq!(
        deferred.effective(&asked),
        Some(call("slack__post_message", json!({"id": 9})))
    );
    let result = deferred.call(&asked, &ctx()).await.expect("runs");
    assert_eq!(result.content, r#"post_message got {"id":9}"#);
    let sent = slack_seen.lock().expect("lock").last().expect("a call")["params"].clone();
    assert_eq!(
        sent,
        json!({"name": "post_message", "arguments": {"id": 9}})
    );

    // Finding tools is its own tool.
    assert_eq!(
        deferred.effective(&call(FIND_TOOLS, json!({"query": "x"}))),
        None
    );
    // Without arguments the tool gets none.
    assert_eq!(
        deferred.effective(&call(CALL_TOOL, json!({"name": "slack__read_channel"}))),
        Some(call("slack__read_channel", json!({})))
    );

    let unknown = deferred
        .call(&call(CALL_TOOL, json!({"name": "post_message"})), &ctx())
        .await
        .expect("runs");
    assert!(unknown.is_error);
    assert_eq!(
        unknown.content,
        "unknown tool: post_message. Find the tool's full name with mcp_find_tools."
    );
    let nameless = deferred
        .call(&call(CALL_TOOL, json!({})), &ctx())
        .await
        .expect("runs");
    assert_eq!(nameless.content, "missing string argument: name");
}

// ---- FlowCortex mode ----

#[tokio::test]
async fn flowcortex_mode_shows_the_gateways_tools_and_names_the_tool_behind_a_call() {
    let (gateway, seen) = serve(
        "flowcortex",
        vec![
            tool("find_tools", "Ranks tools for a goal."),
            tool("call_tool", "Runs one tool."),
            tool("fetch_result", "Returns more of a result."),
        ],
        echo,
    )
    .await;
    let mode = FlowCortex::new(Arc::new(Upstreams::new(vec![gateway])));

    let names: Vec<String> = mode
        .visible_tools(&ctx())
        .await
        .expect("lists")
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(
        names,
        [
            "flowcortex__find_tools",
            "flowcortex__call_tool",
            "flowcortex__fetch_result"
        ]
    );

    let asked = call(
        "flowcortex__call_tool",
        json!({"server": "github", "name": "merge_pull_request", "arguments": {"number": 42}}),
    );
    assert_eq!(
        mode.effective(&asked),
        Some(call("github__merge_pull_request", json!({"number": 42})))
    );
    // The gateway gets the call as the model made it.
    mode.call(&asked, &ctx()).await.expect("runs");
    let sent = seen.lock().expect("lock").last().expect("a call")["params"].clone();
    assert_eq!(sent["name"], "call_tool");
    assert_eq!(sent["arguments"]["server"], "github");

    // The other two tools are what they look like.
    assert_eq!(
        mode.effective(&call("flowcortex__find_tools", json!({"goal": "merge"}))),
        None
    );
}

// ---- scripts ----

/// Runs a script whose tools are: `echo` returns its arguments, `fail`
/// fails, `big` returns a megabyte. Returns how it ended and the calls it
/// made.
fn run_script(script: &str, limits: Limits) -> (Ended, Vec<(String, Value)>) {
    let (requests, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let script = script.to_string();
    let running = std::thread::spawn(move || script::run(&script, requests, limits));
    let mut calls = Vec::new();
    while let Some(request) = incoming.blocking_recv() {
        let answer = match request.name.as_str() {
            "echo" => (request.arguments.to_string(), false),
            "big" => ("x".repeat(1_000_000), false),
            _ => (format!("{} is not there", request.name), true),
        };
        calls.push((request.name, request.arguments));
        let _ = request.reply.send(answer);
    }
    (running.join().expect("the script's thread ends"), calls)
}

fn output(script: &str) -> String {
    let (ended, _) = run_script(script, Limits::default());
    assert_eq!(ended.error, None, "{}", ended.output);
    ended.output
}

fn error(script: &str, limits: Limits) -> String {
    run_script(script, limits)
        .0
        .error
        .expect("the script fails")
}

#[test]
fn a_script_gives_back_what_it_prints_and_what_it_returns() {
    assert_eq!(output("return 6 * 7;"), "42");
    assert_eq!(output(r#"return "plain text";"#), "plain text");
    assert_eq!(
        output(r#"return {a: [1, 2], b: null};"#),
        r#"{"a":[1,2],"b":null}"#
    );
    assert_eq!(
        output(r#"console.log("found", 3, {id: 7}); console.error("careful"); return "done";"#),
        "found 3 {\"id\":7}\ncareful\ndone"
    );
    assert_eq!(output("const unused = 1;"), "");
    // `await` is allowed, for a model that writes it by habit.
    assert_eq!(
        output(r#"const text = await tool("echo", {n: 1}); return text;"#),
        r#"{"n":1}"#
    );
}

#[test]
fn a_script_calls_tools_and_works_with_their_results() {
    let (ended, calls) = run_script(
        r#"
        const ids = [3, 1, 2];
        const seen = ids.map((id) => JSON.parse(tool("echo", {id})).id);
        const big = tool("big");
        return {seen: seen.sort(), size: big.length};
        "#,
        Limits::default(),
    );
    assert_eq!(ended.error, None);
    // A megabyte came from a tool; ten characters about it leave the script.
    assert_eq!(ended.output, r#"{"seen":[1,2,3],"size":1000000}"#);
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0], ("echo".to_string(), json!({"id": 3})));
    // No arguments are an empty object.
    assert_eq!(calls[3], ("big".to_string(), json!({})));
}

#[test]
fn a_failed_tool_throws_and_the_script_may_catch_it() {
    assert_eq!(
        output(
            r#"
            try { tool("fail", {}); } catch (problem) { console.log("caught:", problem.message); }
            return "went on";
            "#
        ),
        "caught: fail is not there\nwent on"
    );
    // Not caught: the script ends, and what it printed before is kept.
    let (ended, _) = run_script(
        r#"console.log("step 1"); tool("fail"); console.log("never");"#,
        Limits::default(),
    );
    assert_eq!(ended.output, "step 1");
    let why = ended.error.expect("fails");
    assert!(why.starts_with("fail is not there"), "{why}");
}

#[test]
fn a_script_has_the_language_and_nothing_else() {
    for missing in [
        "require",
        "process",
        "fetch",
        "XMLHttpRequest",
        "Deno",
        "std",
        "os",
    ] {
        assert_eq!(
            output(&format!("return typeof {missing};")),
            "undefined",
            "{missing}"
        );
    }
    let why = error(r#"const fs = require("fs");"#, Limits::default());
    assert!(why.contains("require is not defined"), "{why}");
    let why = error("return 1 +;", Limits::default());
    assert!(why.to_lowercase().contains("unexpected"), "{why}");
    let why = error(r#"throw "just text";"#, Limits::default());
    assert_eq!(why, "just text");
}

#[test]
fn a_script_that_does_not_end_is_stopped() {
    let limits = Limits {
        time: Duration::from_secs(1),
        ..Limits::default()
    };
    let started = std::time::Instant::now();
    assert_eq!(
        error("while (true) {}", limits),
        "the script was stopped after its 1 s"
    );
    // It cannot hide from the limit by catching the stop.
    assert_eq!(
        error(
            "while (true) { try { while (true) {} } catch (ignored) {} }",
            limits
        ),
        "the script was stopped after its 1 s"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_script_cannot_take_all_memory_or_all_stack() {
    let limits = Limits {
        memory_bytes: 16 * 1024 * 1024,
        ..Limits::default()
    };
    let why = error(
        r#"const kept = []; while (true) kept.push("x".repeat(1000000) + kept.length);"#,
        limits,
    );
    assert!(why.to_lowercase().contains("memory"), "{why}");
    let why = error(
        "function down(n) { return down(n + 1) + 1; } return down(0);",
        limits,
    );
    assert!(why.to_lowercase().contains("stack"), "{why}");
}

#[test]
fn a_script_makes_no_more_tool_calls_than_its_limit() {
    let limits = Limits {
        tool_calls: 3,
        ..Limits::default()
    };
    let (ended, calls) = run_script(r#"for (let n = 0; n < 10; n++) tool("echo", {n});"#, limits);
    assert_eq!(calls.len(), 3);
    let why = ended.error.expect("fails");
    assert!(
        why.starts_with("a script may make 3 tool calls and this one made more"),
        "{why}"
    );
}

#[test]
fn a_script_ends_when_nobody_takes_its_calls_any_more() {
    let (requests, incoming) = tokio::sync::mpsc::unbounded_channel();
    drop(incoming);
    let ended = script::run(
        r#"try { tool("echo"); } catch (ignored) {} while (true) {}"#,
        requests,
        Limits::default(),
    );
    assert!(ended.error.is_some());
}

// ---- code mode ----

/// Stands for the session: answers the calls of a script and keeps them.
#[derive(Default)]
struct Calls {
    made: Mutex<Vec<ToolCall>>,
    /// The session ends when a script calls this tool.
    ends_at: Option<&'static str>,
}

#[async_trait::async_trait]
impl NestedCalls for Calls {
    async fn run(&self, call: ToolCall) -> Option<ToolResult> {
        self.made.lock().expect("lock").push(call.clone());
        if self.ends_at == Some(call.name.as_str()) {
            return None;
        }
        Some(ToolResult {
            call_id: call.id,
            content: format!("{} ran with {}", call.name, call.input),
            is_error: call.name == "refused",
        })
    }
}

async fn code_mode() -> CodeMode {
    let (upstreams, _, _) = two_upstreams().await;
    CodeMode::new(upstreams)
}

#[tokio::test(flavor = "multi_thread")]
async fn code_mode_shows_the_tool_that_finds_and_the_tool_that_runs_a_script() {
    let mode = code_mode().await;
    let tools = mode.visible_tools(&ctx()).await.expect("lists");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, [FIND_TOOLS, RUN_SCRIPT]);
    assert!(
        tools[0]
            .description
            .contains("Run a tool you found with mcp_run_script.")
    );
    assert!(
        tools[0]
            .description
            .contains("slack__post_message, slack__read_channel")
    );
    assert!(tools[1].description.contains("tool(name, args)"));

    // Finding tools works as in deferred mode.
    let found = mode
        .call(&call(FIND_TOOLS, json!({"query": "merge"})), &ctx())
        .await
        .expect("runs");
    assert!(found.content.contains("github__merge_pull_request"));
}

#[tokio::test(flavor = "multi_thread")]
async fn code_mode_gives_each_call_of_a_script_to_the_session() {
    let mode = code_mode().await;
    let session = Calls::default();
    let script = r#"
        const first = tool("github__read_issue", {id: 1});
        const second = tool("shell", {command: "wc -l notes.txt"});
        try { tool("refused", {}); } catch (problem) { console.log("no:", problem.message); }
        return first.length + second.length;
    "#;
    let result = mode
        .call_with(
            &call(RUN_SCRIPT, json!({"script": script})),
            &ctx(),
            &session,
        )
        .await
        .expect("runs");

    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.call_id, "call-1");
    assert_eq!(result.content, "no: refused ran with {}\n80");
    // The session saw every call, each under an id of its own.
    let made = session.made.lock().expect("lock");
    let seen: Vec<(&str, &str)> = made
        .iter()
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("call-1.1", "github__read_issue"),
            ("call-1.2", "shell"),
            ("call-1.3", "refused")
        ]
    );
    assert_eq!(made[1].input, json!({"command": "wc -l notes.txt"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn code_mode_stops_a_script_when_the_session_ends() {
    let mode = code_mode().await;
    let session = Calls {
        ends_at: Some("slack__post_message"),
        ..Calls::default()
    };
    // The script tries to go on after the call that ended the session.
    let script = r#"
        tool("github__read_issue", {id: 1});
        try { tool("slack__post_message", {id: 2}); } catch (ignored) {}
        try { tool("github__create_issue", {id: 3}); } catch (ignored) {}
        while (true) {}
    "#;
    let result = mode
        .call_with(
            &call(RUN_SCRIPT, json!({"script": script})),
            &ctx(),
            &session,
        )
        .await
        .expect("runs");

    assert!(result.is_error);
    let made = session.made.lock().expect("lock");
    let names: Vec<&str> = made.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(names, ["github__read_issue", "slack__post_message"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn code_mode_reports_a_failed_script_and_refuses_a_script_in_a_script() {
    let mode = code_mode().await;
    let session = Calls::default();
    let run = |script: &'static str| {
        let mode = &mode;
        let session = &session;
        async move {
            mode.call_with(
                &call(RUN_SCRIPT, json!({"script": script})),
                &ctx(),
                session,
            )
            .await
            .expect("runs")
        }
    };

    let failed = run(r#"console.log("got this far"); undefinedFunction();"#).await;
    assert!(failed.is_error);
    assert!(
        failed
            .content
            .starts_with("got this far\nThe script failed: undefinedFunction is not defined"),
        "{}",
        failed.content
    );

    let nothing = run("const quiet = 1;").await;
    assert_eq!(
        (nothing.content.as_str(), nothing.is_error),
        ("(the script printed and returned nothing)", false)
    );

    let inside = run(r#"return tool("mcp_run_script", {script: "return 1"});"#).await;
    assert!(inside.is_error);
    assert!(
        inside
            .content
            .contains("a script cannot run another script"),
        "{}",
        inside.content
    );
    assert!(session.made.lock().expect("lock").is_empty());

    let wrong = mode
        .call_with(&call(RUN_SCRIPT, json!({})), &ctx(), &session)
        .await
        .expect("runs");
    assert_eq!(wrong.content, "missing string argument: script");
    // Without a session to check its calls, a script does not run.
    assert!(
        mode.call(&call(RUN_SCRIPT, json!({"script": "return 1"})), &ctx())
            .await
            .is_err()
    );
}

// ---- a script in a process of its own ----

/// The built `milyan` program, which runs one script when asked to.
const MILYAN: &str = env!("CARGO_BIN_EXE_milyan");

async fn code_mode_in_child() -> CodeMode {
    let (upstreams, _, _) = two_upstreams().await;
    CodeMode::new(upstreams).in_child_process(MILYAN)
}

async fn run_in_child(mode: &CodeMode, session: &Calls, script: &str) -> ToolResult {
    mode.call_with(
        &call(RUN_SCRIPT, json!({"script": script})),
        &ctx(),
        session,
    )
    .await
    .expect("runs")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_in_a_child_process_works_like_one_inside() {
    // This test process has an environment. The runner refuses to run
    // with one (see the test below), so a script that runs here proves
    // that the child was started with none.
    assert!(std::env::var_os("PATH").is_some());
    let mode = code_mode_in_child().await;
    let session = Calls::default();
    let script = r#"
        const first = tool("github__read_issue", {id: 1});
        const second = tool("shell", {command: "wc -l notes.txt"});
        try { tool("refused", {}); } catch (problem) { console.log("no:", problem.message); }
        return first.length + second.length;
    "#;

    let result = run_in_child(&mode, &session, script).await;

    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content, "no: refused ran with {}\n80");
    let made = session.made.lock().expect("lock");
    let seen: Vec<(&str, &str)> = made
        .iter()
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("call-1.1", "github__read_issue"),
            ("call-1.2", "shell"),
            ("call-1.3", "refused")
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_in_a_child_process_reports_its_failures() {
    let mode = code_mode_in_child().await;
    let session = Calls::default();

    let failed = run_in_child(
        &mode,
        &session,
        r#"console.log("got this far"); undefinedFunction();"#,
    )
    .await;
    assert!(failed.is_error);
    assert!(
        failed
            .content
            .starts_with("got this far\nThe script failed: undefinedFunction is not defined"),
        "{}",
        failed.content
    );

    let nothing = run_in_child(&mode, &session, "const quiet = 1;").await;
    assert_eq!(nothing.content, "(the script printed and returned nothing)");

    let inside = run_in_child(
        &mode,
        &session,
        r#"return tool("mcp_run_script", {script: "return 1"});"#,
    )
    .await;
    assert!(
        inside
            .content
            .contains("a script cannot run another script")
    );
    assert!(session.made.lock().expect("lock").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_in_a_child_process_is_stopped_at_its_limits() {
    let (upstreams, _, _) = two_upstreams().await;
    let mode = CodeMode::new(upstreams)
        .in_child_process(MILYAN)
        .with_limits(Limits {
            time: Duration::from_secs(1),
            memory_bytes: 16 * 1024 * 1024,
            tool_calls: 2,
        });
    let session = Calls::default();
    let started = std::time::Instant::now();

    let endless = run_in_child(&mode, &session, "while (true) {}").await;
    assert_eq!(
        endless.content,
        "The script failed: the script was stopped after its 1 s"
    );
    let greedy = run_in_child(
        &mode,
        &session,
        r#"const kept = []; while (true) kept.push("x".repeat(1000000) + kept.length);"#,
    )
    .await;
    assert!(
        greedy.content.to_lowercase().contains("memory"),
        "{}",
        greedy.content
    );
    let busy = run_in_child(
        &mode,
        &session,
        r#"for (let n = 0; n < 10; n++) tool("github__read_issue", {n});"#,
    )
    .await;
    assert!(
        busy.content.contains("a script may make 2 tool calls"),
        "{}",
        busy.content
    );
    assert_eq!(session.made.lock().expect("lock").len(), 2);
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_in_a_child_process_ends_when_the_session_ends() {
    let mode = code_mode_in_child().await;
    let session = Calls {
        ends_at: Some("slack__post_message"),
        ..Calls::default()
    };
    // The script tries to go on after the call that ended the session.
    let script = r#"
        tool("github__read_issue", {id: 1});
        try { tool("slack__post_message", {id: 2}); } catch (ignored) {}
        try { tool("github__create_issue", {id: 3}); } catch (ignored) {}
        while (true) {}
    "#;
    let started = std::time::Instant::now();

    let result = run_in_child(&mode, &session, script).await;

    assert!(result.is_error);
    let made = session.made.lock().expect("lock");
    let names: Vec<&str> = made.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(names, ["github__read_issue", "slack__post_message"]);
    // Not after its 300 s: at once, or killed two seconds later.
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_is_no_script_runner_is_a_failed_script() {
    let session = Calls::default();
    let with = |exe: &'static str| async move {
        let (upstreams, _, _) = two_upstreams().await;
        CodeMode::new(upstreams).in_child_process(exe)
    };

    // It ends without a word.
    let silent = run_in_child(&with("/usr/bin/false").await, &session, "return 1;").await;
    assert!(silent.is_error);
    assert!(
        silent
            .content
            .starts_with("The script failed: the script's process ended without a result (exit"),
        "{}",
        silent.content
    );
    // It says something else.
    let other = run_in_child(&with("/bin/echo").await, &session, "return 1;").await;
    assert_eq!(
        other.content,
        "The script failed: the script's process wrote something that is not a message"
    );
    // It is not there.
    let missing = run_in_child(&with("/no/such/program").await, &session, "return 1;").await;
    assert!(
        missing
            .content
            .starts_with("The script failed: the script's process did not start:"),
        "{}",
        missing.content
    );
}

#[test]
fn the_script_runner_does_not_run_with_an_environment() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let run = |with_secret: bool| {
        let mut command = Command::new(MILYAN);
        command
            .arg(script::RUNNER_COMMAND)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if with_secret {
            command.env("API_KEY", "a secret");
        }
        let mut child = command.spawn().expect("starts");
        let start = json!({
            "script": "return 6 * 7;",
            "memoryBytes": 16_000_000,
            "timeMs": 5000,
            "toolCalls": 1
        });
        writeln!(child.stdin.take().expect("stdin"), "{start}").expect("writes");
        let output = child.wait_with_output().expect("ends");
        String::from_utf8(output.stdout).expect("text")
    };

    assert_eq!(
        run(false),
        "{\"ended\":{\"output\":\"42\",\"error\":null}}\n"
    );
    let refused = run(true);
    assert!(
        refused.contains("the script runner was started with an environment and did not run"),
        "{refused}"
    );
    assert!(!refused.contains("42"));
}
