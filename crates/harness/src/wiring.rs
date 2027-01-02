//! Wiring: builds sessions from a config file.
//!
//! Everything a session needs is a trait object or plain data, so a session
//! can be put together by hand, as the tests do. This module is the one place
//! that puts it together the way the config file says. `milyan run` asks for
//! one session; `milyan bench` asks for one per run.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::a2a::A2aSource;
use crate::bench::Task;
use crate::bench::runner::Launched;
use crate::config::{Config, Dialect, McpMode, ModelConfig};
use crate::context::ContextLimits;
use crate::context::budget::TokenCounter;
use crate::context::store::InMemoryContextStore;
use crate::engine::session::{
    DEFAULT_SYSTEM_PROMPT, IMAGE_SYSTEM_PROMPT, NoApprover, Observer, Session, Subagents,
};
use crate::engine::workspace::Workspaces;
use crate::engine::{AgentId, CallContext, SessionId};
use crate::guardrails::judge::{Judge, MODEL_ENTRY};
use crate::guardrails::pipeline::Pipeline;
use crate::guardrails::policy::{Egress, Policy, SandboxDriverKind};
use crate::guardrails::{JUDGED_CHECKS, Record};
use crate::mcp::Upstreams;
use crate::mcp::modes::{CodeMode, Deferred, FlowCortex, Regular};
use crate::providers::ModelProvider;
use crate::providers::anthropic::AnthropicProvider;
use crate::providers::limiter::RateLimiter;
use crate::providers::openai_compatible::OpenAiCompatibleProvider;
use crate::providers::pricing::PriceTable;
use crate::providers::redacting::RedactingProvider;
use crate::sandbox::docker::{DockerDriver, DockerOptions, Layout, Network};
use crate::sandbox::egress::DEFAULT_PROXY_IMAGE;
use crate::sandbox::kubernetes::{KubernetesDriver, KubernetesOptions};
use crate::sandbox::local::LocalDriver;
use crate::sandbox::worktree::GitWorktrees;
use crate::sandbox::{Sandbox, SandboxDriver, SandboxSpec};
use crate::secrets::broker::EnvSecretBroker;
use crate::secrets::redactor::Redactor;
use crate::secrets::{SecretBroker, SecretRef};
use crate::telemetry::Telemetry;
use crate::telemetry::otlp::{OtlpConfig, OtlpTracer};
use crate::telemetry::tracer::NoopTracer;
use crate::tools::router::ToolRouter;
use crate::tools::{ToolSource, workspace_sources};
use crate::{Error, Result};

/// The service name spans carry when the config sets none.
const DEFAULT_SERVICE_NAME: &str = "milyan";

/// The longest a finished span waits before it is sent.
const TELEMETRY_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// What every session of one process shares: the config, the policy, the
/// model endpoint with its rate limiter, and the prices.
pub struct Wiring {
    config: Config,
    policy: Policy,
    model: ModelConfig,
    provider: Arc<dyn ModelProvider>,
    limiter: RateLimiter,
    prices: PriceTable,
    /// The model the model-based checks ask, when the config names one.
    judge: Option<JudgeModel>,
    /// Puts credentials into requests and into the processes of MCP
    /// servers.
    broker: Arc<dyn SecretBroker>,
    /// Removes credentials from tool results and from model requests.
    redactor: Arc<Redactor>,
    /// The config's `sandbox.caCertFile`, as a path that does not depend on
    /// the current directory.
    ca_cert: Option<PathBuf>,
    /// The config's `sandbox.toolboxDir`, resolved the same way.
    toolbox_dir: Option<PathBuf>,
    /// Where every session's spans go. One tracer for the process, so its
    /// spans leave in shared batches.
    telemetry: Arc<dyn Telemetry>,
    /// The same tracer when it exports, kept to flush it at the end.
    otlp: Option<Arc<OtlpTracer>>,
    /// Start time of this process, part of every session id.
    started_millis: u128,
    /// Sessions built so far.
    sessions: AtomicU64,
}

