//! The toolbox from the harness's side: the connection, and a real
//! container that works through a toolbox.
//!
//! The connection tests run the toolbox's own request loop in this process.
//! The container tests need a Docker engine and built toolbox binaries:
//! `MILYAN_TOOLBOX_DIR` names their directory (`scripts/build-toolbox.sh`
//! makes it). Without either they skip themselves; with
//! `MILYAN_REQUIRE_DOCKER=1`, as in CI, a missing one is a failure.

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use milyan_toolbox_protocol::{Bytes, Op, Outcome, PROTOCOL_VERSION, Request, Response};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::runtime::Handle;

use milyan::Error;
use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::docker::{DockerDriver, DockerOptions, Layout, container_name, toolbox_args};
use milyan::sandbox::toolbox::{Stopped, TOOLBOX_PATH, Toolbox, binary_path};
use milyan::sandbox::{ExecRequest, SandboxDriver, SandboxSpec};

/// Lets the toolbox's blocking loop read and write an async stream.
struct Blocking<T>(T, Handle);

impl<T: AsyncRead + Unpin> Read for Blocking<T> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.1.block_on(self.0.read(buffer))
    }
}

impl<T: AsyncWrite + Unpin> Write for Blocking<T> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.1.block_on(self.0.write(bytes))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.1.block_on(self.0.flush())
    }
}

/// A connection to a toolbox that runs on a thread of this process.
fn in_process() -> Toolbox {
    let (harness_end, toolbox_end) = tokio::io::duplex(64 * 1024);
    let (from_toolbox, to_toolbox) = tokio::io::split(harness_end);
    let (requests, answers) = tokio::io::split(toolbox_end);
    let handle = Handle::current();
    std::thread::spawn(move || {
        let input = BufReader::new(Blocking(requests, handle.clone()));
        let _ = milyan_toolbox::serve(input, Blocking(answers, handle));
    });
    Toolbox::connect(from_toolbox, to_toolbox)
}

fn shell(script: &str) -> Op {
    Op::Exec {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout_ms: Some(30_000),
    }
}

fn stdout(outcome: Result<Outcome, Stopped>) -> String {
    match outcome {
        Ok(Outcome::Exec { stdout, .. }) => stdout,
        other => panic!("not the answer to a program: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_made_at_once_each_get_their_own_answer() {
    let toolbox = Arc::new(in_process());
    toolbox.hello().await.expect("same protocol version");

    // The slow one is asked first and answered last.
    let started = Instant::now();
    let slow = tokio::spawn({
        let toolbox = Arc::clone(&toolbox);
        async move { toolbox.request(shell("sleep 1; echo slow")).await }
    });
    let mut fast = Vec::new();
    for number in 0..20 {
        let toolbox = Arc::clone(&toolbox);
        fast.push(tokio::spawn(async move {
            toolbox.request(shell(&format!("echo {number}"))).await
        }));
    }
    for (number, task) in fast.into_iter().enumerate() {
        assert_eq!(stdout(task.await.expect("joins")), format!("{number}\n"));
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the slow one held the others up"
    );
    assert_eq!(stdout(slow.await.expect("joins")), "slow\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_go_through_the_connection_unchanged() {
    let toolbox = in_process();
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("a/b.bin").to_string_lossy().into_owned();
    let content = Bytes((0..=255).collect());
    let written = toolbox
        .request(Op::Write {
            path: path.clone(),
            content: content.clone(),
        })
        .await;
    assert_eq!(written, Ok(Outcome::Written));
    assert_eq!(
        toolbox.request(Op::Read { path }).await,
        Ok(Outcome::File { content })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_nobody_waits_for_any_more_is_stopped_on_request() {
    let toolbox = in_process();
    let dir = TempDir::new().expect("temp dir");
    let late = dir.path().join("late");
    // What the session's time limit does: the request is dropped.
    let asked = toolbox.request(shell(&format!("sleep 2; touch {}", late.display())));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), asked)
            .await
            .is_err()
    );

    toolbox.stop_all().await.expect("stops");

    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!late.exists(), "the command went on");
    // The connection still works.
    assert_eq!(stdout(toolbox.request(shell("echo hi")).await), "hi\n");
}

/// A stand-in toolbox: answers the first request with `answer`, then ends.
fn one_answer_then_gone(answer: impl Fn(u64) -> String + Send + 'static) -> Toolbox {
    let (harness_end, toolbox_end) = tokio::io::duplex(64 * 1024);
    let (from_toolbox, to_toolbox) = tokio::io::split(harness_end);
    tokio::spawn(async move {
        let (requests, mut answers) = tokio::io::split(toolbox_end);
        let mut lines = tokio::io::BufReader::new(requests).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let request: Request = serde_json::from_str(&line).expect("a request");
            let _ = answers.write_all(answer(request.id).as_bytes()).await;
        }
        // Dropping both halves ends the connection.
    });
    Toolbox::connect(from_toolbox, to_toolbox)
}

