//! MCP: connections to upstream servers, and four ways to show their tools
//! to the model.

pub mod client;
pub mod modes;
pub mod script;

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::future::join_all;
use serde_json::Value;

use crate::Result;
use crate::engine::{TenantId, ToolDef, ToolResult};
use crate::secrets::SecretBroker;
use crate::tools::builtin::cap;
use client::{McpClient, McpTool, UpstreamConfig};

/// Stands between an upstream's name and a tool's name in the name the
/// model sees: `github__create_issue`. Model endpoints allow letters,
/// digits, `_` and `-` in a tool name, so a dot cannot be used.
pub const NAME_SEPARATOR: &str = "__";

/// The longest tool name every model endpoint accepts.
pub const MAX_TOOL_NAME_CHARS: usize = 64;

/// Whether `name` can be the name of an upstream: letters, digits, `-` and
/// single `_`.
pub fn is_upstream_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(NAME_SEPARATOR)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The name the model sees for the tool `tool` of the upstream `upstream`.
pub fn full_name(upstream: &str, tool: &str) -> String {
    format!("{upstream}{NAME_SEPARATOR}{tool}")
}

/// One tool of one upstream.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The name the model sees: upstream, separator, tool.
    pub name: String,
    /// Index of the upstream that has the tool.
    upstream: usize,
    /// The tool as its server describes it, under the server's own name.
    pub tool: McpTool,
}

impl Entry {
    /// The definition the model gets.
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: self.name.clone(),
            description: self.tool.description.clone(),
            input_schema: self.tool.input_schema.clone(),
        }
    }
}

/// The upstream servers of one session and the list of all their tools.
#[derive(Debug)]
pub struct Upstreams {
    clients: Vec<McpClient>,
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
    notes: Vec<String>,
}

impl Upstreams {
    /// Connects to every upstream, all at once. One that does not start is
    /// an error: a session that silently lacks tools does the wrong thing.
    pub async fn connect(
        configs: Vec<UpstreamConfig>,
        tenant: &TenantId,
        broker: Arc<dyn SecretBroker>,
    ) -> Result<Self> {
        let connecting = configs
            .into_iter()
            .map(|config| McpClient::connect(config, tenant, broker.clone()));
        let clients: Result<Vec<McpClient>> = join_all(connecting).await.into_iter().collect();
        Ok(Self::new(clients?))
    }

    /// The tools of clients that are already connected.
    pub fn new(clients: Vec<McpClient>) -> Self {
        let mut entries = Vec::new();
        let mut by_name = HashMap::new();
        let mut notes = Vec::new();
        for (upstream, client) in clients.iter().enumerate() {
            for tool in client.tools() {
                let name = full_name(client.name(), &tool.name);
                let sendable = tool
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                let skipped = if !sendable || tool.name.is_empty() {
                    Some("a model endpoint accepts only letters, digits, _ and - in a name")
                } else if name.chars().count() > MAX_TOOL_NAME_CHARS {
                    Some("the name is over 64 characters with the upstream's name")
                } else if by_name.contains_key(&name) {
                    Some("the server lists the name twice")
                } else {
                    None
                };
                if let Some(why) = skipped {
                    notes.push(format!(
                        "the tool {} of {} is left out: {why}",
                        tool.name,
                        client.name()
                    ));
                    continue;
                }
                by_name.insert(name.clone(), entries.len());
                entries.push(Entry {
                    name,
                    upstream,
                    tool: tool.clone(),
                });
            }
        }
        Self {
            clients,
            entries,
            by_name,
            notes,
        }
    }

    /// Every tool, in the order of the upstreams and of each server's list.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|index| &self.entries[*index])
    }

    /// The name of the upstream that has `entry`.
    pub fn upstream_of(&self, entry: &Entry) -> &str {
        self.clients[entry.upstream].name()
    }

    /// Names of the upstreams with the number of tools each brought.
    pub fn summary(&self) -> Vec<(String, usize)> {
        self.clients
            .iter()
            .enumerate()
            .map(|(index, client)| {
                let tools = self
                    .entries
                    .iter()
                    .filter(|entry| entry.upstream == index)
                    .count();
                (client.name().to_string(), tools)
            })
            .collect()
    }

    /// What a person should know: tools that were left out, and why.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Runs the tool the model knows as `name`. Always gives a result: a
    /// server that does not answer is a failed call the model can read, not
    /// the end of the session.
    pub async fn call(&self, call_id: &str, name: &str, arguments: Value) -> ToolResult {
        let failed = |content: String| ToolResult {
            call_id: call_id.to_string(),
            content,
            is_error: true,
        };
        let Some(entry) = self.entry(name) else {
            return failed(format!("unknown tool: {name}"));
        };
        if !(arguments.is_object() || arguments.is_null()) {
            return failed(format!("the arguments of {name} must be an object"));
        }
        let client = &self.clients[entry.upstream];
        match client.call(&entry.tool.name, arguments).await {
            Ok(outcome) => ToolResult {
                call_id: call_id.to_string(),
                content: cap(outcome.content),
                is_error: outcome.is_error,
            },
            Err(error) => failed(format!(
                "the MCP server {} gave no result: {error}",
                client.name()
            )),
        }
    }
}
