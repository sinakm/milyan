//! `read`: returns the contents of a file in the sandbox.

use std::path::Path;

use serde_json::Value;

use super::{Outcome, arg, string_tool};
use crate::engine::ToolDef;
use crate::sandbox::Sandbox;

pub const NAME: &str = "read";

pub fn def() -> ToolDef {
    string_tool(
        NAME,
        "Read a file from the workspace.",
        &[("path", "Path of the file, relative to the workspace root.")],
    )
}

pub(super) async fn run(sandbox: &dyn Sandbox, input: &Value) -> Outcome {
    let path = arg(input, "path")?;
    let bytes = sandbox
        .read_file(Path::new(path))
        .await
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