fn line(response: &Response) -> String {
    format!("{}\n", serde_json::to_string(response).expect("serialises"))
}

#[tokio::test]
async fn a_toolbox_that_ends_fails_what_waits_and_everything_after() {
    let toolbox = one_answer_then_gone(|id| {
        line(&Response {
            id,
            outcome: Outcome::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        })
    });
    assert!(!toolbox.stopped());
    toolbox.hello().await.expect("answers once");

    assert_eq!(toolbox.request(shell("echo hi")).await, Err(Stopped));
    assert!(toolbox.stopped());
    assert_eq!(toolbox.request(Op::Hello).await, Err(Stopped));
    // The warning about it is due once.
    assert!(toolbox.first_report());
    assert!(!toolbox.first_report());
}

#[tokio::test]
async fn another_protocol_version_is_refused_with_what_to_do() {
    let toolbox = one_answer_then_gone(|id| {
        line(&Response {
            id,
            outcome: Outcome::Hello {
                protocol_version: PROTOCOL_VERSION + 1,
            },
        })
    });
    let error = toolbox.hello().await.expect_err("versions differ");
    let text = error.to_string();
    assert!(
        text.contains(&format!("protocol {}", PROTOCOL_VERSION + 1))
            && text.contains("build both from one source tree"),
        "{text}"
    );
}

#[tokio::test]
async fn a_line_that_is_no_answer_ends_the_connection() {
    let toolbox = one_answer_then_gone(|_| "Segmentation fault\n".to_string());
    assert!(toolbox.hello().await.is_err());
    assert!(toolbox.stopped());
}

#[test]
fn the_toolbox_is_started_as_the_container_itself_would_start_a_command() {
    // No --user, --workdir or --env: the container's own apply.
    assert_eq!(
        toolbox_args("milyan-s-1"),
        ["exec", "--interactive", "milyan-s-1", TOOLBOX_PATH, "serve"]
    );
    assert_eq!(
        binary_path(Path::new("/opt/toolbox"), "arm64"),
        Path::new("/opt/toolbox/milyan-toolbox-arm64")
    );
}

// ---- real containers ----

/// Small, and has `sh`.
const IMAGE: &str = "alpine:3.20";

fn spec(session: &str) -> SandboxSpec {
    SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new(session),
        image: IMAGE.into(),
    }
}

/// The directory with the toolbox binaries, when a Docker engine answers
/// and the environment names one. Panics instead of saying no when the
/// environment says both must be there.
fn toolbox_dir() -> Option<PathBuf> {
    let required = std::env::var("MILYAN_REQUIRE_DOCKER").is_ok();
    let engine = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    let dir = std::env::var("MILYAN_TOOLBOX_DIR").ok().map(PathBuf::from);
    if !engine || dir.is_none() {
        assert!(
            !required,
            "MILYAN_REQUIRE_DOCKER is set; engine answers: {engine}, MILYAN_TOOLBOX_DIR: {dir:?}"
        );
        eprintln!("skipped: needs a Docker engine and MILYAN_TOOLBOX_DIR");
        return None;
    }
    dir
}

fn with_toolbox(dir: &Path, layout: Layout) -> DockerOptions {
    DockerOptions {
        layout,
        toolbox_dir: Some(dir.to_path_buf()),
        ..DockerOptions::default()
    }
}

fn sh(script: &str, timeout: Option<u64>) -> ExecRequest {
    ExecRequest {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout: timeout.map(Duration::from_secs),
    }
}

