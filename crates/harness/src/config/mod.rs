//! Config: what one run of the harness is wired to.
//!
//! The config file names models, the sandbox, MCP upstreams, A2A agents and
//! a policy file. It holds secret names only; a secret's value never appears
//! in config.

pub mod load;

use std::path::PathBuf;

use serde::Deserialize;

use crate::a2a::A2aAgent;
use crate::engine::TenantId;
use crate::guardrails::policy::SandboxDriverKind;
use crate::mcp::client::{EnvValue, Transport, UpstreamConfig};
use crate::providers::Endpoint;
use crate::providers::limiter::LimiterConfig;
use crate::providers::pricing::{Price, PriceTable};
use crate::secrets::redactor::{CustomRule, Rules};
use crate::secrets::{SECRET_PLACEHOLDER, SecretRef};

/// The whole config file. Unknown keys are an error.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub tenant: String,
    /// Path of the policy file, relative to the config file.
    pub policy: PathBuf,
    pub models: Vec<ModelConfig>,
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub context: ContextConfig,
    /// Give the model the code index tools: `code_definition`,
    /// `code_references` and `code_outline`. Off unless set.
    #[serde(default)]
    pub code_index: bool,
    #[serde(default)]
    pub a2a: Vec<A2aAgentConfig>,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// Which shapes of credential are removed from text the model would
    /// see. The secrets this config names are always removed.
    #[serde(default)]
    pub redaction: RedactionConfig,
}

/// Rules of the redactor.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RedactionConfig {
    /// Use the built-in rules. On unless set to false.
    pub builtin: bool,
    /// Names of built-in rules to leave out, for a repository whose own
    /// files trip one.
    pub disable: Vec<String>,
    /// Rules of your own, for the credentials only you have.
    pub rules: Vec<RedactionRule>,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            builtin: true,
            disable: Vec::new(),
            rules: Vec::new(),
        }
    }
}

/// One rule: a name and a regular expression. A capture group named
/// `secret` marks the part to remove; without one the whole match goes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RedactionRule {
    pub name: String,
    pub regex: String,
}

impl RedactionConfig {
    pub fn rules(&self) -> Rules {
        Rules {
            builtin: self.builtin,
            disabled: self.disable.clone(),
            custom: self
                .rules
                .iter()
                .map(|rule| CustomRule {
                    name: rule.name.clone(),
                    regex: rule.regex.clone(),
                })
                .collect(),
        }
    }
}

/// How a session keeps its history inside the model's context window. It
/// applies to a model that has `contextWindow` set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ContextConfig {
    /// The history is shrunk when the next request would take more than
    /// this share of the window, in percent. 10 to 95.
    pub compact_at_percent: u8,
    /// Ask the model for a summary of the oldest messages when clearing
    /// old tool results is not enough.
    pub summarise: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            compact_at_percent: 80,
            summarise: true,
        }
    }
}

/// Where spans go. Empty: nowhere.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Export to an OpenTelemetry backend over OTLP/HTTP.
    pub otlp: Option<OtlpExportConfig>,
}

/// One OTLP/HTTP receiver.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OtlpExportConfig {
    /// Base address, for example `http://localhost:4318`. Spans are posted
    /// to `/v1/traces` under it.
    pub endpoint: String,
    /// The service the backend files the spans under. Defaults to `milyan`.
    pub service_name: Option<String>,
    /// Headers whose value is a credential, for a backend that asks for
    /// one. The config holds the secret's name, as everywhere.
    #[serde(default)]
    pub headers: Vec<SecretHeader>,
}

/// A header whose value is a secret.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretHeader {
    pub name: String,
    pub secret_ref: String,
}

impl Config {
    /// Every secret the config names, each once.
    pub fn secret_refs(&self) -> Vec<SecretRef> {
        let models = self.models.iter().map(|model| &model.api_key_ref);
        let upstreams = self.mcp.upstreams.iter().flat_map(|upstream| {
            let env = upstream
                .env
                .iter()
                .filter_map(|entry| entry.secret_ref.as_ref());
            env.chain(upstream.headers.iter().map(|header| &header.secret_ref))
        });
        let agents = self.a2a.iter().flat_map(|agent| {
            let headers = agent.headers.iter().map(|header| &header.secret_ref);
            agent.secret_ref.iter().chain(headers)
        });
        let telemetry = self
            .telemetry
            .otlp
            .iter()
            .flat_map(|otlp| otlp.headers.iter().map(|header| &header.secret_ref));
        let mut names: Vec<&String> = models
            .chain(upstreams)
            .chain(agents)
            .chain(telemetry)
            .collect();
        names.sort();
        names.dedup();
        names.into_iter().map(SecretRef::new).collect()
    }

