//! The local sandbox, the four built-in tools on top of it, and the router.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tempfile::TempDir;

use common::ctx;
use milyan::Error;
use milyan::engine::{CallContext, SessionId, TenantId, ToolCall, ToolDef, ToolResult};
use milyan::sandbox::local::{LocalDriver, TIMEOUT_EXIT_CODE};
use milyan::sandbox::{ExecRequest, Sandbox, SandboxDriver, SandboxSpec};
use milyan::tools::ToolSource;
use milyan::tools::builtin::{BuiltinTools, MAX_OUTPUT_BYTES};
use milyan::tools::router::ToolRouter;

async fn sandbox_in(dir: &Path) -> Arc<dyn Sandbox> {
    let spec = SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        image: "none".into(),
    };
    Arc::from(LocalDriver::new(dir).create(&spec).await.expect("creates"))
}

fn exec(argv: &[&str], timeout: Option<Duration>) -> ExecRequest {
    ExecRequest {
        argv: argv.iter().map(|part| part.to_string()).collect(),
        cwd: None,
        env: vec![],
        timeout,
    }
}

async fn tool(tools: &BuiltinTools, name: &str, input: Value) -> ToolResult {
    let call = ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input,
    };
    tools.call(&call, &ctx()).await.expect("source works")
}

// --- local sandbox ---

#[tokio::test]
async fn exec_runs_in_the_workspace_and_reports_the_exit_code() {
    let dir = TempDir::new().expect("temp dir");
    let sandbox = sandbox_in(dir.path()).await;
    let output = sandbox
        .exec(exec(&["sh", "-c", "pwd; echo oops >&2; exit 3"], None))
        .await
        .expect("runs");
    let workspace = dir.path().canonicalize().expect("real path");
    assert_eq!(output.stdout.trim(), workspace.to_str().expect("utf-8"));
    assert_eq!(output.stderr.trim(), "oops");
    assert_eq!(output.exit_code, 3);
}

#[tokio::test]
async fn exec_gets_only_the_listed_environment() {
    // Cargo sets CARGO_MANIFEST_DIR for the test process. A command in the
    // sandbox must not inherit it, or any other variable outside the list.
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
    let dir = TempDir::new().expect("temp dir");
    let sandbox = sandbox_in(dir.path()).await;
    let mut request = exec(&["env"], None);
    request.env = vec![("GREETING".into(), "hello".into())];
    let output = sandbox.exec(request).await.expect("runs");
    assert!(!output.stdout.contains("CARGO"));
    assert!(output.stdout.contains("PATH="));
    assert!(output.stdout.contains("GREETING=hello"));
}

#[tokio::test]
async fn exec_past_its_timeout_is_stopped() {
    let dir = TempDir::new().expect("temp dir");
    let sandbox = sandbox_in(dir.path()).await;
    let output = sandbox
        .exec(exec(&["sleep", "30"], Some(Duration::from_millis(200))))
        .await
        .expect("returns");
    assert_eq!(output.exit_code, TIMEOUT_EXIT_CODE);
    assert_eq!(output.stderr, "timed out after 0 s");
}

#[tokio::test]
async fn a_command_that_is_ended_goes_with_what_it_started() {
    let dir = TempDir::new().expect("temp dir");
    let sandbox = sandbox_in(dir.path()).await;
    let script = |name: &str| format!("(sleep 1; touch {name}) & wait");

    // Ended at its own time limit.
    let limit = Some(Duration::from_millis(200));
    sandbox
        .exec(exec(&["sh", "-c", &script("timed-out")], limit))
        .await
        .expect("returns");
    // Dropped, as at the time limit of the session.
    let command = script("dropped");
    let asked = sandbox.exec(exec(&["sh", "-c", &command], None));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), asked)
            .await
            .is_err()
    );
    sandbox.stop_commands().await.expect("stops");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!dir.path().join("timed-out").exists());
    assert!(!dir.path().join("dropped").exists());
}

