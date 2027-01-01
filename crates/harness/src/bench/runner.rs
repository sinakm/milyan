//! Runner: runs every task of a benchmark, several times each, and collects
//! one result per run.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;

use super::{BenchAdapter, Task, TaskResult};
use crate::engine::Usage;
use crate::engine::session::Session;
use crate::sandbox::Sandbox;
use crate::{Error, Result};

/// How to run a benchmark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerConfig {
    /// Sessions running at the same time. All share one process, so they
    /// share the rate limiter of each model endpoint.
    pub concurrency: u32,
    /// Run only the first N tasks. `None` runs all of them.
    pub limit: Option<usize>,
    /// How many times each task runs. A model does not do the same thing
    /// twice, so one run of a task says little.
    pub repeats: u32,
    /// Run only the tasks with these ids. Empty runs all of them. Applied
    /// before `limit`.
    pub only: Vec<String>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            concurrency: 1,
            limit: None,
            repeats: 1,
            only: Vec::new(),
        }
    }
}

/// A session ready to run, and the sandbox its tools work in.
pub struct Launched {
    pub session: Session,
    pub sandbox: Arc<dyn Sandbox>,
    /// What a person should know about how the session was built, such as
    /// a tool of an MCP server that was left out.
    pub notes: Vec<String>,
}

/// Builds a fresh session for one run of one task. The runner asks for one
/// per run, so no run sees files or history of another.
#[async_trait]
pub trait Launcher: Send + Sync {
    /// `run` counts the repeats of a task from 1.
    async fn launch(&self, task: &Task, run: u32) -> Result<Launched>;
}

/// Runs a benchmark.
#[derive(Debug, Clone, Default)]
pub struct Runner {
    config: RunnerConfig,
}

impl Runner {
    pub fn new(config: RunnerConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &RunnerConfig {
        &self.config
    }

    /// Runs the benchmark and returns one result per run, ordered by task,
    /// then by repeat. `on_result` is called as each run finishes, in the
    /// order they finish.
    ///
    /// `Err` only when the task list cannot be read, or `only` names a task
    /// that is not in it. A run that fails is a result with `error` set, and
    /// the other runs go on.
    pub async fn run(
        &self,
        adapter: &dyn BenchAdapter,
        launcher: &dyn Launcher,
        on_result: &(dyn Fn(&TaskResult) + Sync),
    ) -> Result<Vec<TaskResult>> {
        let mut tasks = adapter.tasks().await?;
        if let Some(missing) = self
            .config
            .only
            .iter()
            .find(|id| !tasks.iter().any(|task| &task.id == *id))
        {
            return Err(Error::Config(format!(
                "no task named {missing} in the {} benchmark",
                adapter.name()
            )));
        }
        if !self.config.only.is_empty() {
            tasks.retain(|task| self.config.only.contains(&task.id));
        }
        if let Some(limit) = self.config.limit {
            tasks.truncate(limit);
        }
        let repeats = self.config.repeats.max(1);
        let jobs = tasks
            .iter()
            .flat_map(|task| (1..=repeats).map(move |run| (task, run)));

        // `buffered` keeps up to `concurrency` runs in flight and hands the
        // results back in the order the jobs were given.
        let results = futures_util::stream::iter(jobs)
            .map(|(task, run)| async move {
                let result = run_one(adapter, launcher, task, run).await;
                on_result(&result);
                result
            })
            .buffered(self.config.concurrency.max(1) as usize)
            .collect()
            .await;
        Ok(results)
    }
}

/// One run of one task: launch, prepare, run the session, score, clean up.
async fn run_one(
    adapter: &dyn BenchAdapter,
    launcher: &dyn Launcher,
    task: &Task,
    run: u32,
) -> TaskResult {
    let mut result = TaskResult {
        task_id: task.id.clone(),
        run,
        solved: None,
        stop: None,
        steps: 0,
        usage: Usage::default(),
        cost_micro_usd: None,
        wall_time: Duration::ZERO,
        rate_limit_wait: Duration::ZERO,
        sandbox: None,
        denied_hosts: Vec::new(),
        error: None,
    };
    let Launched {
        session, sandbox, ..
    } = match launcher.launch(task, run).await {
        Ok(launched) => launched,
        Err(error) => {
            result.error = Some(error.to_string());
            return result;
        }
    };

    let scored = async {
        adapter.prepare(task, sandbox.as_ref()).await?;
        let started = Instant::now();
        let measured = session.run_measured(&task.instruction).await;
        result.wall_time = started.elapsed();
        // Before the error: a run that broke off used tokens too.
        result.steps = measured.steps;
        result.usage = measured.metrics.usage;
        result.rate_limit_wait = measured.metrics.rate_limit_wait;
        result.cost_micro_usd = measured.metrics.cost();
        result.stop = Some(measured.ended?);
        // A command that outlived the session could still change what is
        // scored. A run whose commands cannot be stopped is not scored.
        sandbox.stop_commands().await?;
        adapter.score(task, sandbox.as_ref()).await
    }
    .await;
    match scored {
        Ok(solved) => result.solved = Some(solved),
        Err(error) => result.error = Some(error.to_string()),
    }
    result.sandbox = sandbox.stats().await.ok();
    result.denied_hosts = sandbox.denied_hosts().await.unwrap_or_default();
    // A sandbox that will not go away must not hide the run's result.
    if let Err(error) = sandbox.destroy().await
        && result.error.is_none()
    {
        result.error = Some(format!("after scoring: {error}"));
    }
    result
}
