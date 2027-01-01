//! Benchmarks: run the harness over a task set and report cost, time and
//! quality.
//!
//! An adapter knows one benchmark: where its tasks come from and how to score
//! a finished task. The runner knows nothing about any benchmark; it runs
//! sessions and collects numbers. The report turns the numbers into totals.

pub mod adapters;
pub mod report;
pub mod runner;

use std::time::Duration;

use async_trait::async_trait;

use crate::Result;
use crate::engine::Usage;
use crate::engine::session::Stop;
use crate::sandbox::{ResourceStats, Sandbox};

/// One benchmark task.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// The benchmark's own id for the task.
    pub id: String,
    /// What the agent is asked to do.
    pub instruction: String,
    /// Container image the task runs in: the task's whole environment, with
    /// its files inside. Empty when the task has none; it then runs in the
    /// sandbox the config names, in an empty directory.
    pub image: String,
    pub limits: TaskLimits,
}

/// What a task says about the sandbox it runs in and how long the agent may
/// work. `None` leaves a value to the config.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TaskLimits {
    /// CPU cap in cores.
    pub cpus: Option<f64>,
    /// Memory cap in MiB.
    pub memory_mb: Option<u64>,
    /// Whether the task needs the internet.
    pub network: Option<bool>,
    /// The longest the agent may work.
    pub agent_timeout: Option<Duration>,
}

/// What one run of one task produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResult {
    pub task_id: String,
    /// Which repeat of the task this is, from 1.
    pub run: u32,
    /// `Some(true)` solved, `Some(false)` not solved, `None` when the run
    /// failed before it could be scored.
    pub solved: Option<bool>,
    /// Why the session ended. `None` when the harness failed before it did.
    /// A session that stopped early is still scored: the work may be done.
    pub stop: Option<Stop>,
    /// Model calls made.
    pub steps: u32,
    pub usage: Usage,
    /// `None` when the model has no price.
    pub cost_micro_usd: Option<u64>,
    /// Time the session ran. Setup and scoring are not counted.
    pub wall_time: Duration,
    /// The part of `wall_time` that model calls were held back by the
    /// endpoint's rate limits.
    pub rate_limit_wait: Duration,
    /// CPU time and peak memory of everything that ran in the sandbox:
    /// the agent's commands and the check. `None` when the sandbox does not
    /// measure them, as the local one does not.
    pub sandbox: Option<ResourceStats>,
    /// Hosts the session asked for and the egress policy did not allow.
    pub denied_hosts: Vec<String>,
    /// Why the run failed, when it did.
    pub error: Option<String>,
}

/// Knows one benchmark.
#[async_trait]
pub trait BenchAdapter: Send + Sync {
    /// Short name used in reports.
    fn name(&self) -> &str;

    /// The benchmark's tasks.
    async fn tasks(&self) -> Result<Vec<Task>>;

    /// Gets the sandbox ready before the agent starts: files to work on, a
    /// repository at the right commit. Does nothing by default.
    async fn prepare(&self, _task: &Task, _sandbox: &dyn Sandbox) -> Result<()> {
        Ok(())
    }

    /// Whether the task is solved, judged by the benchmark's own rules inside
    /// the sandbox the agent worked in.
    async fn score(&self, task: &Task, sandbox: &dyn Sandbox) -> Result<bool>;
}
