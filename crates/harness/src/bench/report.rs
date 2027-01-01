//! Report: totals over the results of one benchmark run.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

use super::TaskResult;
use crate::engine::Usage;

/// Totals over a set of runs: a whole benchmark, or the repeats of one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    /// Runs counted.
    pub tasks: u64,
    pub solved: u64,
    /// Runs that failed before they could be scored. Counted as not solved.
    pub errored: u64,
    pub usage: Usage,
    /// Cost of the runs whose cost is known.
    pub cost_micro_usd: u64,
    /// Runs whose model has no price. Above 0, the total cost is not known.
    pub unpriced: u64,
    /// Model calls made.
    pub steps: u64,
    /// Sum of each run's wall time, not the elapsed time of the whole
    /// benchmark.
    pub wall_time: Duration,
}

impl Summary {
    /// Adds up the results.
    pub fn from_results<'a>(results: impl IntoIterator<Item = &'a TaskResult>) -> Self {
        let mut summary = Self::default();
        for result in results {
            summary.tasks += 1;
            match result.solved {
                Some(true) => summary.solved += 1,
                Some(false) => {}
                None => summary.errored += 1,
            }
            summary.usage.add(result.usage);
            match result.cost_micro_usd {
                Some(cost) => summary.cost_micro_usd += cost,
                None => summary.unpriced += 1,
            }
            summary.steps += u64::from(result.steps);
            summary.wall_time += result.wall_time;
        }
        summary
    }

    /// Solved runs out of every run, in parts per ten thousand: 5000 means
    /// 50.00%. `None` when there are no runs.
    pub fn solve_rate_bp(&self) -> Option<u64> {
        (self.tasks > 0).then(|| self.solved * 10_000 / self.tasks)
    }

    /// The total cost, or `None` when any run's cost is unknown.
    pub fn cost(&self) -> Option<u64> {
        (self.unpriced == 0).then_some(self.cost_micro_usd)
    }

    /// Cost per solved run. `None` when nothing was solved or the cost is
    /// unknown.
    pub fn micro_usd_per_solved(&self) -> Option<u64> {
        let cost = self.cost()?;
        (self.solved > 0).then(|| cost / self.solved)
    }
}

/// The results grouped by task, in task-id order.
pub fn by_task(results: &[TaskResult]) -> BTreeMap<&str, Vec<&TaskResult>> {
    let mut groups: BTreeMap<&str, Vec<&TaskResult>> = BTreeMap::new();
    for result in results {
        groups.entry(&result.task_id).or_default().push(result);
    }
    groups
}

/// One result as a JSON object, for a results file with one run per line.
pub fn json_line(result: &TaskResult) -> Value {
    json!({
        "task": result.task_id,
        "run": result.run,
        "solved": result.solved,
        "stop": result.stop.as_ref().map(|stop| stop.label()),
        "stopDetail": result.stop.as_ref().and_then(|stop| stop.detail()),
        "steps": result.steps,
        "inputTokens": result.usage.input_tokens,
        "cachedInputTokens": result.usage.cached_input_tokens,
        "cacheWriteInputTokens": result.usage.cache_write_input_tokens,
        "outputTokens": result.usage.output_tokens,
        "costMicroUsd": result.cost_micro_usd,
        "wallTimeMs": u64::try_from(result.wall_time.as_millis()).unwrap_or(u64::MAX),
        "rateLimitWaitMs": u64::try_from(result.rate_limit_wait.as_millis()).unwrap_or(u64::MAX),
        "sandboxCpuMs": result.sandbox.map(|stats| stats.cpu_millis),
        "sandboxPeakMemoryBytes": result.sandbox.map(|stats| stats.memory_bytes),
        "deniedHosts": result.denied_hosts,
        "error": result.error,
    })
}

/// Millionths of a dollar as dollars with four decimals.
pub fn usd(micro_usd: u64) -> String {
    format!(
        "{}.{:04}",
        micro_usd / 1_000_000,
        micro_usd % 1_000_000 / 100
    )
}

/// A table with one row per task and a row of totals, in Markdown. Steps,
/// token counts, cost and time are means per run, so tasks with different
/// numbers of repeats can be compared.
pub fn render(results: &[TaskResult]) -> String {
    let mut out = String::from(
        "| task | solved | how runs ended | steps | input | cached | output | cost USD | time s |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for (task, runs) in by_task(results) {
        out.push_str(&row(task, &runs));
    }
    let all: Vec<&TaskResult> = results.iter().collect();
    out.push_str(&row("all", &all));
    out
}

fn row(name: &str, runs: &[&TaskResult]) -> String {
    let all = Summary::from_results(runs.iter().copied());
    // Means are over the runs whose session ran. A run the harness could not
    // start used no steps and no tokens, and would pull every mean down.
    let ran = Summary::from_results(runs.iter().copied().filter(|run| run.stop.is_some()));
    let count = ran.tasks.max(1);
    let mean = |total: u64| total / count;
    let cost = match ran.cost() {
        Some(cost) if ran.tasks > 0 => usd(cost / count),
        _ => "unknown".into(),
    };
    format!(
        "| {name} | {}/{} | {} | {} | {} | {} | {} | {cost} | {:.0} |\n",
        all.solved,
        all.tasks,
        endings(runs),
        mean(ran.steps),
        mean(ran.usage.input_tokens + ran.usage.cache_write_input_tokens),
        mean(ran.usage.cached_input_tokens),
        mean(ran.usage.output_tokens),
        ran.wall_time.as_secs_f64() / count as f64,
    )
}

/// How the runs ended, most common first: `completed 2, step limit 1`.
fn endings(runs: &[&TaskResult]) -> String {
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for run in runs {
        let label = match &run.stop {
            Some(stop) => stop.label(),
            None => "harness error",
        };
        *counts.entry(label).or_default() += 1;
    }
    let mut counts: Vec<(&str, u64)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    counts
        .iter()
        .map(|(label, count)| format!("{label} {count}"))
        .collect::<Vec<_>>()
        .join(", ")
}
