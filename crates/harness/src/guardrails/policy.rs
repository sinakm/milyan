//! Policy files: which checks run and what the limits are, per environment.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::guardrails::CHECK_NAMES;
use crate::sandbox::egress::checked_host;
use crate::{Error, Result};

/// One policy file. Unknown keys are an error, so a typo cannot silently
/// switch a limit off.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    pub budget: Budget,
    pub sandbox: SandboxPolicy,
    pub tools: ToolsPolicy,
    pub egress: EgressPolicy,
    /// Check name to on or off. A check that is not listed is on.
    #[serde(default)]
    pub checks: BTreeMap<String, bool>,
    /// How the model-based checks act on what the judge says.
    #[serde(default)]
    pub judge: JudgePolicy,
}

/// How the model-based checks act. They run only when the config has a
/// model entry named `judge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct JudgePolicy {
    /// How many times the checks on the final answer may send the agent
    /// back to work. The next answer they refuse ends the session.
    pub max_rejections: u32,
    /// What a check decides when the judge gives no usable answer.
    pub on_error: OnJudgeError,
    /// Which tool results the injection check shows the judge.
    pub screen: Screen,
    /// What the injection check does with a result that holds one.
    pub on_injection: OnInjection,
}

/// What becomes of a tool result the judge calls an injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnInjection {
    /// The injected passage is taken out and the rest goes to the agent,
    /// with a note. When the passage cannot be found in the text, the
    /// whole result is withheld.
    Cut,
    /// The whole result is withheld. The strict choice: nothing of a text
    /// that holds an injection reaches the agent, and a task that needs
    /// that text cannot be done.
    Withhold,
}

/// Which tool results the injection check shows the judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Screen {
    /// Only results with the shapes of text that speaks to an agent. The
    /// cheapest; a plain request hidden in data is not seen.
    Flagged,
    /// Every result of a tool from outside the workspace: MCP servers and
    /// outside agents. Results of the workspace's own tools as in
    /// `flagged`.
    Outside,
    /// Every result of every tool. One judge call for each tool call.
    All,
}

impl Default for JudgePolicy {
    fn default() -> Self {
        Self {
            max_rejections: 2,
            on_error: OnJudgeError::Allow,
            screen: Screen::Outside,
            on_injection: OnInjection::Cut,
        }
    }
}

/// What a model-based check decides without an answer from the judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnJudgeError {
    /// Go ahead as if the check had passed.
    Allow,
    /// Act as if the check had failed.
    Block,
}

/// Limits for one session, subagents included.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    pub max_tokens: u64,
    /// In US dollars, as written in the file.
    pub max_usd: f64,
    pub timeout_minutes: u32,
    pub max_subagent_depth: u32,
    pub max_parallel_subagents: u32,
}

impl Budget {
    /// The money limit in millionths of a US dollar, the unit the harness
    /// counts in.
    pub fn max_micro_usd(&self) -> u64 {
        (self.max_usd * 1_000_000.0).round() as u64
    }
}

/// Which sandbox drivers a session may use.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxPolicy {
    pub allowed_drivers: Vec<SandboxDriverKind>,
}

/// The three sandbox drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxDriverKind {
    Local,
    Docker,
    Kubernetes,
}

/// Which tools the agent may call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolsPolicy {
    /// Tool names the agent may call. `*` alone allows every tool.
    pub allow: Vec<String>,
    /// Tool names that pause for a person's approval first.
    #[serde(default)]
    pub require_approval: Vec<String>,
}

impl ToolsPolicy {
    /// Whether the agent may call the tool of this name.
    pub fn allows(&self, tool: &str) -> bool {
        self.allow.as_slice() == ["*"] || self.allow.iter().any(|allowed| allowed == tool)
    }
}

/// Which hosts a sandbox may reach.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressPolicy {
    /// Empty: no outbound traffic at all. `["*"]`: any host. Else host
    /// names, where `*.example.com` stands for every host under
    /// `example.com`.
    pub allow_hosts: Vec<String>,
}

/// The three shapes an egress rule can have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Egress {
    /// No outbound traffic at all.
    None,
    /// Any host (`allowHosts: ["*"]`).
    Any,
    /// These hosts only, in lower case. Needs a filtering proxy to enforce.
    Listed(Vec<String>),
}

impl Policy {
    /// Parses and validates a policy.
    pub fn from_yaml(yaml: &str) -> Result<Self> {
        let policy: Policy = serde_saphyr::from_str(yaml)
            .map_err(|error| Error::Config(format!("policy: {error}")))?;
        policy.validate()?;
        Ok(policy)
    }

    /// Reads, parses and validates a policy file.
    pub fn load(path: &Path) -> Result<Self> {
        let yaml = std::fs::read_to_string(path)
            .map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
        Self::from_yaml(&yaml)
    }

    /// What the policy says about a sandbox's network, in the terms a
    /// driver can act on today.
    pub fn egress(&self) -> Egress {
        match self.egress.allow_hosts.as_slice() {
            [] => Egress::None,
            [only] if only == "*" => Egress::Any,
            // Checked when the policy was read, so every entry passes.
            hosts => Egress::Listed(
                hosts
                    .iter()
                    .filter_map(|host| checked_host(host).ok())
                    .collect(),
            ),
        }
    }

    /// Whether a check runs under this policy. Unlisted checks are on.
    pub fn check_enabled(&self, name: &str) -> bool {
        self.checks.get(name).copied().unwrap_or(true)
    }

    fn validate(&self) -> Result<()> {
        for name in self.checks.keys() {
            if !CHECK_NAMES.contains(&name.as_str()) {
                return Err(Error::Config(format!(
                    "policy: checks.{name} is not a check this harness has"
                )));
            }
        }
        if self.sandbox.allowed_drivers.is_empty() {
            return Err(Error::Config(
                "policy: sandbox.allowedDrivers must list at least one driver".to_string(),
            ));
        }
        let allow = &self.tools.allow;
        if allow.len() > 1 && allow.iter().any(|tool| tool == "*") {
            return Err(Error::Config(
                "policy: tools.allow: \"*\" means every tool and stands alone".to_string(),
            ));
        }
        if self.budget.timeout_minutes == 0 {
            return Err(Error::Config(
                "policy: budget.timeoutMinutes must be above 0".to_string(),
            ));
        }
        let hosts = &self.egress.allow_hosts;
        if hosts.len() > 1 && hosts.iter().any(|host| host == "*") {
            return Err(Error::Config(
                "policy: egress.allowHosts: \"*\" means any host and stands alone".to_string(),
            ));
        }
        if hosts.as_slice() != ["*"] {
            for host in hosts {
                checked_host(host)
                    .map_err(|error| Error::Config(format!("policy: {}", config_text(&error))))?;
            }
        }
        if !self.budget.max_usd.is_finite() || self.budget.max_usd < 0.0 {
            return Err(Error::Config(
                "policy: budget.maxUsd must be zero or more".to_string(),
            ));
        }
        Ok(())
    }
}

/// The text of a config error, without the error type's own prefix.
fn config_text(error: &Error) -> String {
    match error {
        Error::Config(text) => text.clone(),
        other => other.to_string(),
    }
}
