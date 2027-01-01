//! The toolbox, run in the test's own process: files, programs, the time
//! limit, and the request loop.

use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use milyan_toolbox::{CANNOT_START_EXIT_CODE, handle, serve};
use milyan_toolbox_protocol::{
    Bytes, MAX_FILE_BYTES, MAX_STREAM_BYTES, Op, Outcome, PROTOCOL_VERSION, Request, Response,
};
use tempfile::TempDir;

fn sh(script: &str, timeout_ms: Option<u64>) -> Op {
    Op::Exec {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout_ms,
    }
}

/// The parts of an answer to a program: exit code, stdout, stderr, timed out.
fn ran(outcome: Outcome) -> (i32, String, String, bool) {
    match outcome {
        Outcome::Exec {
            exit_code,
            stdout,
            stderr,
            timed_out,
        } => (exit_code, stdout, stderr, timed_out),
        other => panic!("not the answer to a program: {other:?}"),
    }
}

#[test]
fn a_file_is_written_with_its_directory_and_read_back_byte_for_byte() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("deep/er/data.bin");
    let path = path.to_str().expect("utf-8 path").to_string();
    // Not UTF-8, and with a line break: neither may change on the way.
    let content = Bytes(vec![0, 159, 146, 150, b'\n', 255]);

    let written = handle(Op::Write {
        path: path.clone(),
        content: content.clone(),
    });
    assert_eq!(written, Outcome::Written);
    assert_eq!(handle(Op::Read { path }), Outcome::File { content });
}

#[test]
fn a_file_that_is_not_there_is_a_failed_request() {
    let outcome = handle(Op::Read {
        path: "/no/such/file".into(),
    });
    assert!(matches!(outcome, Outcome::Failed { message } if message.contains("No such file")));
}

#[test]
fn a_file_past_the_limit_is_not_read() {
    let dir = TempDir::new().expect("temp dir");
    let at_limit = dir.path().join("at-limit");
    let past_limit = dir.path().join("past-limit");
    std::fs::write(&at_limit, vec![b'a'; MAX_FILE_BYTES as usize]).expect("writes");
    std::fs::write(&past_limit, vec![b'a'; MAX_FILE_BYTES as usize + 1]).expect("writes");
    let read = |path: &std::path::Path| {
        handle(Op::Read {
            path: path.to_str().expect("utf-8 path").into(),
        })
    };
    assert!(matches!(read(&at_limit), Outcome::File { .. }));
    assert_eq!(read(&past_limit), Outcome::TooLarge);
}

#[test]
fn a_program_gets_its_arguments_directory_and_variables() {
    let dir = TempDir::new().expect("temp dir");
    let dir_text = dir.path().canonicalize().expect("real path");
    let outcome = handle(Op::Exec {
        argv: vec![
            "sh".into(),
            "-c".into(),
            r#"pwd; echo "$GREETING"; echo "$1"; echo oops >&2; exit 3"#.into(),
            "sh".into(),
            "two words".into(),
        ],
        cwd: Some(dir_text.to_str().expect("utf-8 path").into()),
        env: vec![("GREETING".into(), "hello".into())],
        timeout_ms: Some(30_000),
    });
    let (exit_code, stdout, stderr, timed_out) = ran(outcome);
    assert_eq!(exit_code, 3);
    assert_eq!(
        stdout,
        format!("{}\nhello\ntwo words\n", dir_text.display())
    );
    assert_eq!(stderr, "oops\n");
    assert!(!timed_out);
}

#[test]
fn a_program_that_does_not_exist_is_an_answer_not_a_failure() {
    let (exit_code, stdout, stderr, _) = ran(handle(Op::Exec {
        argv: vec!["no-such-program-anywhere".into()],
        cwd: None,
        env: vec![],
        timeout_ms: None,
    }));
    assert_eq!(exit_code, CANNOT_START_EXIT_CODE);
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("cannot start no-such-program-anywhere:"));
}

#[test]
fn at_the_time_limit_the_program_goes_with_what_it_started() {
    let dir = TempDir::new().expect("temp dir");
    let marker = dir.path().join("still-alive");
    // The shell starts a second process, which would write the marker
    // after the limit if it were left running.
    let script = format!(
        "(sleep 3; touch {}) & echo started; sleep 60",
        marker.display()
    );
    let started = Instant::now();
    let (_, stdout, _, timed_out) = ran(handle(sh(&script, Some(500))));
    assert!(timed_out);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // What it printed before the limit is not lost.
    assert_eq!(stdout, "started\n");
    std::thread::sleep(Duration::from_secs(4));
    assert!(!marker.exists(), "the second process outlived the limit");
}