    pub fn tenant_id(&self) -> TenantId {
        TenantId::new(&self.tenant)
    }

    /// The model entry with this name.
    pub fn model(&self, name: &str) -> Option<&ModelConfig> {
        self.models.iter().find(|model| model.name == name)
    }

    /// Prices of every model entry that sets one, by model id.
    pub fn price_table(&self) -> PriceTable {
        let mut table = PriceTable::new();
        for model in &self.models {
            if let Some(price) = &model.price {
                table.insert(&model.model, price.price());
            }
        }
        table
    }
}

/// Which API a model endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    /// OpenAI Chat Completions.
    Openai,
    /// Claude Messages.
    Anthropic,
}

/// One model endpoint.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelConfig {
    /// The role this model plays: `main`, `subagent`, `judge`, `compaction`.
    pub name: String,
    pub dialect: Dialect,
    pub base_url: String,
    /// Name of the secret holding the API key.
    pub api_key_ref: String,
    /// Model id as the endpoint knows it.
    pub model: String,
    #[serde(default)]
    pub limits: LimitsConfig,
    /// What the endpoint charges. Without it, cost is reported as unknown.
    pub price: Option<PriceConfig>,
    /// Ask the endpoint to cache the prompt between calls. Read by the
    /// `anthropic` dialect, where caching must be requested; endpoints of the
    /// `openai` dialect cache on their own.
    #[serde(default)]
    pub prompt_caching: bool,
    /// The model's context window in tokens, as its provider states it.
    /// Without it the history is never shrunk.
    pub context_window: Option<u64>,
    /// The longest reply to ask for, in tokens. Not above what the model can
    /// give. Without it an `openai` endpoint applies its own limit, and the
    /// budget counts on at most 32,000.
    pub max_output_tokens: Option<u32>,
}

/// Prices of one model in US dollars per million tokens, as providers
/// publish them.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PriceConfig {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    /// Tokens read from the prompt cache. Defaults to the input price.
    pub cached_input_per_mtok: Option<f64>,
    /// Tokens written to the prompt cache. Defaults to the input price.
    pub cache_write_per_mtok: Option<f64>,
}

impl PriceConfig {
    /// The same prices in the whole-number unit the harness adds up.
    pub fn price(&self) -> Price {
        // Validation has already refused negative and non-finite values, so
        // the cast cannot wrap.
        let micro = |usd: f64| (usd * 1_000_000.0).round() as u64;
        Price {
            input_micro_usd_per_mtok: micro(self.input_per_mtok),
            cached_input_micro_usd_per_mtok: micro(
                self.cached_input_per_mtok.unwrap_or(self.input_per_mtok),
            ),
            cache_write_micro_usd_per_mtok: micro(
                self.cache_write_per_mtok.unwrap_or(self.input_per_mtok),
            ),
            output_micro_usd_per_mtok: micro(self.output_per_mtok),
        }
    }

    /// Every price that is set.
    pub(crate) fn values(&self) -> impl Iterator<Item = f64> {
        [
            Some(self.input_per_mtok),
            Some(self.output_per_mtok),
            self.cached_input_per_mtok,
            self.cache_write_per_mtok,
        ]
        .into_iter()
        .flatten()
    }
}

impl ModelConfig {
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            api_key: SecretRef::new(&self.api_key_ref),
        }
    }

    pub fn limiter(&self) -> LimiterConfig {
        LimiterConfig {
            max_in_flight: self.limits.max_in_flight,
            requests_per_minute: self.limits.requests_per_minute,
            tokens_per_minute: self.limits.tokens_per_minute,
        }
    }
}

/// Rate limits for one endpoint. A missing limit means none of that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitsConfig {
    pub max_in_flight: Option<u32>,
    pub requests_per_minute: Option<u32>,
    pub tokens_per_minute: Option<u64>,
}

