//! Adapter for Terminal-Bench 2: finish a task in a terminal; scored by the
//! task's own tests.
//!
//! The dataset is a directory with one directory per task:
//!
//! ```text
//! build-pmars/
//!   instruction.md        what the agent is asked to do
//!   task.toml             image, limits, time limits
//!   tests/test.sh         run after the agent; writes the reward
//!   solution/             a reference solution; never enters the sandbox
//! ```
//!
//! A task runs in its own image, named in `task.toml`, with the task's files
//! already inside. Scoring follows the benchmark: after the agent stops, the
//! `tests` directory is copied to `/tests`, `bash /tests/test.sh` runs in the
//! image's working directory, and the task is solved when the script wrote 1
//! to `/logs/verifier/reward.txt`. The tests reach the container only then,
//! so the agent cannot read them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::bench::{BenchAdapter, Task, TaskLimits};
use crate::sandbox::{ExecRequest, Sandbox};
use crate::{Error, Result};

/// Where the benchmark's tests expect to find themselves.
const TESTS_DIR: &str = "/tests";
/// Where the tests write their verdict.
const VERIFIER_DIR: &str = "/logs/verifier";
const REWARD_FILE: &str = "/logs/verifier/reward.txt";

/// How long the tests may run when the task does not say.
const DEFAULT_VERIFIER_TIMEOUT: Duration = Duration::from_secs(900);

/// The parts of `task.toml` the adapter uses. Other keys are ignored.
#[derive(Debug, Default, Deserialize)]
struct TaskToml {
    #[serde(default)]
    agent: AgentToml,
    #[serde(default)]
    verifier: VerifierToml,
    #[serde(default)]
    environment: EnvironmentToml,
}

#[derive(Debug, Default, Deserialize)]
struct AgentToml {
    timeout_sec: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct VerifierToml {
    timeout_sec: Option<f64>,
    /// Environment variables for the tests.
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct EnvironmentToml {
    docker_image: Option<String>,
    cpus: Option<f64>,
    memory_mb: Option<u64>,
    allow_internet: Option<bool>,
}

/// A time limit from `task.toml`. `None` for a value that is no length of
/// time: negative, zero or not a number.
fn seconds(value: Option<f64>) -> Option<Duration> {
    value
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .map(Duration::from_secs_f64)
}

/// What scoring needs to know about one task.
#[derive(Debug, Clone)]
struct Verifier {
    /// The task's `tests` directory on the host.
    tests: PathBuf,
    timeout: Duration,
    env: Vec<(String, String)>,
}

/// The tasks of one Terminal-Bench 2 dataset directory.
#[derive(Debug, Clone)]
pub struct TerminalBench {
    tasks: Vec<Task>,
    verifiers: HashMap<String, Verifier>,
}

impl TerminalBench {
    pub const NAME: &'static str = "terminal-bench";

    /// Reads every task directory in `dir`: each directory that holds a
    /// `task.toml`. Tasks are ordered by id, which is the directory name.
    pub fn load(dir: &Path) -> Result<Self> {
        let io = |error: std::io::Error| Error::Io(format!("{}: {error}", dir.display()));
        let mut tasks = Vec::new();
        let mut verifiers = HashMap::new();
        for entry in std::fs::read_dir(dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            let Some(id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !path.join("task.toml").is_file() {
                continue;
            }
            let (task, verifier) = load_task(id, &path)?;
            verifiers.insert(task.id.clone(), verifier);
            tasks.push(task);
        }
        if tasks.is_empty() {
            return Err(Error::Config(format!(
                "no task directories in {}: each task is a directory with a task.toml",
                dir.display()
            )));
        }
        tasks.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Self { tasks, verifiers })
    }
}

/// Reads one task directory.
fn load_task(id: &str, dir: &Path) -> Result<(Task, Verifier)> {
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read_to_string(&path)
            .map_err(|error| Error::Io(format!("{}: {error}", path.display())))
    };
    let toml: TaskToml = toml::from_str(&read("task.toml")?)
        .map_err(|error| Error::Config(format!("task {id}: task.toml: {error}")))?;
    let instruction = read("instruction.md")?;
    if instruction.trim().is_empty() {
        return Err(Error::Config(format!("task {id}: instruction.md is empty")));
    }
    let image = toml
        .environment
        .docker_image
        .filter(|image| !image.trim().is_empty())
        .ok_or_else(|| {
            Error::Config(format!(
                "task {id}: task.toml names no environment.docker_image, \
                 and building an image from the task's Dockerfile is not supported"
            ))
        })?;
    let tests = dir.join("tests");
    if !tests.join("test.sh").is_file() {
        return Err(Error::Config(format!("task {id}: no tests/test.sh")));
    }
    let task = Task {
        id: id.to_string(),
        instruction,
        image,
        limits: TaskLimits {
            cpus: toml.environment.cpus,
            memory_mb: toml.environment.memory_mb,
            network: toml.environment.allow_internet,
            agent_timeout: seconds(toml.agent.timeout_sec),
        },
    };
    let verifier = Verifier {
        tests,
        timeout: seconds(toml.verifier.timeout_sec).unwrap_or(DEFAULT_VERIFIER_TIMEOUT),
        env: toml.verifier.env.into_iter().collect(),
    };
    Ok((task, verifier))
}

/// Every file under `dir`, as a path relative to it, in a fixed order.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let full = dir.join(&relative);
        let io = |error: std::io::Error| Error::Io(format!("{}: {error}", full.display()));
        for entry in std::fs::read_dir(&full).map_err(io)? {
            let entry = entry.map_err(io)?;
            let path = relative.join(entry.file_name());
            if entry.file_type().map_err(io)?.is_dir() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The last lines of what the tests printed, for an error message.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(5)..].join(" | ")
}