#[tokio::test]
async fn files_are_written_and_read_inside_the_workspace_only() {
    let dir = TempDir::new().expect("temp dir");
    let sandbox = sandbox_in(dir.path()).await;
    sandbox
        .write_file(Path::new("src/deep/a.txt"), b"hello")
        .await
        .expect("writes, creating the folders");
    assert_eq!(
        sandbox.read_file(Path::new("src/deep/a.txt")).await,
        Ok(b"hello".to_vec())
    );
    for outside in ["../escape.txt", "src/../../escape.txt", "/etc/hosts"] {
        assert_eq!(
            sandbox.read_file(Path::new(outside)).await,
            Err(Error::Sandbox(format!(
                "{outside} is outside the workspace"
            )))
        );
        assert!(sandbox.write_file(Path::new(outside), b"x").await.is_err());
    }
}

#[tokio::test]
async fn driver_refuses_a_workspace_that_does_not_exist() {
    let spec = SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        image: "none".into(),
    };
    let error = LocalDriver::new("/no/such/dir").create(&spec).await.err();
    assert!(matches!(error, Some(Error::Sandbox(message)) if message.contains("/no/such/dir")));
}

// --- built-in tools ---

#[tokio::test]
async fn builtin_tools_list_four_definitions() {
    let dir = TempDir::new().expect("temp dir");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);
    let defs = tools.visible_tools(&ctx()).await.expect("lists");
    let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
    assert_eq!(names, ["read", "search", "edit", "shell"]);
    assert_eq!(
        defs[2].input_schema["required"],
        json!(["path", "old_text", "new_text"])
    );
}

#[tokio::test]
async fn edit_creates_then_changes_and_read_shows_the_result() {
    let dir = TempDir::new().expect("temp dir");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);

    let created = tool(
        &tools,
        "edit",
        json!({"path": "notes.txt", "old_text": "", "new_text": "one\ntwo\n"}),
    )
    .await;
    assert_eq!(
        (created.content.as_str(), created.is_error),
        ("created notes.txt", false)
    );

    let edited = tool(
        &tools,
        "edit",
        json!({"path": "notes.txt", "old_text": "two", "new_text": "2"}),
    )
    .await;
    assert_eq!(
        (edited.content.as_str(), edited.is_error),
        ("edited notes.txt", false)
    );

    let read = tool(&tools, "read", json!({"path": "notes.txt"})).await;
    assert_eq!((read.content.as_str(), read.is_error), ("one\n2\n", false));
    assert_eq!(read.call_id, "call-1");
}

#[tokio::test]
async fn edit_refuses_text_that_is_missing_or_occurs_twice() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("a.txt"), "x = 1\nx = 1\n").expect("writes");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);
    let edit = |old: &'static str| {
        let tools = &tools;
        async move {
            tool(
                tools,
                "edit",
                json!({"path": "a.txt", "old_text": old, "new_text": "y"}),
            )
            .await
        }
    };

    let missing = edit("z = 9").await;
    assert!(missing.is_error);
    assert_eq!(missing.content, "old_text does not occur in a.txt");

    let twice = edit("x = 1").await;
    assert!(twice.is_error);
    assert!(
        twice
            .content
            .starts_with("old_text occurs 2 times in a.txt")
    );

    let exists = edit("").await;
    assert!(exists.is_error);
    assert!(exists.content.starts_with("a.txt exists"));

    // Nothing above changed the file.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).expect("reads"),
        "x = 1\nx = 1\n"
    );
}

#[tokio::test]
async fn search_finds_lines_and_reports_no_matches() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("a.rs"), "fn main() {}\nfn helper() {}\n").expect("writes");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);

    let found = tool(&tools, "search", json!({"pattern": "fn h[a-z]+"})).await;
    assert!(!found.is_error);
    assert_eq!(found.content.trim(), "./a.rs:2:fn helper() {}");

    let none = tool(&tools, "search", json!({"pattern": "no_such_thing"})).await;
    assert_eq!(
        (none.content.as_str(), none.is_error),
        ("no matches", false)
    );
}

