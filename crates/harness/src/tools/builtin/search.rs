//! `search`: finds lines matching a pattern in the sandbox workspace.

use serde_json::Value;

use super::{COMMAND_TIMEOUT, Outcome, arg, string_tool};
use crate::engine::ToolDef;
use crate::sandbox::{ExecRequest, Sandbox};

pub const NAME: &str = "search";

pub fn def() -> ToolDef {
    string_tool(
        NAME,
        "Search the workspace for lines matching a regular expression.",
        &[("pattern", "Regular expression to search for.")],
    )
}

/// Runs `grep` over the workspace. Binary files and `.git` are skipped.
pub(super) async fn run(sandbox: &dyn Sandbox, input: &Value) -> Outcome {
    let pattern = arg(input, "pattern")?;
    let argv = ["grep", "-rnIE", "--exclude-dir=.git", "-e", pattern, "."];
    let output = sandbox
        .exec(ExecRequest {
            argv: argv.iter().map(|part| part.to_string()).collect(),
            cwd: None,
            env: vec![],
            timeout: Some(COMMAND_TIMEOUT),
        })
        .await
        .map_err(|error| error.to_string())?;
    match output.exit_code {
        0 => Ok(output.stdout),
        // grep exits with 1 when nothing matched.
        1 => Ok("no matches".to_string()),
        _ => Err(output.stderr),
    }
}