#[async_trait]
impl BenchAdapter for TerminalBench {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn tasks(&self) -> Result<Vec<Task>> {
        Ok(self.tasks.clone())
    }

    /// Copies the tests in, runs them and reads the reward they wrote.
    ///
    /// `Err` when the tests left no reward: the task cannot be scored, which
    /// is not the same as not solved.
    async fn score(&self, task: &Task, sandbox: &dyn Sandbox) -> Result<bool> {
        let verifier = self
            .verifiers
            .get(&task.id)
            .ok_or_else(|| Error::Config(format!("no task named {}", task.id)))?;
        let run = |argv: Vec<String>, env: Vec<(String, String)>, timeout: Duration| {
            sandbox.exec(ExecRequest {
                argv,
                cwd: None,
                env,
                timeout: Some(timeout),
            })
        };

        // A reward the agent left behind must not count.
        let fresh =
            format!("rm -rf {VERIFIER_DIR} {TESTS_DIR} && mkdir -p {VERIFIER_DIR} {TESTS_DIR}");
        let made = run(
            vec!["sh".into(), "-c".into(), fresh],
            vec![],
            Duration::from_secs(60),
        )
        .await?;
        if made.exit_code != 0 {
            return Err(Error::Sandbox(format!(
                "task {}: cannot make {TESTS_DIR}: {}",
                task.id,
                tail(&made.stderr)
            )));
        }
        for relative in files_under(&verifier.tests)? {
            let source = verifier.tests.join(&relative);
            let bytes = std::fs::read(&source)
                .map_err(|error| Error::Io(format!("{}: {error}", source.display())))?;
            sandbox
                .write_file(&Path::new(TESTS_DIR).join(&relative), &bytes)
                .await?;
        }

        let tests = run(
            vec!["bash".into(), format!("{TESTS_DIR}/test.sh")],
            verifier.env.clone(),
            verifier.timeout,
        )
        .await?;
        let reward = sandbox
            .read_file(Path::new(REWARD_FILE))
            .await
            .map_err(|_| {
                Error::Sandbox(format!(
                    "task {}: the tests wrote no reward (exit code {}): {}",
                    task.id,
                    tests.exit_code,
                    tail(&format!("{}\n{}", tests.stdout, tests.stderr))
                ))
            })?;
        let reward = String::from_utf8_lossy(&reward);
        let reward: f64 = reward.trim().parse().map_err(|_| {
            Error::Sandbox(format!(
                "task {}: the reward is not a number: {}",
                task.id,
                reward.trim()
            ))
        })?;
        Ok(reward >= 1.0)
    }
}