#[test]
fn a_program_that_ignores_the_request_to_end_is_forced() {
    let started = Instant::now();
    let script = "trap '' TERM; while true; do sleep 1; done";
    let (exit_code, _, _, timed_out) = ran(handle(sh(script, Some(300))));
    assert!(timed_out);
    // A signal ended it: no exit code.
    assert_eq!(exit_code, -1);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(9),
        "{took:?}"
    );
}

#[test]
fn the_answer_does_not_wait_for_a_process_left_in_the_background() {
    let started = Instant::now();
    // `sleep` inherits stdout and keeps it open for 30 s.
    let (exit_code, stdout, _, timed_out) = ran(handle(sh("sleep 30 & echo up", Some(60_000))));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!((exit_code, stdout.as_str(), timed_out), (0, "up\n", false));
}

#[test]
fn output_past_the_limit_is_cut_and_the_text_says_so() {
    let total = MAX_STREAM_BYTES + 1000;
    let script = format!("head -c {total} /dev/zero | tr '\\0' a");
    let (exit_code, stdout, _, _) = ran(handle(sh(&script, Some(30_000))));
    assert_eq!(exit_code, 0);
    let note = format!("\n[output cut: {MAX_STREAM_BYTES} of {total} bytes shown]");
    assert!(
        stdout.ends_with(&note),
        "ends: {}",
        &stdout[stdout.len() - 80..]
    );
    assert_eq!(stdout.len(), MAX_STREAM_BYTES + note.len());
}

/// An output the test can read after `serve` has taken ownership of it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn responses(&self) -> Vec<Response> {
        String::from_utf8(self.0.lock().expect("lock").clone())
            .expect("utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a response per line"))
            .collect()
    }
}

#[test]
fn the_loop_answers_every_request_with_its_id_and_skips_what_is_no_request() {
    let requests = [
        Request {
            id: 1,
            op: Op::Hello,
        },
        Request {
            id: 2,
            op: sh("sleep 1; echo slow", None),
        },
        Request {
            id: 3,
            op: sh("echo fast", None),
        },
    ];
    let mut input = String::from("this is not JSON\n\n");
    for request in &requests {
        input.push_str(&serde_json::to_string(request).expect("serialises"));
        input.push('\n');
    }
    let output = Shared::default();
    serve(Cursor::new(input), output.clone()).expect("serves");

    // Programs answer when they end, on threads of their own.
    let deadline = Instant::now() + Duration::from_secs(10);
    while output.responses().len() < 3 {
        assert!(
            Instant::now() < deadline,
            "answers: {:?}",
            output.responses()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let responses = output.responses();
    assert_eq!(
        responses[0],
        Response {
            id: 1,
            outcome: Outcome::Hello {
                protocol_version: PROTOCOL_VERSION
            }
        }
    );
    // The slow program did not hold up the fast one behind it.
    assert_eq!(responses[1].id, 3);
    assert_eq!(ran(responses[1].outcome.clone()).1, "fast\n");
    assert_eq!(responses[2].id, 2);
    assert_eq!(ran(responses[2].outcome.clone()).1, "slow\n");
}

#[test]
fn stopping_ends_what_runs_with_what_it_started_and_answers_after_that() {
    let dir = TempDir::new().expect("temp dir");
    let file = |name: &str| dir.path().join(name).display().to_string();
    // One process ignores TERM and would write a marker later. Another was
    // left in the background by a command that has ended: it stays.
    let stubborn = format!(
        "(trap '' TERM; echo up > {}; sleep 3; touch {}) & wait",
        file("up"),
        file("late")
    );
    let server = format!("(sleep 3; touch {}) >/dev/null 2>&1 &", file("server"));
    let (requests, mut input) = std::io::pipe().expect("a pipe");
    let output = Shared::default();
    let serving = std::thread::spawn({
        let output = output.clone();
        move || serve(std::io::BufReader::new(requests), output)
    });
    let mut send = |id: u64, op: Op| {
        let line = serde_json::to_string(&Request { id, op }).expect("serialises");
        writeln!(input, "{line}").expect("sends");
    };
    let answered = |id: u64| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = output.responses().into_iter().find(|r| r.id == id) {
                return found.outcome;
            }
            assert!(Instant::now() < deadline, "no answer to {id}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    send(1, sh(&server, None));
    answered(1);
    send(2, sh(&stubborn, Some(60_000)));
    while !dir.path().join("up").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    send(3, Op::StopAll);
    assert_eq!(answered(3), Outcome::Stopped);
    // The program it stopped has its answer by then, or right after.
    assert!(matches!(
        answered(2),
        Outcome::Exec {
            timed_out: false,
            ..
        }
    ));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!dir.path().join("late").exists(), "it was not stopped");
    assert!(dir.path().join("server").exists(), "it was stopped");

    // With nothing running there is nothing to wait for.
    send(4, Op::StopAll);
    assert_eq!(answered(4), Outcome::Stopped);
    drop(input);
    serving.join().expect("joins").expect("serves");
}
