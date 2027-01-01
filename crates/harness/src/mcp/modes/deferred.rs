//! Deferred mode: tool names only, full definitions on request.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::mcp::{Entry, Upstreams};
use crate::tools::ToolSource;

/// The tool that finds upstream tools.
pub const FIND_TOOLS: &str = "mcp_find_tools";
/// The tool that runs an upstream tool by name.
pub const CALL_TOOL: &str = "mcp_call_tool";

/// How many definitions a search returns when the model names no number.
const DEFAULT_FOUND: usize = 5;
/// The most definitions one search returns.
const MAX_FOUND: usize = 20;

/// Shows the model two tools: one finds upstream tools by what they do and
/// returns their full definitions, one runs a tool by name. The names of
/// all tools are in the first tool's description. A definition enters the
/// context only when the model asks for it.
///
/// The two tools never change during a session, so the start of every
/// request stays the same and a prompt cache keeps working.
#[derive(Debug, Clone)]
pub struct Deferred {
    upstreams: Arc<Upstreams>,
}

impl Deferred {
    pub fn new(upstreams: Arc<Upstreams>) -> Self {
        Self { upstreams }
    }

    /// Whether the upstreams have no tool at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.upstreams.entries().is_empty()
    }

    /// The definition of the tool that finds tools. `run_with` names the
    /// tool that runs what was found.
    pub(crate) fn find_tool(&self, run_with: &str) -> ToolDef {
        ToolDef {
            name: FIND_TOOLS.into(),
            description: format!(
                "Finds tools of connected services and returns their full definitions: \
                 name, description and input schema. Search by what you need to do, or \
                 by tool names. Run a tool you found with {run_with}. The tools, by \
                 service:\n{}",
                self.names()
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "What you need to do, or one or more tool names."
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!(
                            "How many definitions to return. Default {DEFAULT_FOUND}, at most {MAX_FOUND}."
                        )
                    }
                },
                "required": ["query"]
            }),
        }
    }

    /// Runs a call to the tool that finds tools.
    pub(crate) fn run_find(&self, call: &ToolCall) -> ToolResult {
        let result = |content: String, is_error: bool| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error,
        };
        let Some(query) = call.input.get("query").and_then(Value::as_str) else {
            return result("missing string argument: query".into(), true);
        };
        let limit = call
            .input
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_FOUND, |limit| (limit as usize).clamp(1, MAX_FOUND));
        result(self.find(query, limit), false)
    }

    /// The names of all tools, a line an upstream.
    fn names(&self) -> String {
        let mut lines = Vec::new();
        for (upstream, _) in self.upstreams.summary() {
            let names: Vec<&str> = self
                .upstreams
                .entries()
                .iter()
                .filter(|entry| self.upstreams.upstream_of(entry) == upstream)
                .map(|entry| entry.name.as_str())
                .collect();
            if !names.is_empty() {
                lines.push(names.join(", "));
            }
        }
        lines.join("\n")
    }

    fn find(&self, query: &str, limit: usize) -> String {
        let found = search(self.upstreams.entries(), query, limit);
        if found.is_empty() {
            return format!(
                "No tool matches {query:?}. Search with other words, or by a name from the \
                 description of {FIND_TOOLS}."
            );
        }
        let definitions: Vec<Value> = found
            .iter()
            .map(|entry| {
                json!({
                    "name": entry.name,
                    "description": entry.tool.description,
                    "inputSchema": entry.tool.input_schema,
                })
            })
            .collect();
        Value::Array(definitions).to_string()
    }
}

/// Words that say nothing about what a tool does.
const COMMON_WORDS: [&str; 12] = [
    "the", "and", "for", "with", "from", "into", "that", "this", "all", "any", "one", "tool",
];

/// The words of a text that can tell tools apart, in lower case.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| word.len() > 2 && !COMMON_WORDS.contains(&word.as_str()))
        .collect()
}

/// The entries that match `query` best, best first. A tool named in full
/// comes first. Otherwise a word of the query counts 3 when it is a word of
/// the tool's name, 2 when it is part of the name, 1 when the description
/// has it.
pub fn search<'a>(entries: &'a [Entry], query: &str, limit: usize) -> Vec<&'a Entry> {
    let asked = words(query);
    let mut scored: Vec<(usize, &Entry)> = entries
        .iter()
        .filter_map(|entry| {
            let name = entry.name.to_lowercase();
            let name_words = words(&entry.name.replace('_', " "));
            let description = entry.tool.description.to_lowercase();
            let mut score = 0;
            for named in query.split_whitespace() {
                let named = named.trim_matches(|c: char| ",;\"'`".contains(c));
                if named == entry.name || named == entry.tool.name {
                    score += 100;
                }
            }
            for word in &asked {
                score += if name_words.contains(word) {
                    3
                } else if name.contains(word.as_str()) {
                    2
                } else if description.contains(word.as_str()) {
                    1
                } else {
                    0
                };
            }
            (score > 0).then_some((score, entry))
        })
        .collect();
    // Stable: tools with one score keep the order of the list.
    scored.sort_by_key(|scored| std::cmp::Reverse(scored.0));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect()
}

#[async_trait]
impl ToolSource for Deferred {
    fn name(&self) -> &str {
        "mcp-deferred"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![
            self.find_tool(CALL_TOOL),
            ToolDef {
                name: CALL_TOOL.into(),
                description: format!(
                    "Runs one tool of a connected service. Get the tool's definition from \
                     {FIND_TOOLS} first: the arguments must match its input schema."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": format!("The tool's full name, as {FIND_TOOLS} gives it.")
                        },
                        "arguments": {
                            "type": "object",
                            "description": "The tool's arguments."
                        }
                    },
                    "required": ["name"]
                }),
            },
        ])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        if call.name == FIND_TOOLS {
            return Ok(self.run_find(call));
        }
        let result = |content: String, is_error: bool| ToolResult {
            call_id: call.id.clone(),
            content,
            is_error,
        };
        let Some(name) = call.input.get("name").and_then(Value::as_str) else {
            return Ok(result("missing string argument: name".into(), true));
        };
        if self.upstreams.entry(name).is_none() {
            return Ok(result(
                format!("unknown tool: {name}. Find the tool's full name with {FIND_TOOLS}."),
                true,
            ));
        }
        let arguments = call.input.get("arguments").cloned().unwrap_or(Value::Null);
        Ok(self.upstreams.call(&call.id, name, arguments).await)
    }

    fn effective(&self, call: &ToolCall) -> Option<ToolCall> {
        if call.name != CALL_TOOL {
            return None;
        }
        let name = call.input.get("name").and_then(Value::as_str)?;
        Some(ToolCall {
            id: call.id.clone(),
            name: name.to_string(),
            input: call
                .input
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({})),
        })
    }
}
