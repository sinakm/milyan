//! The code index tools over a real directory, through the local sandbox.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use common::ctx;
use milyan::engine::workspace::Workspaces;
use milyan::engine::{AgentId, SessionId, TenantId, ToolCall, ToolResult};
use milyan::sandbox::local::LocalDriver;
use milyan::sandbox::worktree::GitWorktrees;
use milyan::sandbox::{Sandbox, SandboxDriver, SandboxSpec};
use milyan::tools::code::{CodeTools, MAX_PLACES, NAMES, list_script, read_listing};
use milyan::tools::router::ToolRouter;
use milyan::tools::{ToolSource, workspace_sources};

async fn sandbox_in(dir: &Path) -> Arc<dyn Sandbox> {
    let spec = SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        image: "none".into(),
    };
    Arc::from(LocalDriver::new(dir).create(&spec).await.expect("creates"))
}

fn write(dir: &TempDir, path: &str, text: &str) {
    let full = dir.path().join(path);
    std::fs::create_dir_all(full.parent().expect("has a parent")).expect("makes directory");
    std::fs::write(full, text).expect("writes");
}

fn git(dir: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(arguments)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A small project: an engine, a car that uses it, a script.
fn project() -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    write(
        &dir,
        "src/engine.rs",
        "/// Call start before anything else.\npub fn start(speed: u32) {}\n",
    );
    write(
        &dir,
        "src/car.rs",
        "use crate::engine::start;\n\npub struct Car;\n\nimpl Car {\n    pub fn drive(&self) {\n        start(3);\n    }\n}\n",
    );
    write(&dir, "tools/run.py", "def main():\n    print('start')\n");
    write(&dir, "notes.md", "start here\n");
    dir
}

async fn ask(tools: &dyn ToolSource, name: &str, input: Value) -> ToolResult {
    let call = ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input,
    };
    tools.call(&call, &ctx()).await.expect("source works")
}

async fn definition(tools: &dyn ToolSource, symbol: &str) -> String {
    let result = ask(tools, "code_definition", json!({"symbol": symbol})).await;
    assert!(!result.is_error, "{}", result.content);
    result.content
}

async fn references(tools: &dyn ToolSource, symbol: &str) -> String {
    let result = ask(tools, "code_references", json!({"symbol": symbol})).await;
    assert!(!result.is_error, "{}", result.content);
    result.content
}

#[tokio::test]
async fn the_three_tools_answer_over_a_directory() {
    let dir = project();
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    let shown: Vec<String> = tools
        .visible_tools(&ctx())
        .await
        .expect("lists")
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(shown, NAMES);

    assert_eq!(
        definition(&tools, "start").await,
        "src/engine.rs:2: [function] pub fn start(speed: u32) {}"
    );
    // The comment, the string in the script and the notes are not uses.
    assert_eq!(
        references(&tools, "start").await,
        "3 places in 2 files\n\
         src/car.rs:1: use crate::engine::start;\n\
         src/car.rs:7: start(3);\n\
         src/engine.rs:2: [definition] pub fn start(speed: u32) {}"
    );
    // An outline keeps each line's indent.
    let outline = ask(&tools, "code_outline", json!({"path": "./src/car.rs"})).await;
    assert_eq!(
        outline.content,
        "3: [class] pub struct Car;\n6: [method]     pub fn drive(&self) {"
    );
}

#[tokio::test]
async fn a_change_made_by_any_tool_is_in_the_next_answer() {
    let dir = project();
    let tools = CodeTools::new(sandbox_in(dir.path()).await);
    assert!(
        definition(&tools, "start")
            .await
            .starts_with("src/engine.rs:2")
    );

    // As a shell command of the model would change it: the index is told
    // nothing.
    write(&dir, "src/engine.rs", "pub fn begin(speed: u32) {}\n");
    write(&dir, "src/brake.rs", "pub fn stop() {}\n");
    std::fs::remove_file(dir.path().join("src/car.rs")).expect("removes");

    assert_eq!(
        definition(&tools, "begin").await,
        "src/engine.rs:1: [function] pub fn begin(speed: u32) {}"
    );
    assert_eq!(
        definition(&tools, "stop").await,
        "src/brake.rs:1: [function] pub fn stop() {}"
    );
    assert_eq!(
        definition(&tools, "start").await,
        "no definition of start in the indexed code"
    );
    assert_eq!(
        references(&tools, "start").await,
        "start does not occur in the indexed code"
    );
}

