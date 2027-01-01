//! Bench: the runner with a scripted model and the real local sandbox, the
//! local task adapter, the report arithmetic, and the adapters still stubbed.

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::executor::block_on;
use futures::stream;
use serde_json::json;
use tempfile::TempDir;

use common::ctx;
use milyan::Error;
use milyan::bench::adapters::{Cybench, LocalTasks, SweBench};
use milyan::bench::report::{Summary, by_task, json_line, render, usd};
use milyan::bench::runner::{Launched, Launcher, Runner, RunnerConfig};
use milyan::bench::{BenchAdapter, Task, TaskResult};
use milyan::context::store::InMemoryContextStore;
use milyan::engine::session::{NoApprover, Session, Silent, Stop};
use milyan::engine::{SessionId, StopReason, TenantId, ToolCall, Usage};
use milyan::guardrails::pipeline::Pipeline;
use milyan::providers::limiter::{LimiterConfig, RateLimiter};
use milyan::providers::pricing::{Price, PriceTable};
use milyan::providers::{ModelEvent, ModelProvider, ModelRequest, ModelStream};
use milyan::sandbox::local::LocalDriver;
use milyan::sandbox::{
    ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec,
};
use milyan::telemetry::tracer::NoopTracer;
use milyan::tools::builtin::BuiltinTools;
use milyan::tools::router::ToolRouter;

const USAGE: Usage = Usage {
    input_tokens: 1_000,
    cached_input_tokens: 0,
    cache_write_input_tokens: 0,
    output_tokens: 100,
};

fn result(id: &str, solved: Option<bool>, cost_micro_usd: Option<u64>) -> TaskResult {
    TaskResult {
        task_id: id.into(),
        run: 1,
        solved,
        stop: solved.map(|_| Stop::Completed),
        steps: 4,
        usage: USAGE,
        cost_micro_usd,
        wall_time: Duration::from_secs(60),
        rate_limit_wait: Duration::from_secs(2),
        sandbox: None,
        denied_hosts: Vec::new(),
        error: solved.is_none().then(|| "sandbox failed".into()),
    }
}

/// A model that plays back fixed replies, one per call.
struct Scripted(Mutex<VecDeque<Vec<ModelEvent>>>);

#[async_trait]
impl ModelProvider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _request: ModelRequest) -> milyan::Result<ModelStream> {
        let reply = self
            .0
            .lock()
            .expect("lock")
            .pop_front()
            .ok_or_else(|| Error::Model("the script has no more replies".into()))?;
        Ok(Box::pin(stream::iter(reply.into_iter().map(Ok))))
    }
}

fn done(stop_reason: StopReason) -> ModelEvent {
    ModelEvent::Done {
        stop_reason,
        usage: USAGE,
    }
}

/// A model that writes `made.txt`, then answers.
fn writes_the_file() -> Vec<Vec<ModelEvent>> {
    vec![
        vec![
            ModelEvent::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "edit".into(),
                input: json!({"path": "made.txt", "old_text": "", "new_text": "made"}),
            }),
            done(StopReason::ToolUse),
        ],
        vec![
            ModelEvent::TextDelta("Done.".into()),
            done(StopReason::EndTurn),
        ],
    ]
}

/// A model that answers without doing the work.
fn only_talks() -> Vec<Vec<ModelEvent>> {
    vec![vec![
        ModelEvent::TextDelta("I would rather not.".into()),
        done(StopReason::EndTurn),
    ]]
}

/// Builds one session per run in its own temporary directory. Which script
/// the model follows depends on the task id.
#[derive(Default)]
struct TempLauncher {
    dirs: Mutex<Vec<TempDir>>,
    launched: AtomicU32,
    /// What the sandboxes were asked for, in order.
    seen: Arc<Mutex<Vec<String>>>,
}