/// The endpoint of the judge. Every session gets a judge of its own on
/// it; the rate limiter is shared.
struct JudgeModel {
    provider: Arc<dyn ModelProvider>,
    limiter: RateLimiter,
    model: String,
}

impl Wiring {
    /// Reads the config and its policy, checks one against the other, and
    /// builds the provider for the model entry named `model`.
    pub fn load(config_path: &Path, model: &str) -> Result<Self> {
        let config = Config::load(config_path)?;
        let policy_path: PathBuf = config_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&config.policy);
        let policy = Policy::load(&policy_path)?;
        config.check_against(&policy)?;

        let model = config
            .model(model)
            .ok_or_else(|| Error::Config(format!("no model named {model} in the config")))?
            .clone();
        let redactor = Arc::new(Redactor::new(&config.redaction.rules())?);
        let broker: Arc<dyn SecretBroker> =
            Arc::new(EnvSecretBroker::new().with_redactor(redactor.clone()));
        let tenant = config.tenant_id();
        let otlp = match &config.telemetry.otlp {
            None => None,
            Some(otlp) => Some(OtlpTracer::start(
                OtlpConfig {
                    endpoint: otlp.endpoint.clone(),
                    service_name: otlp
                        .service_name
                        .clone()
                        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string()),
                    tenant: tenant.clone(),
                    headers: otlp
                        .headers
                        .iter()
                        .map(|header| (header.name.clone(), SecretRef::new(&header.secret_ref)))
                        .collect(),
                    flush_interval: TELEMETRY_FLUSH_INTERVAL,
                },
                broker.clone(),
            )?),
        };
        let telemetry: Arc<dyn Telemetry> = match &otlp {
            Some(tracer) => tracer.clone(),
            None => Arc::new(NoopTracer::new()),
        };
        let provider_for = |model: &ModelConfig| -> Result<Arc<dyn ModelProvider>> {
            let provider: Arc<dyn ModelProvider> = match model.dialect {
                Dialect::Openai => Arc::new(OpenAiCompatibleProvider::new(
                    model.endpoint(),
                    tenant.clone(),
                    broker.clone(),
                )?),
                Dialect::Anthropic => Arc::new(
                    AnthropicProvider::new(model.endpoint(), tenant.clone(), broker.clone())?
                        .with_prompt_caching(model.prompt_caching),
                ),
            };
            // The last check before the model: see `RedactingProvider`.
            Ok(Arc::new(RedactingProvider::new(provider, redactor.clone())))
        };
        let provider = provider_for(&model)?;
        // The model-based checks ask the model entry named `judge`. No
        // such entry, or no such check switched on: no judge.
        let judged = JUDGED_CHECKS
            .iter()
            .any(|check| policy.check_enabled(check));
        let judge = match config.model(MODEL_ENTRY) {
            Some(entry) if judged => Some(JudgeModel {
                provider: provider_for(entry)?,
                limiter: RateLimiter::new(entry.limiter()),
                model: entry.model.clone(),
            }),
            _ => None,
        };
        let beside_config =
            |file: &PathBuf| config_path.parent().unwrap_or(Path::new(".")).join(file);
        let ca_cert = config.sandbox.ca_cert_file.as_ref().map(beside_config);
        let toolbox_dir = config.sandbox.toolbox_dir.as_ref().map(beside_config);
        Ok(Self {
            broker,
            redactor,
            ca_cert,
            toolbox_dir,
            telemetry,
            otlp,
            limiter: RateLimiter::new(model.limiter()),
            prices: config.price_table(),
            config,
            policy,
            model,
            provider,
            judge,
            started_millis: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_millis())
                .unwrap_or(0),
            sessions: AtomicU64::new(0),
        })
    }

    /// The model entry sessions run on.
    pub fn model(&self) -> &ModelConfig {
        &self.model
    }

    /// Sends the spans that have not left yet and says how the export went:
    /// spans the backend accepted, spans lost. `None` when the config names
    /// no backend. Call it before the process exits.
    pub async fn flush_telemetry(&self) -> Option<(u64, u64)> {
        let tracer = self.otlp.as_ref()?;
        tracer.flush().await;
        Some((tracer.exported(), tracer.dropped()))
    }

    /// `text` without the credentials in it. For text that enters a
    /// session from outside, such as the task.
    pub fn redact(&self, text: &str) -> String {
        self.redactor.redact(text).text
    }

    /// The same as [`Wiring::redact`], for something that outlives this
    /// borrow, such as an observer.
    pub fn redact_fn(&self) -> Arc<dyn Fn(&str) -> String + Send + Sync> {
        let redactor = self.redactor.clone();
        Arc::new(move |text| redactor.redact(text).text)
    }

    /// Credentials kept from the model so far: the name of the secret or
    /// of the rule, and how many times it was replaced.
    pub fn redactions(&self) -> Vec<(String, u64)> {
        self.redactor.hits()
    }

    /// The checks the policy switches on that do nothing in this process,
    /// because the config has no model entry named `judge` for them to ask.
    pub fn checks_without_judge(&self) -> Vec<&'static str> {
        if self.judge.is_some() {
            return Vec::new();
        }
        JUDGED_CHECKS
            .into_iter()
            .filter(|check| self.policy.check_enabled(check))
            .collect()
    }

    /// What a reader of benchmark numbers has to know about this setup. Names
    /// only: no address of an endpoint, no path and no secret.
    pub fn conditions(&self) -> serde_json::Value {
        let asked = JUDGED_CHECKS
            .into_iter()
            .any(|check| self.policy.check_enabled(check));
        let judge = self.judge.as_ref().filter(|_| asked);
        serde_json::json!({
            "model": self.model.model,
            "dialect": match self.model.dialect {
                Dialect::Openai => "openai",
                Dialect::Anthropic => "anthropic",
            },
            "judge": judge.map(|judge| &judge.model),
            "sandbox": match self.config.sandbox.driver {
                SandboxDriverKind::Local => "local",
                SandboxDriverKind::Docker => "docker",
                SandboxDriverKind::Kubernetes => "kubernetes",
            },
            "policy": self.config.policy.file_stem().map(|name| name.to_string_lossy()),
            "codeIndex": self.config.code_index,
        })
    }

    /// Whether the model has a price, so that runs can report a cost.
    pub fn has_price(&self) -> bool {
        self.prices.price(&self.model.model).is_some()
    }

    /// A new session whose tools work in `workdir`, with its own sandbox,
    /// history and id. The model endpoint and its rate limiter are shared
    /// with every other session built here.
    pub async fn session(
        &self,
        workdir: &Path,
        observer: Arc<dyn Observer>,
        max_steps: u32,
    ) -> Result<Launched> {
        self.launch(workdir, observer, max_steps, None).await
    }

    /// A new session for one run of a benchmark task.
    ///
    /// A task without an image gets the same session as [`Wiring::session`].
    /// A task with one runs in a container from that image, under the task's
    /// own limits. That needs the Docker or the Kubernetes sandbox, and a policy that allows
    /// the network when the task needs it: the session does not start
    /// otherwise, because a task run without what it needs is scored wrong.
    pub async fn task_session(
        &self,
        task: &Task,
        workdir: &Path,
        observer: Arc<dyn Observer>,
        max_steps: u32,
    ) -> Result<Launched> {
        self.launch(workdir, observer, max_steps, Some(task)).await
    }

    /// What a sandbox reaches over the network: what the policy allows,
    /// or less when a benchmark task says it needs no network.
    fn network(&self, task_needs: Option<bool>) -> Result<Network> {
        Ok(match self.policy.egress() {
            Egress::None if task_needs == Some(true) => {
                return Err(Error::Config(
                    "the task needs the internet and the policy allows no traffic: \
                     set egress.allowHosts in the policy to [\"*\"] \
                     or to the hosts the task needs"
                        .into(),
                ));
            }
            Egress::None => Network::None,
            // A task may ask for less than the policy allows.
            Egress::Any | Egress::Listed(_) if task_needs == Some(false) => Network::None,
            Egress::Any => Network::Open,
            Egress::Listed(hosts) => Network::Hosts {
                hosts,
                proxy_image: self
                    .config
                    .sandbox
                    .egress_proxy_image
                    .clone()
                    .unwrap_or_else(|| DEFAULT_PROXY_IMAGE.to_string()),
            },
        })
    }

    async fn launch(
        &self,
        workdir: &Path,
        observer: Arc<dyn Observer>,
        max_steps: u32,
        task: Option<&Task>,
    ) -> Result<Launched> {
        // Only a task that brings an image changes how the sandbox is built.
        let task = task.filter(|task| !task.image.is_empty());
        let limits = task.map(|task| task.limits).unwrap_or_default();
        if let Some(task) = task
            && self.config.sandbox.driver == SandboxDriverKind::Local
        {
            return Err(Error::Config(format!(
                "task {} runs in its own image {}: set sandbox.driver to docker or kubernetes",
                task.id, task.image
            )));
        }
        let tenant = self.config.tenant_id();
        // The redactor learns every secret the config names before the
        // first tool runs, not at the secret's first use.
        for secret in self.config.secret_refs() {
            self.broker.watch(&tenant, &secret).await;
        }
        let number = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        let session = SessionId::new(format!("s-{}-{number}", self.started_millis));

        // The MCP servers of this session. Each session has its own, so
        // what one session does to a server's state no other session sees.
        // They start before the sandbox: when one does not start, no
        // sandbox is left behind.
        let guardrails = match &self.judge {
            Some(judge) => Pipeline::from_policy_judged(
                &self.policy,
                &self.prices,
                Judge::new(judge.provider.clone(), judge.limiter.clone(), &judge.model),
            ),
            None => Pipeline::from_policy(&self.policy, &self.prices),
        };
        // The outside agents. No agent is contacted before the model asks
        // for one; a missing key is found now.
        let mut a2a: Option<Arc<dyn ToolSource>> = None;
        let agents: Vec<_> = self
            .config
            .a2a
            .iter()
            .filter_map(|entry| entry.agent().ok())
            .collect();
        if !agents.is_empty() {
            let source = A2aSource::new(agents, self.broker.clone());
            source.check(&tenant).await?;
            // The harness cannot know what a task does at the agent, so a
            // repeat of the same task is taken as acting again.
            for name in source.tool_names() {
                guardrails.record(&Record::Tool {
                    name: &name,
                    acts_each_time: true,
                });
            }
            a2a = Some(Arc::new(source));
        }
        let mut mcp: Option<Arc<dyn ToolSource>> = None;
        let mut notes = Vec::new();
        let upstreams: Vec<_> = self
            .config
            .mcp
            .upstreams
            .iter()
            .filter_map(|entry| entry.upstream().ok())
            .collect();
        if !upstreams.is_empty() {
            let upstreams =
                Arc::new(Upstreams::connect(upstreams, &tenant, self.broker.clone()).await?);
            notes.extend(upstreams.notes().iter().cloned());
            // What the servers say about their tools, for the checks.
            for entry in upstreams.entries() {
                if let Some(acts_each_time) = entry.tool.acts_each_time {
                    guardrails.record(&Record::Tool {
                        name: &entry.name,
                        acts_each_time,
                    });
                }
            }
            mcp = Some(match self.config.mcp.mode {
                McpMode::Regular => Arc::new(Regular::new(upstreams)),
                McpMode::Deferred => Arc::new(Deferred::new(upstreams)),
                McpMode::Flowcortex => Arc::new(FlowCortex::new(upstreams)),
                McpMode::CodeMode => {
                    // Scripts run in this program, started a second time.
                    let exe = std::env::current_exe().map_err(|error| {
                        Error::Tool(format!("cannot find this program to run scripts: {error}"))
                    })?;
                    Arc::new(CodeMode::new(upstreams).in_child_process(exe))
                }
            });
        }

        let layout = match task {
            Some(_) => Layout::Image,
            None => Layout::Workspace,
        };
        let memory_mb = limits.memory_mb.or(self.config.sandbox.memory_mb);
        let cpus = limits.cpus.or(self.config.sandbox.cpus);
        let driver: Box<dyn SandboxDriver> = match self.config.sandbox.driver {
            SandboxDriverKind::Local => Box::new(LocalDriver::new(workdir)),
            SandboxDriverKind::Docker => Box::new(DockerDriver::new(
                workdir,
                DockerOptions {
                    network: self.network(limits.network)?,
                    memory_mb,
                    cpus,
                    layout,
                    ca_cert: self.ca_cert.clone(),
                    toolbox_dir: self.toolbox_dir.clone(),
                },
            )),
            SandboxDriverKind::Kubernetes => {
                // Checked when the config was read.
                let cluster =
                    self.config.sandbox.kubernetes.as_ref().ok_or_else(|| {
                        Error::Config("sandbox.kubernetes is missing".to_string())
                    })?;
                let mut options = KubernetesOptions::new(&cluster.context, &cluster.namespace);
                options.network = self.network(limits.network)?;
                options.memory_mb = memory_mb;
                options.cpus = cpus;
                options.layout = layout;
                options.ca_cert = self.ca_cert.clone();
                options.toolbox_dir = self.toolbox_dir.clone();
                options.runtime_class = cluster.runtime_class.clone();
                options.node_selector = cluster.node_selector.clone();
                options.image_pull_secrets = cluster.image_pull_secrets.clone();
                if let Some(minutes) = cluster.max_lifetime_minutes {
                    options.max_lifetime = Duration::from_secs(u64::from(minutes) * 60);
                }
                Box::new(KubernetesDriver::new(workdir, options))
            }
        };
        let sandbox: Arc<dyn Sandbox> = Arc::from(
            driver
                .create(&SandboxSpec {
                    tenant: tenant.clone(),
                    session: session.clone(),
                    image: match task {
                        Some(task) => task.image.clone(),
                        None => self.config.sandbox.image.clone(),
                    },
                })
                .await?,
        );

        let code_index = self.config.code_index;
        let mut sources = workspace_sources(sandbox.clone(), code_index);
        let others: Vec<Arc<dyn ToolSource>> = mcp.into_iter().chain(a2a).collect();
        let workspaces: Arc<dyn Workspaces> = Arc::new(
            GitWorktrees::new(sandbox.clone(), others.clone())
                .with_code_index(code_index)
                .with_redactor(self.redactor.clone()),
        );
        sources.extend(others);

        let policy_limit = Duration::from_secs(u64::from(self.policy.budget.timeout_minutes) * 60);
        let session = Session {
            ctx: CallContext {
                tenant,
                session,
                agent: AgentId::new("main"),
                depth: 0,
            },
            model: self.model.model.clone(),
            system: Some(
                match task {
                    Some(_) => IMAGE_SYSTEM_PROMPT,
                    None => DEFAULT_SYSTEM_PROMPT,
                }
                .to_string(),
            ),
            provider: self.provider.clone(),
            limiter: self.limiter.clone(),
            tools: ToolRouter::new(sources).with_redactor(self.redactor.clone()),
            context: Arc::new(InMemoryContextStore::new()),
            context_limits: self
                .model
                .context_window
                .map(|window_tokens| ContextLimits {
                    window_tokens,
                    compact_at_percent: self.config.context.compact_at_percent,
                    summarise: self.config.context.summarise,
                }),
            tokens: TokenCounter::new(),
            workspaces: Some(workspaces),
            subagents: (self.policy.budget.max_subagent_depth > 0).then(|| {
                Subagents::new(
                    self.policy.budget.max_subagent_depth,
                    self.policy.budget.max_parallel_subagents,
                )
            }),
            guardrails,
            telemetry: self.telemetry.clone(),
            prices: self.prices.clone(),
            observer,
            approver: Arc::new(NoApprover),
            max_steps,
            // The budget check names the policy's time limit at the start
            // of a step; this stops a step that is stuck in the middle. A
            // task's own limit wins when it is shorter.
            max_wall_time: Some(match limits.agent_timeout {
                Some(task_limit) => task_limit.min(policy_limit),
                None => policy_limit,
            }),
            labels: Vec::new(),
            end_tools: None,
            max_output_tokens: self.model.max_output_tokens,
        };
        Ok(Launched {
            session,
            sandbox,
            notes,
        })
    }
}
