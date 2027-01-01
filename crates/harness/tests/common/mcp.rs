//! A small MCP server that runs inside the test, over an in-memory pipe.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use milyan::mcp::client::McpClient;

/// What the server does with one `tools/call`.
pub enum Answer {
    Result(Value),
    /// A JSON-RPC error with this message.
    Refuse(&'static str),
    /// No answer at all.
    Silent,
    /// The server goes away.
    Close,
    /// A log line, a notification and a `ping` request first, then the
    /// result.
    Noisy(Value),
}

/// Every message the server received, in order.
pub type Seen = Arc<Mutex<Vec<Value>>>;

/// A tool definition with one integer argument.
pub fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}},
    })
}

/// A tool the server declares as acting each time it runs.
pub fn acting_tool(name: &str, description: &str) -> Value {
    let mut tool = tool(name, description);
    tool["annotations"] = json!({"readOnlyHint": false, "idempotentHint": false});
    tool
}

/// A tool the server declares read-only.
pub fn reading_tool(name: &str, description: &str) -> Value {
    let mut tool = tool(name, description);
    tool["annotations"] = json!({"readOnlyHint": true});
    tool
}

/// A failed result with one block of text.
pub fn failure(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// A successful result with one block of text.
pub fn text(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

/// Starts a server with `tools` and a client connected to it. The server
/// lists its tools two a page.
pub async fn serve(
    name: &str,
    tools: Vec<Value>,
    answer: impl Fn(&str, &Value) -> Answer + Send + 'static,
) -> (McpClient, Seen) {
    let seen = Seen::default();
    let (ours, theirs) = tokio::io::duplex(1 << 20);
    let (client_reader, client_writer) = tokio::io::split(ours);
    let (server_reader, mut server_writer) = tokio::io::split(theirs);
    let record = seen.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).expect("the client sends JSON");
            record.lock().expect("lock").push(message.clone());
            let id = message["id"].clone();
            let mut out = Vec::new();
            match message["method"].as_str() {
                Some("initialize") => out.push(json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake", "version": "1"},
                }})),
                Some("tools/list") => {
                    let start: usize = message["params"]["cursor"]
                        .as_str()
                        .map_or(0, |cursor| cursor.parse().expect("our cursor"));
                    let end = (start + 2).min(tools.len());
                    let mut result = json!({"tools": tools[start..end]});
                    if end < tools.len() {
                        result["nextCursor"] = json!(end.to_string());
                    }
                    out.push(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                }
                Some("tools/call") => {
                    let params = &message["params"];
                    let called = params["name"].as_str().unwrap_or_default();
                    match answer(called, &params["arguments"]) {
                        Answer::Result(result) => {
                            out.push(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                        }
                        Answer::Refuse(why) => out.push(json!({"jsonrpc": "2.0", "id": id,
                            "error": {"code": -32602, "message": why}})),
                        Answer::Silent => {}
                        Answer::Close => return,
                        Answer::Noisy(result) => {
                            server_writer
                                .write_all(b"starting the work, this is not JSON\n")
                                .await
                                .expect("writes");
                            out.push(json!({"jsonrpc": "2.0", "method": "notifications/progress",
                                "params": {"progress": 1}}));
                            out.push(json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}));
                            out.push(json!({"jsonrpc": "2.0", "id": "srv-2",
                                "method": "sampling/createMessage", "params": {}}));
                            out.push(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                        }
                    }
                }
                _ => {}
            }
            for message in out {
                let line = format!("{message}\n");
                if server_writer.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    });
    let client = McpClient::over(name, client_reader, client_writer)
        .await
        .expect("connects");
    (client, seen)
}