/// A sandbox that writes down the commands it is given and when it is told
/// to stop them.
struct Watched {
    inner: Arc<dyn Sandbox>,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Sandbox for Watched {
    async fn exec(&self, request: ExecRequest) -> milyan::Result<ExecOutput> {
        let last = request.argv.last().cloned().unwrap_or_default();
        self.seen.lock().expect("lock").push(last);
        self.inner.exec(request).await
    }
    async fn read_file(&self, path: &Path) -> milyan::Result<Vec<u8>> {
        self.inner.read_file(path).await
    }
    async fn write_file(&self, path: &Path, contents: &[u8]) -> milyan::Result<()> {
        self.inner.write_file(path, contents).await
    }
    async fn stop_commands(&self) -> milyan::Result<()> {
        self.seen.lock().expect("lock").push("(stop)".into());
        self.inner.stop_commands().await
    }
    async fn stats(&self) -> milyan::Result<ResourceStats> {
        self.inner.stats().await
    }
    async fn destroy(&self) -> milyan::Result<()> {
        self.inner.destroy().await
    }
}

#[async_trait]
impl Launcher for TempLauncher {
    async fn launch(&self, task: &Task, _run: u32) -> milyan::Result<Launched> {
        self.launched.fetch_add(1, Ordering::Relaxed);
        let replies = match task.id.as_str() {
            "a-writes" => writes_the_file(),
            "b-talks" => only_talks(),
            // The script is empty, so the first model call fails.
            "c-model-down" => vec![],
            // The second model call fails.
            "e-breaks-off" => writes_the_file().into_iter().take(1).collect(),
            "f-too-slow" => vec![vec![
                ModelEvent::ToolCall(ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    input: json!({"command": "sleep 20"}),
                }),
                done(StopReason::ToolUse),
            ]],
            _ => return Err(Error::Sandbox("no room for another sandbox".into())),
        };
        let dir = TempDir::new().expect("temp dir");
        let spec = SandboxSpec {
            tenant: TenantId::new("tenant-a"),
            session: SessionId::new("session-1"),
            image: "none".into(),
        };
        let sandbox: Arc<dyn Sandbox> =
            Arc::from(LocalDriver::new(dir.path()).create(&spec).await?);
        self.dirs.lock().expect("lock").push(dir);
        let sandbox: Arc<dyn Sandbox> = Arc::new(Watched {
            inner: sandbox,
            seen: self.seen.clone(),
        });
        let mut prices = PriceTable::new();
        prices.insert(
            "test-model",
            Price {
                input_micro_usd_per_mtok: 1_000_000,
                cached_input_micro_usd_per_mtok: 100_000,
                cache_write_micro_usd_per_mtok: 1_250_000,
                output_micro_usd_per_mtok: 10_000_000,
            },
        );
        let session = Session {
            ctx: ctx(),
            model: "test-model".into(),
            system: None,
            provider: Arc::new(Scripted(Mutex::new(replies.into()))),
            limiter: RateLimiter::new(LimiterConfig::default()),
            tools: ToolRouter::new(vec![Arc::new(BuiltinTools::new(sandbox.clone()))]),
            context: Arc::new(InMemoryContextStore::new()),
            context_limits: None,
            tokens: milyan::context::budget::TokenCounter::new(),
            subagents: None,
            workspaces: None,
            guardrails: Pipeline::new(vec![]),
            telemetry: Arc::new(NoopTracer::new()),
            prices,
            observer: Arc::new(Silent),
            approver: Arc::new(NoApprover),
            max_steps: 5,
            max_wall_time: (task.id == "f-too-slow").then_some(Duration::from_millis(300)),
            labels: Vec::new(),
            end_tools: None,
            max_output_tokens: None,
        };
        Ok(Launched {
            session,
            sandbox,
            notes: Vec::new(),
        })
    }
}

/// Writes task files that are solved when `made.txt` exists. Every task
/// starts with a `seed.txt` that setup wrote.
fn task_dir(ids: &[&str]) -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    for id in ids {
        let yaml = "instruction: Make made.txt.\nsetup: echo seed > seed.txt\ncheck: test -f made.txt && test -f seed.txt\n";
        std::fs::write(dir.path().join(format!("{id}.yaml")), yaml).expect("writes task");
    }
    dir
}

