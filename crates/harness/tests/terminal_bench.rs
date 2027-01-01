//! The Terminal-Bench adapter: reading a dataset directory, scoring against
//! a sandbox that records what it is asked, how a task's image and limits
//! reach the sandbox, and one task in a real container when a Docker engine
//! is there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;

use milyan::Error;
use milyan::bench::adapters::TerminalBench;
use milyan::bench::{BenchAdapter, Task, TaskLimits};
use milyan::engine::session::Silent;
use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::docker::{DockerDriver, DockerOptions, Layout, Network};
use milyan::sandbox::{
    ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec,
};
use milyan::wiring::Wiring;

const TASK_TOML: &str = r#"schema_version = "1.1"

[task]
name = "terminal-bench/answer"

[metadata]
difficulty = "easy"

[verifier]
timeout_sec = 120.0

[agent]
timeout_sec = 900.0

[environment]
build_timeout_sec = 600.0
docker_image = "debian:12-slim"
cpus = 1
memory_mb = 2048
allow_internet = true

[verifier.env]
EXPECTED = "done"
"#;

/// Solved when `/app/answer.txt` holds the expected word.
const TEST_SH: &str = r#"#!/bin/bash
if [ "$(cat /app/answer.txt 2>/dev/null)" = "$EXPECTED" ] && [ -f /tests/data/extra.txt ]; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
"#;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("has a parent")).expect("makes the directory");
    std::fs::write(path, text).expect("writes");
}

/// Writes one task directory, complete.
fn task_dir(dataset: &Path, id: &str, toml: &str) -> PathBuf {
    let dir = dataset.join(id);
    write(&dir.join("task.toml"), toml);
    write(
        &dir.join("instruction.md"),
        "Write done to /app/answer.txt.\n",
    );
    write(&dir.join("tests/test.sh"), TEST_SH);
    write(&dir.join("tests/data/extra.txt"), "extra\n");
    write(
        &dir.join("solution/solve.sh"),
        "echo done > /app/answer.txt\n",
    );
    dir
}

fn tasks(adapter: &TerminalBench) -> Vec<Task> {
    futures::executor::block_on(adapter.tasks()).expect("lists")
}

#[test]
fn tasks_are_read_from_task_directories_in_id_order() {
    let dataset = TempDir::new().expect("temp dir");
    task_dir(dataset.path(), "b-answer", TASK_TOML);
    // Only what the task needs is required of task.toml.
    task_dir(
        dataset.path(),
        "a-bare",
        "[environment]\ndocker_image = \"alpine:3.20\"\n",
    );
    // Not a task: no task.toml.
    write(&dataset.path().join("docs/README.md"), "notes");
    write(&dataset.path().join("LICENSE"), "text");

    let adapter = TerminalBench::load(dataset.path()).expect("loads");
    assert_eq!(adapter.name(), "terminal-bench");
    assert_eq!(
        tasks(&adapter),
        [
            Task {
                id: "a-bare".into(),
                instruction: "Write done to /app/answer.txt.\n".into(),
                image: "alpine:3.20".into(),
                limits: TaskLimits::default(),
            },
            Task {
                id: "b-answer".into(),
                instruction: "Write done to /app/answer.txt.\n".into(),
                image: "debian:12-slim".into(),
                limits: TaskLimits {
                    cpus: Some(1.0),
                    memory_mb: Some(2048),
                    network: Some(true),
                    agent_timeout: Some(Duration::from_secs(900)),
                },
            },
        ]
    );
}

#[test]
fn a_dataset_that_cannot_run_is_refused() {
    let message = |dataset: &Path| match TerminalBench::load(dataset) {
        Err(Error::Config(message)) => message,
        other => panic!("expected a config error, got {other:?}"),
    };

    let empty = TempDir::new().expect("temp dir");
    assert!(message(empty.path()).starts_with("no task directories in "));

    let no_image = TempDir::new().expect("temp dir");
    task_dir(no_image.path(), "t", "[environment]\ncpus = 1\n");
    assert!(
        message(no_image.path()).starts_with("task t: task.toml names no environment.docker_image")
    );

    let bad_toml = TempDir::new().expect("temp dir");
    task_dir(bad_toml.path(), "t", "[environment\n");
    assert!(message(bad_toml.path()).starts_with("task t: task.toml: "));

    let no_tests = TempDir::new().expect("temp dir");
    let dir = task_dir(no_tests.path(), "t", TASK_TOML);
    std::fs::remove_file(dir.join("tests/test.sh")).expect("removes");
    assert_eq!(message(no_tests.path()), "task t: no tests/test.sh");

    let blank = TempDir::new().expect("temp dir");
    let dir = task_dir(blank.path(), "t", TASK_TOML);
    write(&dir.join("instruction.md"), "  \n");
    assert_eq!(message(blank.path()), "task t: instruction.md is empty");

    let no_instruction = TempDir::new().expect("temp dir");
    let dir = task_dir(no_instruction.path(), "t", TASK_TOML);
    std::fs::remove_file(dir.join("instruction.md")).expect("removes");
    assert!(matches!(
        TerminalBench::load(no_instruction.path()),
        Err(Error::Io(message)) if message.contains("instruction.md")
    ));
}