/// Where sessions run.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxConfig {
    pub driver: SandboxDriverKind,
    /// Default image. A benchmark task may bring its own.
    pub image: String,
    /// Memory cap of one sandbox in MiB. Not set: the driver's default.
    #[serde(default)]
    pub memory_mb: Option<u64>,
    /// CPU cap of one sandbox in cores, for example 1.5. Not set: the
    /// driver's default.
    #[serde(default)]
    pub cpus: Option<f64>,
    /// File with extra certificate authorities, in PEM form, that Docker
    /// and Kubernetes sandboxes must trust: for networks that inspect TLS traffic. A
    /// relative path starts at the config file's directory.
    #[serde(default)]
    pub ca_cert_file: Option<std::path::PathBuf>,
    /// Image of the proxy that Docker and Kubernetes sandboxes go through when the policy
    /// names the hosts they may reach. Not set: the driver's default.
    #[serde(default)]
    pub egress_proxy_image: Option<String>,
    /// Directory with the toolbox binaries, as `scripts/build-toolbox.sh`
    /// makes them. Docker and Kubernetes sandboxes then run commands through
    /// a toolbox inside the container. A relative path starts at the config file's
    /// directory. Not set: no toolbox.
    #[serde(default)]
    pub toolbox_dir: Option<std::path::PathBuf>,
    /// Where pods go. Needed when the driver is `kubernetes`.
    #[serde(default)]
    pub kubernetes: Option<KubernetesConfig>,
}

/// The cluster the Kubernetes driver starts pods in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KubernetesConfig {
    /// The kubeconfig context. Always named, so that a session never goes
    /// to whatever cluster happens to be the current one.
    pub context: String,
    /// The namespace of the pods. It must exist.
    pub namespace: String,
    /// A runtime class for the session's pod, for example `gvisor`.
    #[serde(default)]
    pub runtime_class: Option<String>,
    /// Node labels the session's pod asks for.
    #[serde(default)]
    pub node_selector: std::collections::BTreeMap<String, String>,
    /// Names of the secrets the cluster pulls private images with.
    #[serde(default)]
    pub image_pull_secrets: Vec<String>,
    /// The cluster ends a pod after this many minutes, whatever the
    /// harness does. Not set: 360.
    #[serde(default)]
    pub max_lifetime_minutes: Option<u32>,
}

/// The four ways MCP tools reach the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpMode {
    #[default]
    Regular,
    CodeMode,
    Deferred,
    Flowcortex,
}

/// MCP wiring.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfig {
    #[serde(default)]
    pub mode: McpMode,
    #[serde(default)]
    pub upstreams: Vec<UpstreamEntry>,
}

/// One upstream MCP server. Set `command` for a child process or `url` for
/// HTTP, not both.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpstreamEntry {
    pub name: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables of the child process, beside the few the
    /// harness passes on. Only with `command`.
    #[serde(default)]
    pub env: Vec<EnvEntry>,
    pub url: Option<String>,
    /// Headers that carry a credential. Only with `url`.
    #[serde(default)]
    pub headers: Vec<UpstreamHeader>,
    /// The longest one tool call of this server may take. Not set: 120.
    pub call_timeout_seconds: Option<u64>,
}

/// One environment variable of an upstream's process: a plain `value`, or
/// the name of a secret in `secretRef`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvEntry {
    pub name: String,
    pub value: Option<String>,
    pub secret_ref: Option<String>,
}

/// A header of an HTTP upstream whose value holds a secret.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpstreamHeader {
    pub name: String,
    pub secret_ref: String,
    /// The header's value with `{secret}` where the secret goes, such as
    /// `Bearer {secret}`. Not set: the secret alone.
    pub value: Option<String>,
}