#[tokio::test]
async fn runner_runs_every_task_every_repeat_and_scores_each() {
    let tasks = task_dir(&["a-writes", "b-talks", "c-model-down", "d-no-sandbox"]);
    let adapter = LocalTasks::load(tasks.path()).expect("loads");
    let launcher = TempLauncher::default();
    let seen = Mutex::new(Vec::new());
    let runner = Runner::new(RunnerConfig {
        concurrency: 3,
        limit: None,
        repeats: 2,
        only: vec![],
    });

    let results = runner
        .run(&adapter, &launcher, &|result| {
            seen.lock().expect("lock").push(result.task_id.clone());
        })
        .await
        .expect("runs");

    // One result per task per repeat, ordered by task, then by repeat.
    let order: Vec<(&str, u32)> = results
        .iter()
        .map(|r| (r.task_id.as_str(), r.run))
        .collect();
    assert_eq!(
        order,
        [
            ("a-writes", 1),
            ("a-writes", 2),
            ("b-talks", 1),
            ("b-talks", 2),
            ("c-model-down", 1),
            ("c-model-down", 2),
            ("d-no-sandbox", 1),
            ("d-no-sandbox", 2),
        ]
    );
    assert_eq!(seen.lock().expect("lock").len(), 8);
    assert_eq!(launcher.launched.load(Ordering::Relaxed), 8);

    let wrote = &results[0];
    assert_eq!(wrote.solved, Some(true));
    assert_eq!(wrote.stop, Some(Stop::Completed));
    assert_eq!(wrote.steps, 2);
    assert_eq!(wrote.usage.input_tokens, 2_000);
    // 2,000 input at $1 per million and 200 output at $10 per million.
    assert_eq!(wrote.cost_micro_usd, Some(4_000));
    assert_eq!(wrote.error, None);

    // The model finished its turn, and the check still says not solved.
    let talked = &results[2];
    assert_eq!(talked.solved, Some(false));
    assert_eq!(talked.stop, Some(Stop::Completed));

    // A failed model call and a failed launch are results, not the end of
    // the benchmark.
    let model_down = &results[4];
    assert_eq!(model_down.solved, None);
    assert_eq!(
        model_down.error.as_deref(),
        Some("model call failed: the script has no more replies")
    );
    assert_eq!(
        results[6].error.as_deref(),
        Some("sandbox error: no room for another sandbox")
    );
}

#[tokio::test]
async fn commands_still_running_are_stopped_before_the_run_is_scored() {
    let tasks = task_dir(&["f-too-slow"]);
    let adapter = LocalTasks::load(tasks.path()).expect("loads");
    let launcher = TempLauncher::default();
    let results = Runner::default()
        .run(&adapter, &launcher, &|_| {})
        .await
        .expect("runs");

    assert_eq!(results[0].stop, Some(Stop::TimeLimit));
    assert_eq!(results[0].solved, Some(false));
    let seen = launcher.seen.lock().expect("lock").clone();
    let late = seen.iter().position(|command| command == "sleep 20");
    let late = late.expect("the command ran");
    // Stopped next, and only then checked.
    assert_eq!(seen[late + 1], "(stop)", "{seen:?}");
    assert!(seen.len() > late + 2, "{seen:?}");
}

#[tokio::test]
async fn a_run_that_breaks_off_reports_what_it_used_until_then() {
    let tasks = task_dir(&["e-breaks-off"]);
    let adapter = LocalTasks::load(tasks.path()).expect("loads");
    let results = Runner::default()
        .run(&adapter, &TempLauncher::default(), &|_| {})
        .await
        .expect("runs");

    let broke = &results[0];
    assert_eq!(
        broke.error.as_deref(),
        Some("model call failed: the script has no more replies")
    );
    assert_eq!(broke.solved, None);
    assert_eq!(broke.stop, None);
    // The first call ended and is counted. The second was made and failed.
    assert_eq!(broke.steps, 2);
    assert_eq!(broke.usage, USAGE);
    assert_eq!(broke.cost_micro_usd, Some(2_000));
}

#[tokio::test]
async fn limit_cuts_the_task_list_and_repeats_default_to_one() {
    let tasks = task_dir(&["a-writes", "b-talks"]);
    let adapter = LocalTasks::load(tasks.path()).expect("loads");
    let runner = Runner::new(RunnerConfig {
        limit: Some(1),
        ..RunnerConfig::default()
    });
    assert_eq!(
        runner.config(),
        &RunnerConfig {
            concurrency: 1,
            limit: Some(1),
            repeats: 1,
            only: vec![],
        }
    );
    let results = runner
        .run(&adapter, &TempLauncher::default(), &|_| {})
        .await
        .expect("runs");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].task_id, "a-writes");
}