#[tokio::test]
async fn a_name_that_is_not_found_comes_with_names_that_look_like_it() {
    let dir = project();
    let tools = CodeTools::new(sandbox_in(dir.path()).await);
    assert_eq!(
        definition(&tools, "Start").await,
        "no definition of Start in the indexed code\nsimilar names: start"
    );
    assert_eq!(
        definition(&tools, "riv").await,
        "no definition of riv in the indexed code\nsimilar names: drive"
    );
}

#[tokio::test]
async fn in_a_git_repository_ignored_files_are_left_out_and_new_files_are_in() {
    let dir = project();
    write(&dir, ".gitignore", "target/\n");
    write(&dir, "target/debug/build.rs", "pub fn generated() {}\n");
    write(
        &dir,
        "node_modules/lib/index.js",
        "function vendored() {}\n",
    );
    git(dir.path(), &["init", "--quiet"]);
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "start"]);
    // Not known to git yet, and not ignored.
    write(&dir, "src/new.rs", "pub fn fresh() {}\n");
    // Tracked, and deleted since.
    std::fs::remove_file(dir.path().join("tools/run.py")).expect("removes");
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    assert!(
        definition(&tools, "generated")
            .await
            .starts_with("no definition")
    );
    assert!(
        definition(&tools, "fresh")
            .await
            .starts_with("src/new.rs:1")
    );
    assert!(
        definition(&tools, "main")
            .await
            .starts_with("no definition")
    );
    // git does not ignore node_modules unless told to.
    assert!(
        definition(&tools, "vendored")
            .await
            .starts_with("node_modules/")
    );
    // An outline is of the file asked for, ignored or not.
    let outline = ask(
        &tools,
        "code_outline",
        json!({"path": "target/debug/build.rs"}),
    )
    .await;
    assert_eq!(outline.content, "1: [function] pub fn generated() {}");
}

#[tokio::test]
async fn outside_a_repository_well_known_directories_are_skipped() {
    let dir = project();
    write(
        &dir,
        "node_modules/lib/index.js",
        "function vendored() {}\n",
    );
    write(&dir, "target/debug/build.rs", "pub fn generated() {}\n");
    write(&dir, "src/with space.rs", "pub fn spaced() {}\n");
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    assert!(
        definition(&tools, "vendored")
            .await
            .starts_with("no definition")
    );
    assert!(
        definition(&tools, "generated")
            .await
            .starts_with("no definition")
    );
    assert_eq!(
        definition(&tools, "spaced").await,
        "src/with space.rs:1: [function] pub fn spaced() {}"
    );
}

#[tokio::test]
async fn wrong_input_is_a_failed_call_the_model_can_read() {
    let dir = project();
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    let missing = ask(&tools, "code_definition", json!({})).await;
    assert!(missing.is_error);
    assert_eq!(missing.content, "missing string argument: symbol");

    let empty = ask(&tools, "code_references", json!({"symbol": "  "})).await;
    assert!(empty.is_error);

    let notes = ask(&tools, "code_outline", json!({"path": "notes.md"})).await;
    assert!(notes.is_error);
    assert!(
        notes
            .content
            .starts_with("notes.md is in no language the code index reads (rs, py, "),
        "{}",
        notes.content
    );

    let none = ask(&tools, "code_outline", json!({"path": "src/none.rs"})).await;
    assert!(none.is_error, "{}", none.content);

    let nothing = ask(&tools, "code_outline", json!({"path": "tools/run.py"})).await;
    assert!(!nothing.is_error);
    assert_eq!(nothing.content, "1: [function] def main():");
}

#[tokio::test]
async fn a_long_answer_is_cut_and_says_how_much_is_left() {
    let dir = TempDir::new().expect("temp dir");
    let calls = "    shared();\n".repeat(MAX_PLACES + 7);
    write(&dir, "src/many.rs", &format!("fn caller() {{\n{calls}}}\n"));
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    let answer = references(&tools, "shared").await;
    let lines: Vec<&str> = answer.lines().collect();
    assert_eq!(lines[0], format!("{} places in 1 file", MAX_PLACES + 7));
    assert_eq!(lines.len(), MAX_PLACES + 2);
    assert_eq!(lines[MAX_PLACES + 1], "[7 more not shown]");
}