fn listed(name: &str) -> bool {
    let output = Command::new("docker")
        .args([
            "ps",
            "--all",
            "--quiet",
            "--filter",
            &format!("name=^{name}$"),
        ])
        .output()
        .expect("docker ps runs");
    !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

/// Prints the command line of the process that started the script: the
/// toolbox when the command went through it.
const PARENT: &str = "tr '\\0' ' ' < /proc/$PPID/cmdline";

#[tokio::test]
async fn a_real_container_works_through_its_toolbox() {
    let Some(toolbox) = toolbox_dir() else {
        return;
    };
    let dir = TempDir::new().expect("temp dir");
    let session = "it-toolbox";
    let sandbox = DockerDriver::new(dir.path(), with_toolbox(&toolbox, Layout::Workspace))
        .create(&spec(session))
        .await
        .expect("container and toolbox start");
    let name = container_name(&spec(session));

    // The toolbox started the command, in the workspace, as the person
    // running the harness and not as root.
    let output = sandbox
        .exec(sh(&format!("{PARENT}; echo; pwd; id -u"), Some(30)))
        .await
        .expect("runs");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
    let lines: Vec<&str> = output.stdout.lines().collect();
    assert_eq!(lines[0].trim(), format!("{TOOLBOX_PATH} serve"));
    assert_eq!(lines[1], "/workspace");
    assert_ne!(lines[2], "0");

    // Exit code, stderr, directory and variables of one command.
    sandbox
        .write_file(Path::new("sub/dir/new.txt"), b"written through the toolbox")
        .await
        .expect("writes");
    let output = sandbox
        .exec(ExecRequest {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo $GREETING; ls; echo oops >&2; exit 3".into(),
            ],
            cwd: Some("sub/dir".into()),
            env: vec![("GREETING".into(), "hello there".into())],
            timeout: Some(Duration::from_secs(30)),
        })
        .await
        .expect("runs");
    assert_eq!(
        (
            output.exit_code,
            output.stdout.as_str(),
            output.stderr.as_str()
        ),
        (3, "hello there\nnew.txt\n", "oops\n")
    );

    // Files: on the host through the mount, bytes unchanged, errors named,
    // and nothing outside the workspace.
    assert_eq!(
        std::fs::read(dir.path().join("sub/dir/new.txt")).expect("on the host"),
        b"written through the toolbox"
    );
    let bytes: Vec<u8> = (0..=255).collect();
    sandbox
        .write_file(Path::new("bytes.bin"), &bytes)
        .await
        .expect("writes");
    assert_eq!(
        sandbox.read_file(Path::new("bytes.bin")).await.as_deref(),
        Ok(bytes.as_slice())
    );
    assert!(matches!(
        sandbox.read_file(Path::new("missing.txt")).await,
        Err(Error::Sandbox(message)) if message.starts_with("cannot read missing.txt:")
    ));
    assert!(sandbox.read_file(Path::new("/etc/passwd")).await.is_err());

    // A file too large for one message still goes both ways.
    let large = vec![b'x'; 5 * 1024 * 1024];
    sandbox
        .write_file(Path::new("large.bin"), &large)
        .await
        .expect("writes");
    let back = sandbox
        .read_file(Path::new("large.bin"))
        .await
        .expect("reads");
    assert!(back == large, "{} bytes came back", back.len());

    // A program that is not in the image is an answer, as from a shell.
    let output = sandbox
        .exec(ExecRequest {
            argv: vec!["no-such-program".into()],
            cwd: None,
            env: vec![],
            timeout: Some(Duration::from_secs(30)),
        })
        .await
        .expect("answers");
    assert_eq!(output.exit_code, 127);

    // Past its limit a command is ended with what it started.
    let started = Instant::now();
    let output = sandbox
        .exec(sh("(sleep 4; touch still-alive) & sleep 60", Some(1)))
        .await
        .expect("answers");
    assert_eq!(
        (output.exit_code, output.stderr.as_str()),
        (124, "timed out after 1 s")
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!dir.path().join("still-alive").exists());

    // Resource use is still reported.
    let stats = sandbox.stats().await.expect("stats");
    assert!(stats.memory_bytes > 0 && stats.cpu_millis > 0, "{stats:?}");

    sandbox.destroy().await.expect("removes");
    assert!(!listed(&name));
}