/// A sandbox that records what it is asked. The tests "write" the reward
/// it was given, if any, when `test.sh` runs.
#[derive(Default)]
struct Recording {
    reward: Option<&'static str>,
    execs: Mutex<Vec<ExecRequest>>,
    files: Mutex<HashMap<PathBuf, Vec<u8>>>,
}

#[async_trait]
impl Sandbox for Recording {
    async fn exec(&self, request: ExecRequest) -> milyan::Result<ExecOutput> {
        let is_tests = request.argv.first().map(String::as_str) == Some("bash");
        self.execs.lock().expect("lock").push(request);
        if is_tests && let Some(reward) = self.reward {
            self.files
                .lock()
                .expect("lock")
                .insert("/logs/verifier/reward.txt".into(), reward.into());
        }
        Ok(ExecOutput {
            exit_code: if is_tests { 3 } else { 0 },
            stdout: if is_tests {
                "collected 2 items\n\n1 failed\n".into()
            } else {
                String::new()
            },
            stderr: String::new(),
        })
    }
    async fn read_file(&self, path: &Path) -> milyan::Result<Vec<u8>> {
        self.files
            .lock()
            .expect("lock")
            .get(path)
            .cloned()
            .ok_or_else(|| Error::Sandbox(format!("cannot read {}", path.display())))
    }
    async fn write_file(&self, path: &Path, contents: &[u8]) -> milyan::Result<()> {
        self.files
            .lock()
            .expect("lock")
            .insert(path.to_path_buf(), contents.to_vec());
        Ok(())
    }
    async fn stop_commands(&self) -> milyan::Result<()> {
        Ok(())
    }
    async fn stats(&self) -> milyan::Result<ResourceStats> {
        Ok(ResourceStats::default())
    }
    async fn destroy(&self) -> milyan::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn scoring_copies_the_tests_in_runs_them_and_reads_the_reward() {
    let dataset = TempDir::new().expect("temp dir");
    task_dir(dataset.path(), "answer", TASK_TOML);
    let adapter = TerminalBench::load(dataset.path()).expect("loads");
    let task = &tasks(&adapter)[0];

    let sandbox = Recording {
        reward: Some("1\n"),
        ..Recording::default()
    };
    // Nothing to set up: the image holds the task's files.
    adapter.prepare(task, &sandbox).await.expect("prepares");
    assert!(sandbox.execs.lock().expect("lock").is_empty());

    assert_eq!(adapter.score(task, &sandbox).await, Ok(true));

    let execs = sandbox.execs.lock().expect("lock").clone();
    assert_eq!(execs.len(), 2);
    // First a clean start, so a reward the agent left does not count.
    assert_eq!(
        execs[0].argv,
        [
            "sh",
            "-c",
            "rm -rf /logs/verifier /tests && mkdir -p /logs/verifier /tests"
        ]
    );
    // Then the tests, in the image's working directory, with the task's
    // environment and time limit.
    assert_eq!(
        execs[1],
        ExecRequest {
            argv: vec!["bash".into(), "/tests/test.sh".into()],
            cwd: None,
            env: vec![("EXPECTED".into(), "done".into())],
            timeout: Some(Duration::from_secs(120)),
        }
    );
    // Every file of the tests directory went in, and nothing else of the
    // task: not the solution.
    let files = sandbox.files.lock().expect("lock");
    let mut written: Vec<&Path> = files.keys().map(PathBuf::as_path).collect();
    written.sort();
    assert_eq!(
        written,
        [
            Path::new("/logs/verifier/reward.txt"),
            Path::new("/tests/data/extra.txt"),
            Path::new("/tests/test.sh"),
        ]
    );
    assert_eq!(files[Path::new("/tests/test.sh")], TEST_SH.as_bytes());
}

#[tokio::test]
async fn only_a_reward_of_one_is_solved_and_no_reward_is_an_error() {
    let dataset = TempDir::new().expect("temp dir");
    task_dir(dataset.path(), "answer", TASK_TOML);
    let adapter = TerminalBench::load(dataset.path()).expect("loads");
    let task = &tasks(&adapter)[0];
    let score = async |reward: Option<&'static str>| {
        let sandbox = Recording {
            reward,
            ..Recording::default()
        };
        adapter.score(task, &sandbox).await
    };

