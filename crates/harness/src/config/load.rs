//! Reading and validating a config file.

use std::collections::HashSet;
use std::path::Path;

use super::{Config, McpMode};
use crate::guardrails::policy::{Policy, SandboxDriverKind};
use crate::{Error, Result};

fn invalid(message: impl Into<String>) -> Error {
    Error::Config(format!("config: {}", message.into()))
}

/// Fails on the first name that appears twice.
fn unique<'a>(kind: &str, names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(invalid(format!("{kind} name {name} is used twice")));
        }
    }
    Ok(())
}

impl Config {
    /// Parses and validates a config.
    pub fn from_yaml(yaml: &str) -> Result<Self> {
        let config: Config =
            serde_saphyr::from_str(yaml).map_err(|error| invalid(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Reads, parses and validates a config file.
    pub fn load(path: &Path) -> Result<Self> {
        let yaml = std::fs::read_to_string(path)
            .map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
        Self::from_yaml(&yaml)
    }

    fn validate(&self) -> Result<()> {
        if self.tenant.is_empty() {
            return Err(invalid("tenant must not be empty"));
        }
        if self.models.is_empty() {
            return Err(invalid("models must list at least one model"));
        }
        unique("model", self.models.iter().map(|model| model.name.as_str()))?;
        if !(10..=95).contains(&self.context.compact_at_percent) {
            return Err(invalid("context.compactAtPercent must be from 10 to 95"));
        }
        for model in &self.models {
            let limits = model.limits;
            if limits.max_in_flight == Some(0)
                || limits.requests_per_minute == Some(0)
                || limits.tokens_per_minute == Some(0)
            {
                return Err(invalid(format!(
                    "model {}: a limit must be above 0; leave it out for no limit",
                    model.name
                )));
            }
            if model.max_output_tokens == Some(0) {
                return Err(Error::Config(format!(
                    "model {}: maxOutputTokens must be above 0",
                    model.name
                )));
            }
            if model.context_window.is_some_and(|window| window < 1000) {
                return Err(invalid(format!(
                    "model {}: contextWindow is in tokens and must be 1000 or more",
                    model.name
                )));
            }
            if let Some(price) = &model.price
                && price.values().any(|usd| !usd.is_finite() || usd < 0.0)
            {
                return Err(invalid(format!(
                    "model {}: a price must be a number, 0 or above",
                    model.name
                )));
            }
        }
        unique(
            "mcp upstream",
            self.mcp
                .upstreams
                .iter()
                .map(|upstream| upstream.name.as_str()),
        )?;
        unique(
            "a2a agent",
            self.a2a.iter().map(|agent| agent.name.as_str()),
        )?;
        for upstream in &self.mcp.upstreams {
            if let Err(wrong) = upstream.upstream() {
                return Err(invalid(format!("mcp upstream {}: {wrong}", upstream.name)));
            }
        }
        for agent in &self.a2a {
            if let Err(wrong) = agent.agent() {
                return Err(invalid(format!("a2a agent {}: {wrong}", agent.name)));
            }
        }
        if self.mcp.mode == McpMode::Flowcortex && self.mcp.upstreams.len() > 1 {
            return Err(invalid(
                "mcp mode flowcortex takes one upstream, the gateway; \
                 the gateway connects to the other servers itself",
            ));
        }
        if let Some(otlp) = &self.telemetry.otlp {
            if !(otlp.endpoint.starts_with("http://") || otlp.endpoint.starts_with("https://")) {
                return Err(invalid(
                    "telemetry.otlp.endpoint must start with http:// or https://",
                ));
            }
            if otlp
                .headers
                .iter()
                .any(|header| header.name.trim().is_empty() || header.secret_ref.trim().is_empty())
            {
                return Err(invalid(
                    "telemetry.otlp.headers: name and secretRef must not be empty",
                ));
            }
        }
        if self.sandbox.memory_mb == Some(0) {
            return Err(invalid("sandbox.memoryMb must be above 0".to_string()));
        }
        if let Some(cpus) = self.sandbox.cpus
            && !(cpus.is_finite() && cpus > 0.0)
        {
            return Err(invalid("sandbox.cpus must be above 0".to_string()));
        }
        match (&self.sandbox.kubernetes, self.sandbox.driver) {
            (None, SandboxDriverKind::Kubernetes) => {
                return Err(invalid(
                    "sandbox.driver is kubernetes and sandbox.kubernetes is missing: \
                     name the context and the namespace the pods go to",
                ));
            }
            (Some(cluster), _) => {
                if cluster.context.trim().is_empty() || cluster.namespace.trim().is_empty() {
                    return Err(invalid(
                        "sandbox.kubernetes: context and namespace must not be empty",
                    ));
                }
                if cluster.max_lifetime_minutes == Some(0) {
                    return Err(invalid(
                        "sandbox.kubernetes.maxLifetimeMinutes must be above 0",
                    ));
                }
            }
            (None, _) => {}
        }
        Ok(())
    }

    /// Checks this config against the policy it will run under.
    pub fn check_against(&self, policy: &Policy) -> Result<()> {
        if !policy
            .sandbox
            .allowed_drivers
            .contains(&self.sandbox.driver)
        {
            return Err(invalid(format!(
                "sandbox driver {:?} is not allowed by the policy",
                self.sandbox.driver
            )));
        }
        Ok(())
    }
}
