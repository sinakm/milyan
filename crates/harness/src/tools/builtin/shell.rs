//! `shell`: runs a command in the sandbox.

use serde_json::Value;

use super::{COMMAND_TIMEOUT, Outcome, arg, string_tool};
use crate::engine::ToolDef;
use crate::sandbox::{ExecRequest, Sandbox};

pub const NAME: &str = "shell";

pub fn def() -> ToolDef {
    string_tool(
        NAME,
        "Run a shell command in the workspace and return its output.",
        &[("command", "Command line to run.")],
    )
}

/// Runs the command with `sh -c`. A command that exits with a code other
/// than 0 is a failed call; the model still sees everything it printed.
pub(super) async fn run(sandbox: &dyn Sandbox, input: &Value) -> Outcome {
    let command = arg(input, "command")?;
    let output = sandbox
        .exec(ExecRequest {
            argv: vec!["sh".into(), "-c".into(), command.into()],
            cwd: None,
            env: vec![],
            timeout: Some(COMMAND_TIMEOUT),
        })
        .await
        .map_err(|error| error.to_string())?;

    let mut text = format!("exit code: {}", output.exit_code);
    for (label, stream) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        if !stream.is_empty() {
            text.push_str(&format!("\n--- {label} ---\n{}", stream.trim_end()));
        }
    }
    if output.exit_code == 0 {
        Ok(text)
    } else {
        Err(text)
    }
}