#[tokio::test]
async fn shell_shows_output_and_marks_a_failed_command() {
    let dir = TempDir::new().expect("temp dir");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);

    let ok = tool(&tools, "shell", json!({"command": "echo hi"})).await;
    assert_eq!(
        (ok.content.as_str(), ok.is_error),
        ("exit code: 0\n--- stdout ---\nhi", false)
    );

    let failed = tool(&tools, "shell", json!({"command": "echo bad >&2; exit 2"})).await;
    assert_eq!(
        (failed.content.as_str(), failed.is_error),
        ("exit code: 2\n--- stderr ---\nbad", true)
    );
}

#[tokio::test]
async fn bad_input_is_a_failed_call_the_model_can_read() {
    let dir = TempDir::new().expect("temp dir");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);

    let no_path = tool(&tools, "read", json!({})).await;
    assert_eq!(
        (no_path.content.as_str(), no_path.is_error),
        ("missing string argument: path", true)
    );

    let no_file = tool(&tools, "read", json!({"path": "nope.txt"})).await;
    assert!(no_file.is_error);
    assert!(no_file.content.contains("cannot read nope.txt"));

    let escape = tool(&tools, "read", json!({"path": "../x"})).await;
    assert!(escape.is_error);
    assert!(escape.content.contains("outside the workspace"));
}

#[tokio::test]
async fn long_output_is_cut_and_marked() {
    let dir = TempDir::new().expect("temp dir");
    let big = "é".repeat(MAX_OUTPUT_BYTES);
    std::fs::write(dir.path().join("big.txt"), &big).expect("writes");
    let tools = BuiltinTools::new(sandbox_in(dir.path()).await);

    let read = tool(&tools, "read", json!({"path": "big.txt"})).await;
    let note = format!(
        "\n[output cut: {MAX_OUTPUT_BYTES} of {} bytes shown]",
        big.len()
    );
    assert!(read.content.ends_with(&note));
    assert_eq!(read.content.len(), MAX_OUTPUT_BYTES + note.len());
}

// --- router ---

/// A source with one tool of the given name that answers with its own name.
struct OneTool(&'static str, &'static str);

#[async_trait]
impl ToolSource for OneTool {
    fn name(&self) -> &str {
        self.0
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> milyan::Result<Vec<ToolDef>> {
        Ok(vec![ToolDef {
            name: self.1.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
        }])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> milyan::Result<ToolResult> {
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: format!("answered by {}", self.0),
            is_error: false,
        })
    }
}

fn named_call(name: &str) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input: json!({}),
    }
}

#[tokio::test]
async fn router_lists_every_source_and_sends_a_call_to_its_owner() {
    let router = ToolRouter::new(vec![
        Arc::new(OneTool("first", "alpha")),
        Arc::new(OneTool("second", "beta")),
    ]);
    assert_eq!(router.source_names(), ["first", "second"]);
    let tools = router.visible_tools(&ctx()).await.expect("lists");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["alpha", "beta"]);

    let result = router
        .call(&named_call("beta"), &ctx())
        .await
        .expect("routes");
    assert_eq!(result.content, "answered by second");
}

#[tokio::test]
async fn router_refuses_two_tools_with_one_name() {
    let router = ToolRouter::new(vec![
        Arc::new(OneTool("first", "alpha")),
        Arc::new(OneTool("second", "alpha")),
    ]);
    assert_eq!(
        router.visible_tools(&ctx()).await,
        Err(Error::Tool(
            "two tools are named alpha; the second is from second".into()
        ))
    );
}

#[tokio::test]
async fn router_answers_an_unknown_tool_with_a_failed_result() {
    let router = ToolRouter::new(vec![Arc::new(OneTool("first", "alpha"))]);
    let result = router
        .call(&named_call("gamma"), &ctx())
        .await
        .expect("answers");
    assert_eq!(
        (result.content.as_str(), result.is_error),
        ("unknown tool: gamma", true)
    );
}