impl UpstreamEntry {
    /// The client-side form, or what is wrong with the entry. Validation
    /// rejects a wrong entry at load time.
    pub fn upstream(&self) -> std::result::Result<UpstreamConfig, String> {
        if !crate::mcp::is_upstream_name(&self.name) {
            return Err("its name may hold letters, digits, - and single _ only".into());
        }
        let transport = match (&self.command, &self.url) {
            (Some(command), None) => {
                if !self.headers.is_empty() {
                    return Err("headers go with url, not with command".into());
                }
                let mut env = Vec::new();
                for entry in &self.env {
                    let value = match (&entry.value, &entry.secret_ref) {
                        (Some(value), None) => EnvValue::Plain(value.clone()),
                        (None, Some(secret)) => EnvValue::Secret(SecretRef::new(secret)),
                        _ => {
                            return Err(format!(
                                "env {} must set exactly one of value and secretRef",
                                entry.name
                            ));
                        }
                    };
                    env.push((entry.name.clone(), value));
                }
                Transport::Stdio {
                    command: command.clone(),
                    args: self.args.clone(),
                    env,
                }
            }
            (None, Some(url)) => {
                if !self.env.is_empty() || !self.args.is_empty() {
                    return Err("args and env go with command, not with url".into());
                }
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("url must start with http:// or https://".into());
                }
                let mut headers = Vec::new();
                for header in &self.headers {
                    let template = header
                        .value
                        .clone()
                        .unwrap_or_else(|| SECRET_PLACEHOLDER.to_string());
                    if !template.contains(SECRET_PLACEHOLDER) {
                        return Err(format!(
                            "header {}: value must hold {SECRET_PLACEHOLDER}",
                            header.name
                        ));
                    }
                    headers.push(crate::mcp::client::SecretHeader {
                        name: header.name.clone(),
                        template,
                        secret: SecretRef::new(&header.secret_ref),
                    });
                }
                Transport::Http {
                    url: url.clone(),
                    headers,
                }
            }
            _ => return Err("must set exactly one of command and url".into()),
        };
        if self.call_timeout_seconds == Some(0) {
            return Err("callTimeoutSeconds must be above 0".into());
        }
        Ok(UpstreamConfig {
            name: self.name.clone(),
            transport,
            call_timeout: self
                .call_timeout_seconds
                .map(std::time::Duration::from_secs),
        })
    }
}

/// One outside A2A agent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct A2aAgentConfig {
    pub name: String,
    /// Where the agent is. Its card is read from
    /// `<url>/.well-known/agent-card.json`.
    pub url: String,
    /// The name of the secret that is the agent's key. It is sent as
    /// `Authorization: Bearer <key>`. For another header, use `headers`.
    pub secret_ref: Option<String>,
    /// Headers that carry a secret, as for an MCP server over HTTP.
    #[serde(default)]
    pub headers: Vec<UpstreamHeader>,
    pub description: String,
    /// `1.0` or `0.3`. Set: the agent's card is not read, and requests go
    /// to `url` as it is, in this version of the protocol.
    pub protocol_version: Option<String>,
    /// The longest one task may take. Not set: 300.
    pub timeout_seconds: Option<u64>,
}

impl A2aAgentConfig {
    /// The client-side form, or what is wrong with the entry. Validation
    /// rejects a wrong entry at load time.
    pub fn agent(&self) -> std::result::Result<A2aAgent, String> {
        let name_fits = !self.name.is_empty()
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !name_fits {
            return Err("name may hold letters, digits, _ and - only".into());
        }
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            return Err("url must start with http:// or https://".into());
        }
        let mut headers = Vec::new();
        if let Some(secret) = &self.secret_ref {
            headers.push(crate::mcp::client::SecretHeader {
                name: "authorization".into(),
                template: format!("Bearer {SECRET_PLACEHOLDER}"),
                secret: SecretRef::new(secret),
            });
        }
        for header in &self.headers {
            let template = header
                .value
                .clone()
                .unwrap_or_else(|| SECRET_PLACEHOLDER.to_string());
            if !template.contains(SECRET_PLACEHOLDER) {
                return Err(format!(
                    "header {}: value must hold {SECRET_PLACEHOLDER}",
                    header.name
                ));
            }
            headers.push(crate::mcp::client::SecretHeader {
                name: header.name.clone(),
                template,
                secret: SecretRef::new(&header.secret_ref),
            });
        }
        let protocol = match &self.protocol_version {
            None => None,
            Some(version) => Some(
                crate::a2a::wire::Protocol::from_version(version)
                    .ok_or("protocolVersion must be 1.0 or 0.3")?,
            ),
        };
        if self.timeout_seconds == Some(0) {
            return Err("timeoutSeconds must be above 0".into());
        }
        Ok(A2aAgent {
            name: self.name.clone(),
            url: self.url.clone(),
            headers,
            description: self.description.clone(),
            protocol,
            timeout: self
                .timeout_seconds
                .map_or(crate::a2a::TASK_TIMEOUT, std::time::Duration::from_secs),
        })
    }
}
