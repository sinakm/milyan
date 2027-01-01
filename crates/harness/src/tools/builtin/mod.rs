//! Built-in tools: read, search, edit and shell. They run in the sandbox.

pub mod edit;
pub mod read;
pub mod search;
pub mod shell;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::ToolSource;
use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::sandbox::Sandbox;

/// Builds a tool definition whose input is an object with the given string
/// properties, all required.
pub(crate) fn string_tool(name: &str, description: &str, properties: &[(&str, &str)]) -> ToolDef {
    let mut props = serde_json::Map::new();
    for (key, about) in properties {
        props.insert(
            (*key).to_string(),
            json!({"type": "string", "description": about}),
        );
    }
    let required: Vec<&str> = properties.iter().map(|(key, _)| *key).collect();
    ToolDef {
        name: name.to_string(),
        description: description.to_string(),
        input_schema: json!({
            "type": "object",
            "properties": Value::Object(props),
            "required": required,
        }),
    }
}

/// The most bytes of output one tool call returns to the model. Longer
/// output is cut and marked, so one `cat` of a large file cannot fill the
/// context.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// How long `shell` and `search` may run.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// The built-in tool source. Every call runs in the session's sandbox.
#[derive(Clone)]
pub struct BuiltinTools {
    sandbox: Arc<dyn Sandbox>,
}

impl BuiltinTools {
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self { sandbox }
    }
}

/// What a tool hands back: `Ok` text for the model, or `Err` text the model
/// sees as a failed call.
type Outcome = std::result::Result<String, String>;

/// Reads a required string argument.
fn arg<'a>(input: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument: {key}"))
}

/// Cuts text to `MAX_OUTPUT_BYTES`, on a character boundary, and says so.
pub(crate) fn cap(mut text: String) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text;
    }
    let total = text.len();
    let mut end = MAX_OUTPUT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(&format!("\n[output cut: {end} of {total} bytes shown]"));
    text
}

#[async_trait]
impl ToolSource for BuiltinTools {
    fn name(&self) -> &str {
        "builtin"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(vec![read::def(), search::def(), edit::def(), shell::def()])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        let sandbox = self.sandbox.as_ref();
        let outcome = match call.name.as_str() {
            read::NAME => read::run(sandbox, &call.input).await,
            search::NAME => search::run(sandbox, &call.input).await,
            edit::NAME => edit::run(sandbox, &call.input).await,
            shell::NAME => shell::run(sandbox, &call.input).await,
            other => Err(format!("unknown built-in tool: {other}")),
        };
        let (content, is_error) = match outcome {
            Ok(content) => (content, false),
            Err(content) => (content, true),
        };
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: cap(content),
            is_error,
        })
    }
}