#[tokio::test]
async fn a_file_above_the_size_limit_is_left_out_and_the_answer_says_so() {
    let dir = project();
    let filler = "// filler line that only takes room in the file\n".repeat(12_000);
    write(
        &dir,
        "src/huge.rs",
        &format!("{filler}pub fn buried() {{}}\n"),
    );
    let tools = CodeTools::new(sandbox_in(dir.path()).await);

    assert_eq!(
        definition(&tools, "buried").await,
        "no definition of buried in the indexed code\n\
         [index of 3 files: 1 file above 512 KiB left out; search covers the rest]"
    );
}

#[test]
fn the_list_command_names_every_language_and_its_output_is_read() {
    let script = list_script();
    for ending in ["'*.rs'", "'*.py'", "'*.tsx'", "'*.hpp'"] {
        assert!(script.contains(ending), "{ending} in {script}");
    }
    assert!(script.contains("-name node_modules"));

    let listing = read_listing(
        "4294967295 0\n\
         123 45 ./src/a.rs\n\
         678 9 src/with space.py\n\
         cksum: gone.rs: No such file or directory\n\
         not-a-number 9 x.rs\n",
    );
    assert!(listing.complete);
    let read: Vec<(String, String, u64)> = listing
        .files
        .iter()
        .map(|file| {
            (
                file.path.display().to_string(),
                file.stamp.clone(),
                file.bytes,
            )
        })
        .collect();
    assert_eq!(
        read,
        [
            ("src/a.rs".to_string(), "123 45".to_string(), 45),
            ("src/with space.py".to_string(), "678 9".to_string(), 9),
        ]
    );
}

#[test]
fn a_cut_list_loses_its_last_line_and_is_marked() {
    let listing = read_listing(
        "123 45 src/a.rs\n678 9 src/b.rs\n111 2 src/half\n[output cut: 40 of 90 bytes shown]",
    );
    assert!(!listing.complete);
    let paths: Vec<String> = listing
        .files
        .iter()
        .map(|file| file.path.display().to_string())
        .collect();
    assert_eq!(paths, ["src/a.rs", "src/b.rs"]);
}

#[tokio::test]
async fn the_tools_are_offered_only_when_asked_for() {
    let dir = project();
    let sandbox = sandbox_in(dir.path()).await;
    let names = |sources: Vec<Arc<dyn ToolSource>>| async move {
        ToolRouter::new(sources)
            .visible_tools(&ctx())
            .await
            .expect("lists")
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(workspace_sources(sandbox.clone(), false)).await,
        ["read", "search", "edit", "shell"]
    );
    assert_eq!(
        names(workspace_sources(sandbox, true)).await,
        [
            "read",
            "search",
            "edit",
            "shell",
            "code_definition",
            "code_references",
            "code_outline"
        ]
    );
}

#[tokio::test]
async fn a_subagent_in_a_worktree_has_an_index_of_its_own_files() {
    let dir = project();
    git(dir.path(), &["init", "--quiet"]);
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "start"]);
    let sandbox = sandbox_in(dir.path()).await;
    let main = CodeTools::new(sandbox.clone());
    let worktrees = GitWorktrees::new(sandbox, Vec::new()).with_code_index(true);
    let fork = worktrees
        .fork(&AgentId::new("sub-1"))
        .await
        .expect("a repository can be forked");

    let call = |name: &str, input: Value| ToolCall {
        id: "call-1".into(),
        name: name.into(),
        input,
    };
    // The subagent adds a function in its copy.
    let edited = fork
        .tools
        .call(
            &call(
                "edit",
                json!({"path": "src/extra.rs", "old_text": "", "new_text": "pub fn added() {}\n"}),
            ),
            &ctx(),
        )
        .await
        .expect("runs");
    assert!(!edited.is_error, "{}", edited.content);

    let found = fork
        .tools
        .call(&call("code_definition", json!({"symbol": "added"})), &ctx())
        .await
        .expect("runs");
    // The path is as the subagent sees it: relative to its own root.
    assert_eq!(
        found.content,
        "src/extra.rs:1: [function] pub fn added() {}"
    );
    // The main agent's index does not see the copy: not the new function,
    // and the old ones once only.
    assert!(
        definition(&main, "added")
            .await
            .starts_with("no definition")
    );
    assert_eq!(
        definition(&main, "start").await,
        "src/engine.rs:2: [function] pub fn start(speed: u32) {}"
    );
    worktrees.join(fork).await;
}