#[tokio::test]
async fn only_picks_tasks_by_id_and_refuses_an_id_that_is_not_there() {
    let tasks = task_dir(&["a-writes", "b-talks"]);
    let adapter = LocalTasks::load(tasks.path()).expect("loads");
    let only = |ids: &[&str]| {
        Runner::new(RunnerConfig {
            only: ids.iter().map(|id| id.to_string()).collect(),
            ..RunnerConfig::default()
        })
    };
    let launcher = TempLauncher::default();
    let results = only(&["b-talks"])
        .run(&adapter, &launcher, &|_| {})
        .await
        .expect("runs");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].task_id, "b-talks");

    let outcome = only(&["b-talks", "z-gone"])
        .run(&adapter, &launcher, &|_| {})
        .await;
    assert_eq!(
        outcome,
        Err(Error::Config(
            "no task named z-gone in the local benchmark".into()
        ))
    );
    // Nothing ran for the list with the wrong id.
    assert_eq!(launcher.launched.load(Ordering::Relaxed), 1);
}

#[test]
fn runner_fails_only_when_the_task_list_cannot_be_read() {
    let outcome =
        block_on(Runner::default().run(&SweBench::new(), &TempLauncher::default(), &|_| {}));
    assert_eq!(outcome, Err(Error::NotImplemented("swe-bench adapter")));
}

#[test]
fn local_tasks_are_read_in_id_order_and_bad_files_are_refused() {
    let dir = task_dir(&["b", "a"]);
    std::fs::write(dir.path().join("notes.txt"), "not a task").expect("writes");
    let adapter = LocalTasks::load(dir.path()).expect("loads");
    assert_eq!(adapter.name(), "local");
    let tasks = block_on(adapter.tasks()).expect("lists");
    let ids: Vec<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(tasks[0].instruction, "Make made.txt.");

    let load = |yaml: &str| {
        let dir = TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("t.yaml"), yaml).expect("writes");
        LocalTasks::load(dir.path())
            .map(|_| ())
            .expect_err("refused")
    };
    assert_eq!(
        load("instruction: Do it.\ncheck: ' '\n"),
        Error::Config("task t: instruction and check must not be empty".into())
    );
    assert!(matches!(
        load("instruction: Do it.\ncheck: true\nreward: 5\n"),
        Error::Config(message) if message.starts_with("task t:")
    ));
    let empty = TempDir::new().expect("temp dir");
    assert!(matches!(
        LocalTasks::load(empty.path()),
        Err(Error::Config(message)) if message.starts_with("no task files in")
    ));
    assert!(matches!(
        LocalTasks::load(Path::new("/no/such/dir")),
        Err(Error::Io(_))
    ));
}

#[tokio::test]
async fn failed_setup_is_an_error_for_that_run() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(
        dir.path().join("a-writes.yaml"),
        "instruction: Make made.txt.\nsetup: exit 7\ncheck: test -f made.txt\n",
    )
    .expect("writes");
    let adapter = LocalTasks::load(dir.path()).expect("loads");
    let results = Runner::default()
        .run(&adapter, &TempLauncher::default(), &|_| {})
        .await
        .expect("runs");
    assert_eq!(
        results[0].error.as_deref(),
        Some("sandbox error: setup of task a-writes ended with exit code 7")
    );
    // The model was never called.
    assert_eq!(results[0].steps, 0);
}

#[test]
fn adapters_not_built_yet_have_names_and_are_stubs() {
    let adapters: Vec<Box<dyn BenchAdapter>> =
        vec![Box::new(SweBench::new()), Box::new(Cybench::new())];
    let names: Vec<&str> = adapters.iter().map(|a| a.name()).collect();
    assert_eq!(names, ["swe-bench", "cybench"]);
    assert_eq!(
        block_on(adapters[0].tasks()),
        Err(Error::NotImplemented("swe-bench adapter"))
    );
    assert_eq!(
        block_on(adapters[1].tasks()),
        Err(Error::NotImplemented("cybench adapter"))
    );
}

