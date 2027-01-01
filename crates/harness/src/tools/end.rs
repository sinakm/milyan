//! End tools: tools by which the model itself says how the task ended.
//!
//! A program that runs the harness gives them, each with the name, the
//! description and the input its own agents are told about. A call to one
//! ends the session, and the program reads which tool was called and with
//! what. Only the main agent sees them; a subagent answers its parent.

use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use super::ToolSource;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::{Error, Result};

/// What a call to an end tool means for the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Means {
    Completed,
    Failed,
}

/// One end tool, as the file gives it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EndTool {
    pub name: String,
    pub description: String,
    /// JSON Schema of the input. Of it the harness checks one thing: each
    /// name under `required` is in the input, and is not an empty string.
    #[serde(default = "any_object")]
    pub input_schema: Value,
    pub means: Means,
}

fn any_object() -> Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

/// The call that ended the session.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub tool: String,
    pub means: Means,
    pub input: Value,
}

/// The end tools of one session, and the call that ended it.
pub struct EndTools {
    tools: Vec<EndTool>,
    ended: Mutex<Option<Ended>>,
}

impl EndTools {
    pub fn new(tools: Vec<EndTool>) -> Result<Self> {
        if tools.is_empty() {
            return Err(Error::Config("the end tools file names no tool".into()));
        }
        for tool in &tools {
            let fits = !tool.name.is_empty()
                && tool.name.len() <= 64
                && tool
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !fits {
                return Err(Error::Config(format!(
                    "end tool name {:?}: 1 to 64 letters, digits, _ or -",
                    tool.name
                )));
            }
            if !tool.input_schema.is_object() {
                return Err(Error::Config(format!(
                    "end tool {}: inputSchema is not an object",
                    tool.name
                )));
            }
        }
        Ok(Self {
            tools,
            ended: Mutex::new(None),
        })
    }

    /// Reads a JSON file: a list of tools.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| Error::Config(format!("cannot read {}: {error}", path.display())))?;
        let tools: Vec<EndTool> = serde_json::from_str(&text)
            .map_err(|error| Error::Config(format!("{}: {error}", path.display())))?;
        Self::new(tools)
    }

    /// The call that ended the session, once there is one.
    pub fn ended(&self) -> Option<Ended> {
        self.ended.lock().ok().and_then(|ended| ended.clone())
    }

    /// Forgets that call: a check did not accept the model's work, so the
    /// session has not ended that way.
    pub fn reopen(&self) {
        if let Ok(mut ended) = self.ended.lock() {
            *ended = None;
        }
    }
}

/// The first required field the input lacks or leaves empty.
fn missing(schema: &Value, input: &Value) -> Option<String> {
    let required = schema.get("required")?.as_array()?;
    required
        .iter()
        .filter_map(Value::as_str)
        .find(|name| match input.get(name) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        })
        .map(str::to_string)
}

#[async_trait]
impl ToolSource for EndTools {
    fn name(&self) -> &str {
        "end"
    }

    async fn visible_tools(&self, ctx: &CallContext) -> Result<Vec<ToolDef>> {
        if ctx.depth > 0 {
            return Ok(Vec::new());
        }
        Ok(self
            .tools
            .iter()
            .map(|tool| ToolDef {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
            })
            .collect())
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        let result = |content: String, is_error: bool| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error,
        };
        let Some(tool) = self.tools.iter().find(|tool| tool.name == call.name) else {
            return Ok(result(format!("unknown tool: {}", call.name), true));
        };
        if let Some(name) = missing(&tool.input_schema, &call.input) {
            return Ok(result(
                format!("missing argument: {name}. Nothing is recorded; call again with it."),
                true,
            ));
        }
        let mut ended = self
            .ended
            .lock()
            .map_err(|_| Error::Tool("the end tools are broken".into()))?;
        // The first call stands: a second in the same reply cannot turn a
        // failure into a success.
        if ended.is_none() {
            *ended = Some(Ended {
                tool: tool.name.clone(),
                means: tool.means,
                input: call.input.clone(),
            });
        }
        Ok(result("Recorded. The session ends now.".into(), false))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::engine::{AgentId, SessionId, TenantId};

    fn ctx(depth: u32) -> CallContext {
        CallContext {
            tenant: TenantId::new("t"),
            session: SessionId::new("s"),
            agent: AgentId::new("main"),
            depth,
        }
    }

    fn tools() -> EndTools {
        let list = json!([
            {"name": "all_done", "description": "The task is complete.", "means": "completed"},
            {"name": "cannot_do", "description": "The task cannot be done.", "means": "failed",
             "inputSchema": {"type": "object", "properties": {"reason": {"type": "string"}},
                             "required": ["reason"]}}
        ]);
        EndTools::new(serde_json::from_value(list).unwrap()).unwrap()
    }

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        }
    }

    #[tokio::test]
    async fn only_the_main_agent_sees_the_end_tools() {
        let tools = tools();
        assert_eq!(tools.visible_tools(&ctx(0)).await.unwrap().len(), 2);
        assert!(tools.visible_tools(&ctx(1)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_call_without_a_required_argument_records_nothing() {
        let tools = tools();
        for input in [json!({}), json!({"reason": "  "})] {
            let result = tools
                .call(&call("cannot_do", input), &ctx(0))
                .await
                .unwrap();
            assert!(result.is_error);
            assert!(result.content.contains("reason"));
        }
        assert_eq!(tools.ended(), None);
    }

    #[tokio::test]
    async fn the_first_call_stands() {
        let tools = tools();
        let input = json!({"reason": "the build was broken before"});
        let first = tools
            .call(&call("cannot_do", input.clone()), &ctx(0))
            .await
            .unwrap();
        assert!(!first.is_error);
        tools
            .call(&call("all_done", json!({})), &ctx(0))
            .await
            .unwrap();
        assert_eq!(
            tools.ended(),
            Some(Ended {
                tool: "cannot_do".into(),
                means: Means::Failed,
                input,
            })
        );
    }

    #[test]
    fn a_name_the_model_endpoints_refuse_is_refused() {
        let list = json!([{"name": "has space", "description": "x", "means": "completed"}]);
        assert!(EndTools::new(serde_json::from_value(list).unwrap()).is_err());
        assert!(EndTools::new(Vec::new()).is_err());
    }
}