    assert_eq!(score(Some("1")).await, Ok(true));
    assert_eq!(score(Some("1.0\n")).await, Ok(true));
    assert_eq!(score(Some("0\n")).await, Ok(false));
    assert_eq!(score(Some("0.5\n")).await, Ok(false));
    assert_eq!(
        score(Some("yes\n")).await,
        Err(Error::Sandbox(
            "task answer: the reward is not a number: yes".into()
        ))
    );
    // The tests crashed before they could judge: not the same as not solved.
    assert_eq!(
        score(None).await,
        Err(Error::Sandbox(
            "task answer: the tests wrote no reward (exit code 3): collected 2 items | 1 failed"
                .into()
        ))
    );
}

/// Writes a config with the given sandbox driver and a policy that allows
/// that driver and the given hosts.
fn wiring(dir: &Path, driver: &str, allow_hosts: &str) -> Wiring {
    let policy = include_str!("../policies/benchmark.yaml")
        .replace(
            "allowedDrivers: [docker, kubernetes]",
            "allowedDrivers: [local, docker]",
        )
        .replace("allowHosts: []", &format!("allowHosts: {allow_hosts}"));
    assert!(policy.contains(&format!("allowHosts: {allow_hosts}")));
    write(&dir.join("policy.yaml"), &policy);
    write(
        &dir.join("config.yaml"),
        &format!(
            "tenant: local
policy: policy.yaml
models:
  - name: main
    dialect: openai
    baseUrl: http://127.0.0.1:9/v1
    apiKeyRef: MILYAN_TEST_KEY_NOT_SET
    model: test-model
sandbox:
  driver: {driver}
  image: alpine:3.20
"
        ),
    );
    Wiring::load(&dir.join("config.yaml"), "main").expect("loads")
}

#[tokio::test]
async fn a_task_with_an_image_starts_only_where_it_can_run_as_the_benchmark_means() {
    let dataset = TempDir::new().expect("temp dir");
    task_dir(dataset.path(), "answer", TASK_TOML);
    let task = tasks(&TerminalBench::load(dataset.path()).expect("loads")).remove(0);
    let dir = TempDir::new().expect("temp dir");
    let refused = async |wiring: Wiring| match wiring
        .task_session(&task, dir.path(), Arc::new(Silent), 5)
        .await
    {
        Err(Error::Config(message)) => message,
        Err(other) => panic!("expected a config error, got {other:?}"),
        Ok(_) => panic!("expected a config error, and the session started"),
    };

    // The local sandbox has no images.
    assert_eq!(
        refused(wiring(dir.path(), "local", "[\"*\"]")).await,
        "task answer runs in its own image debian:12-slim: set sandbox.driver to docker or kubernetes"
    );
    // The task needs the internet for its tests; without it the score would
    // be wrong, so the run does not start.
    assert!(
        refused(wiring(dir.path(), "docker", "[]"))
            .await
            .starts_with("the task needs the internet and the policy allows no traffic")
    );
}

/// Whether a Docker engine answers. Panics instead of saying no when the
/// environment says an engine must be there.
fn docker_is_there() -> bool {
    let answers = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !answers {
        assert!(
            std::env::var("MILYAN_REQUIRE_DOCKER").is_err(),
            "MILYAN_REQUIRE_DOCKER is set and no Docker engine answers"
        );
        eprintln!("skipped: no Docker engine answers");
    }
    answers
}

fn sh(script: &str) -> ExecRequest {
    ExecRequest {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout: Some(Duration::from_secs(60)),
    }
}