#[tokio::test]
async fn a_session_goes_on_when_its_toolbox_dies() {
    let Some(toolbox) = toolbox_dir() else {
        return;
    };
    let dir = TempDir::new().expect("temp dir");
    let session = "it-toolbox-dies";
    let sandbox = DockerDriver::new(dir.path(), with_toolbox(&toolbox, Layout::Workspace))
        .create(&spec(session))
        .await
        .expect("container and toolbox start");

    // The command ends the toolbox that runs it. What it did is unknown to
    // the harness, so the call fails instead of running a second time.
    let killed = sandbox
        .exec(sh(
            "echo once >> runs.txt; kill -KILL $PPID; sleep 5",
            Some(30),
        ))
        .await;
    assert!(
        matches!(&killed, Err(Error::Sandbox(message)) if message.contains("toolbox stopped")),
        "{killed:?}"
    );

    // The next command and the files work, without the toolbox.
    let output = sandbox
        .exec(sh(&format!("{PARENT}; echo; cat runs.txt"), Some(30)))
        .await
        .expect("runs");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
    assert!(!output.stdout.contains(TOOLBOX_PATH), "{}", output.stdout);
    assert!(output.stdout.ends_with("\nonce\n"), "{}", output.stdout);
    sandbox
        .write_file(Path::new("after.txt"), b"still works")
        .await
        .expect("writes");
    assert_eq!(
        sandbox.read_file(Path::new("after.txt")).await.as_deref(),
        Ok(b"still works".as_slice())
    );
    sandbox.destroy().await.expect("removes");
}

#[tokio::test]
async fn the_toolbox_runs_in_an_image_as_the_image_sets_things_up() {
    let Some(toolbox) = toolbox_dir() else {
        return;
    };
    let unused = TempDir::new().expect("temp dir");
    let session = "it-toolbox-image";
    let sandbox = DockerDriver::new(unused.path(), with_toolbox(&toolbox, Layout::Image))
        .create(&spec(session))
        .await
        .expect("container and toolbox start");

    // The image's user (root in alpine) and working directory (/).
    let output = sandbox
        .exec(sh(&format!("{PARENT}; echo; pwd; id -u"), Some(30)))
        .await
        .expect("runs");
    let lines: Vec<&str> = output.stdout.lines().collect();
    assert_eq!(lines[0].trim(), format!("{TOOLBOX_PATH} serve"));
    assert_eq!((lines[1], lines[2]), ("/", "0"));

    // Any path, and a relative one starts at the working directory.
    sandbox
        .write_file(Path::new("opt/notes/a.txt"), b"relative")
        .await
        .expect("writes");
    assert_eq!(
        sandbox
            .read_file(Path::new("/opt/notes/a.txt"))
            .await
            .as_deref(),
        Ok(b"relative".as_slice())
    );
    sandbox.destroy().await.expect("removes");
}

#[tokio::test]
async fn a_missing_toolbox_binary_is_reported_and_leaves_nothing_behind() {
    let Some(_) = toolbox_dir() else {
        return;
    };
    let dir = TempDir::new().expect("temp dir");
    let empty = TempDir::new().expect("temp dir");
    let session = "it-toolbox-missing";
    let result = DockerDriver::new(dir.path(), with_toolbox(empty.path(), Layout::Workspace))
        .create(&spec(session))
        .await;
    let Err(Error::Sandbox(message)) = result else {
        panic!("a start without a toolbox binary must fail");
    };
    assert!(
        message.starts_with("no toolbox for ") && message.contains("scripts/build-toolbox.sh"),
        "{message}"
    );
    assert!(!listed(&container_name(&spec(session))));
}

#[tokio::test]
async fn a_dropped_command_is_stopped_inside_the_container_through_the_toolbox() {
    let Some(toolbox) = toolbox_dir() else {
        return;
    };
    let dir = TempDir::new().expect("temp dir");
    let sandbox = DockerDriver::new(dir.path(), with_toolbox(&toolbox, Layout::Workspace))
        .create(&spec("it-toolbox-stop"))
        .await
        .expect("container and toolbox start");
    let asked = sandbox.exec(sh("echo up > up; sleep 61", Some(60)));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), asked)
            .await
            .is_err()
    );
    assert!(dir.path().join("up").exists());

    sandbox.stop_commands().await.expect("stops");

    let left = sandbox
        .exec(sh("ps -o args | grep -c '[s]leep 61'", Some(30)))
        .await
        .expect("runs");
    sandbox.destroy().await.expect("removes");
    assert_eq!(left.stdout, "0\n");
}
