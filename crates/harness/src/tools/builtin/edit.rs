//! `edit`: replaces one exact piece of text in a file in the sandbox.

use std::path::Path;

use serde_json::Value;

use super::{Outcome, arg, string_tool};
use crate::engine::ToolDef;
use crate::sandbox::Sandbox;

pub const NAME: &str = "edit";

pub fn def() -> ToolDef {
    string_tool(
        NAME,
        "Replace one exact occurrence of text in a file. To create a new file, name a path that does not exist and pass an empty old_text.",
        &[
            ("path", "Path of the file, relative to the workspace root."),
            ("old_text", "Text to replace. Must occur exactly once."),
            ("new_text", "Text to put in its place."),
        ],
    )
}

pub(super) async fn run(sandbox: &dyn Sandbox, input: &Value) -> Outcome {
    let path = arg(input, "path")?;
    let old_text = arg(input, "old_text")?;
    let new_text = arg(input, "new_text")?;
    let file = Path::new(path);

    if old_text.is_empty() {
        if sandbox.read_file(file).await.is_ok() {
            return Err(format!(
                "{path} exists; an empty old_text only creates a new file"
            ));
        }
        sandbox
            .write_file(file, new_text.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        return Ok(format!("created {path}"));
    }

    let bytes = sandbox
        .read_file(file)
        .await
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8 text"))?;
    match text.matches(old_text).count() {
        0 => Err(format!("old_text does not occur in {path}")),
        1 => {
            sandbox
                .write_file(file, text.replacen(old_text, new_text, 1).as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            Ok(format!("edited {path}"))
        }
        count => Err(format!(
            "old_text occurs {count} times in {path}; add surrounding text so it occurs once"
        )),
    }
}