#[tokio::test]
async fn a_task_is_scored_by_its_own_tests_in_a_container_from_its_image() {
    if !docker_is_there() {
        return;
    }
    let dataset = TempDir::new().expect("temp dir");
    task_dir(dataset.path(), "answer", TASK_TOML);
    let adapter = TerminalBench::load(dataset.path()).expect("loads");
    let task = &tasks(&adapter)[0];

    let unused = TempDir::new().expect("temp dir");
    let driver = DockerDriver::new(
        unused.path(),
        DockerOptions {
            layout: Layout::Image,
            ..DockerOptions::default()
        },
    );
    let sandbox = driver
        .create(&SandboxSpec {
            tenant: TenantId::new("tenant-a"),
            session: SessionId::new("it-terminal-bench"),
            image: task.image.clone(),
        })
        .await
        .expect("starts");

    // The container is the image's own: its user, its working directory,
    // and no directory of the host.
    let output = sandbox
        .exec(sh("id -u; pwd; ls /workspace 2>&1 | grep -c 'No such file'; ls /tests 2>&1 | grep -c 'No such file'"))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "0\n/\n1\n1\n");

    // The agent did nothing yet, and left a reward of its own behind.
    sandbox
        .exec(sh(
            "mkdir -p /logs/verifier && echo 1 > /logs/verifier/reward.txt",
        ))
        .await
        .expect("runs");
    assert_eq!(adapter.score(task, sandbox.as_ref()).await, Ok(false));

    // The work the task asks for, through a path outside any workspace.
    sandbox
        .write_file(Path::new("/app/answer.txt"), b"done\n")
        .await
        .expect("writes");
    assert_eq!(
        sandbox
            .read_file(Path::new("/app/answer.txt"))
            .await
            .as_deref(),
        Ok(b"done\n".as_slice())
    );
    assert_eq!(adapter.score(task, sandbox.as_ref()).await, Ok(true));

    sandbox.destroy().await.expect("removed");
}

/// The adapter against the real dataset: every reference solution must be
/// scored as solved. Set `MILYAN_TERMINAL_BENCH_DIR` to a Terminal-Bench 2
/// checkout and `MILYAN_TERMINAL_BENCH_TASKS` to task ids separated by
/// commas; on a network that inspects TLS traffic, also
/// `MILYAN_TEST_CA_CERT` to a file with its certificate authority. Pulls large images and uses the network, so it does not run
/// otherwise.
#[tokio::test]
async fn reference_solutions_of_the_real_dataset_are_scored_as_solved() {
    let (Ok(dataset), Ok(ids)) = (
        std::env::var("MILYAN_TERMINAL_BENCH_DIR"),
        std::env::var("MILYAN_TERMINAL_BENCH_TASKS"),
    ) else {
        eprintln!("skipped: MILYAN_TERMINAL_BENCH_DIR and MILYAN_TERMINAL_BENCH_TASKS are not set");
        return;
    };
    let dataset = PathBuf::from(dataset);
    let adapter = TerminalBench::load(&dataset).expect("loads");
    let all = tasks(&adapter);
    let unused = TempDir::new().expect("temp dir");
    for id in ids.split(',') {
        let task = all
            .iter()
            .find(|task| task.id == id)
            .unwrap_or_else(|| panic!("no task named {id}"));
        let driver = DockerDriver::new(
            unused.path(),
            DockerOptions {
                network: Network::Open,
                memory_mb: task.limits.memory_mb,
                cpus: task.limits.cpus,
                layout: Layout::Image,
                ca_cert: std::env::var("MILYAN_TEST_CA_CERT").ok().map(PathBuf::from),
                // With the toolbox when the environment names one: proof that
                // it runs in the images of real tasks.
                toolbox_dir: std::env::var("MILYAN_TOOLBOX_DIR").ok().map(PathBuf::from),
            },
        );
        let sandbox = driver
            .create(&SandboxSpec {
                tenant: TenantId::new("tenant-a"),
                session: SessionId::new(format!("oracle-{id}")),
                image: task.image.clone(),
            })
            .await
            .expect("starts");

        // Untouched, the task is not solved.
        let before = adapter.score(task, sandbox.as_ref()).await;
        let solution = std::fs::read(dataset.join(id).join("solution/solve.sh")).expect("reads");
        sandbox
            .write_file(Path::new("/tmp/solve.sh"), &solution)
            .await
            .expect("writes");
        let solved = sandbox
            .exec(ExecRequest {
                argv: vec!["bash".into(), "/tmp/solve.sh".into()],
                cwd: None,
                env: vec![],
                timeout: Some(Duration::from_secs(1800)),
            })
            .await
            .expect("runs");
        let after = adapter.score(task, sandbox.as_ref()).await;
        sandbox.destroy().await.expect("removed");

        assert_eq!(before, Ok(false), "{id} before the solution");
        assert_eq!(solved.exit_code, 0, "{id}: {}", solved.stderr);
        assert_eq!(after, Ok(true), "{id} after the solution");
    }
}