#[test]
fn summary_adds_up_results() {
    let results = [
        result("a", Some(true), Some(300_000)),
        result("b", Some(false), Some(500_000)),
        result("c", None, Some(100_000)),
        result("d", Some(true), Some(300_000)),
    ];
    let summary = Summary::from_results(&results);
    assert_eq!(summary.tasks, 4);
    assert_eq!(summary.solved, 2);
    assert_eq!(summary.errored, 1);
    assert_eq!(summary.steps, 16);
    assert_eq!(summary.usage.input_tokens, 4_000);
    assert_eq!(summary.usage.output_tokens, 400);
    assert_eq!(summary.cost(), Some(1_200_000));
    assert_eq!(summary.wall_time, Duration::from_secs(240));
    assert_eq!(summary.solve_rate_bp(), Some(5_000));
    assert_eq!(summary.micro_usd_per_solved(), Some(600_000));
}

#[test]
fn one_run_without_a_price_makes_the_total_cost_unknown() {
    let results = [
        result("a", Some(true), Some(300_000)),
        result("b", Some(true), None),
    ];
    let summary = Summary::from_results(&results);
    assert_eq!(summary.unpriced, 1);
    assert_eq!(summary.cost(), None);
    assert_eq!(summary.micro_usd_per_solved(), None);
}

#[test]
fn summary_of_nothing_has_no_rates() {
    let summary = Summary::from_results(&[]);
    assert_eq!(summary.tasks, 0);
    assert_eq!(summary.solve_rate_bp(), None);
    assert_eq!(summary.micro_usd_per_solved(), None);
}

#[test]
fn errored_runs_count_against_the_solve_rate() {
    let results = [result("a", Some(true), Some(1)), result("b", None, Some(1))];
    assert_eq!(Summary::from_results(&results).solve_rate_bp(), Some(5_000));
}

#[test]
fn report_has_a_row_per_task_with_means_and_a_row_of_totals() {
    let mut hit_limit = result("tinyexpr", Some(true), Some(500_000));
    hit_limit.run = 2;
    hit_limit.stop = Some(Stop::StepLimit);
    hit_limit.steps = 40;
    let results = [
        result("tinyexpr", Some(true), Some(300_000)),
        hit_limit,
        result("fizz", None, None),
    ];
    assert_eq!(by_task(&results).len(), 2);
    let table = render(&results);
    let rows: Vec<&str> = table.lines().collect();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[2],
        "| fizz | 0/1 | harness error 1 | 0 | 0 | 0 | 0 | unknown | 0 |"
    );
    // Steps (4 and 40) and cost ($0.30 and $0.50) are means over the runs.
    assert_eq!(
        rows[3],
        "| tinyexpr | 2/2 | completed 1, step limit 1 | 22 | 1000 | 0 | 100 | 0.4000 | 60 |"
    );
    // The run that never started is counted as not solved, and left out of
    // the means.
    assert_eq!(
        rows[4],
        "| all | 2/3 | completed 1, harness error 1, step limit 1 | 22 | 1000 | 0 | 100 | 0.4000 | 60 |"
    );
}

#[test]
fn a_result_becomes_one_json_line() {
    let mut stopped = result("tinyexpr", Some(true), Some(1_234_567));
    stopped.stop = Some(Stop::StepLimit);
    stopped.sandbox = Some(ResourceStats {
        cpu_millis: 1_500,
        memory_bytes: 40_000_000,
    });
    assert_eq!(
        json_line(&stopped),
        json!({
            "task": "tinyexpr",
            "run": 1,
            "solved": true,
            "stop": "step limit",
            "stopDetail": null,
            "steps": 4,
            "inputTokens": 1000,
            "cachedInputTokens": 0,
            "cacheWriteInputTokens": 0,
            "outputTokens": 100,
            "costMicroUsd": 1_234_567,
            "wallTimeMs": 60_000,
            "rateLimitWaitMs": 2_000,
            "sandboxCpuMs": 1_500,
            "sandboxPeakMemoryBytes": 40_000_000,
            "deniedHosts": [],
            "error": null,
        })
    );
    // A session a check ended says which check and why.
    stopped.stop = Some(Stop::Guardrail {
        check: "budget_manager".into(),
        reason: "tokens: 9000 of 10000 are used".into(),
    });
    let line = json_line(&stopped);
    assert_eq!(line["stop"], "guardrail");
    assert_eq!(
        line["stopDetail"],
        "budget_manager: tokens: 9000 of 10000 are used"
    );
    assert_eq!(usd(1_234_567), "1.2345");
    assert_eq!(usd(4_000), "0.0040");
}
