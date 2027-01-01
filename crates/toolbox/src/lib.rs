//! The toolbox: what runs inside a session's sandbox and does the work the
//! harness asks for. It reads files, writes files and runs programs.
//!
//! The harness starts it once per session and then sends requests on its
//! stdin, one JSON object per line; the answers go out on stdout the same
//! way. See `milyan-toolbox-protocol` for the messages.
//!
//! It uses threads and blocking calls, with no async runtime, to stay small:
//! the binary is copied into every sandbox.

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use milyan_toolbox_protocol::{
    Bytes, MAX_FILE_BYTES, MAX_STREAM_BYTES, Op, Outcome, PROTOCOL_VERSION, Request, Response,
};
use rustix::process::{Pid, Signal, kill_process_group};

/// Exit code of a program that could not be started, as a shell reports it.
pub const CANNOT_START_EXIT_CODE: i32 = 127;

/// How long a program that was asked to end (TERM) has before it is forced
/// to (KILL).
const KILL_AFTER: Duration = Duration::from_secs(5);

/// How long the toolbox waits for the rest of a program's output once the
/// program has ended. A process the program left running in the background
/// keeps the output open; the answer does not wait for it.
const DRAIN_WAIT: Duration = Duration::from_millis(200);

/// What the thread that watches over a program is told.
enum Told {
    /// The program has ended.
    Ended,
    /// End it.
    Stop,
}

/// The programs that run for a request, by the request's id.
#[derive(Default)]
struct Running {
    programs: Mutex<HashMap<u64, mpsc::Sender<Told>>>,
    /// Signalled when a program is taken off the list.
    fewer: Condvar,
}

impl Running {
    fn programs(&self) -> MutexGuard<'_, HashMap<u64, mpsc::Sender<Told>>> {
        self.programs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends every program on the list and waits until they are off it. A
    /// program that starts after this was called is not waited for.
    fn stop_all(&self) {
        let mut programs = self.programs();
        let ids: Vec<u64> = programs.keys().copied().collect();
        for tell in programs.values() {
            let _ = tell.send(Told::Stop);
        }
        while ids.iter().any(|id| programs.contains_key(id)) {
            programs = self
                .fewer
                .wait(programs)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn ended(&self, id: u64) {
        self.programs().remove(&id);
        self.fewer.notify_all();
    }
}

/// Answers requests from `input` on `output` until `input` ends.
///
/// A program runs on a thread of its own, so a long one does not hold up
/// the requests behind it. File requests are answered in the order they
/// came.
pub fn serve(input: impl BufRead, output: impl Write + Send + 'static) -> io::Result<()> {
    let output = Arc::new(Mutex::new(output));
    let running = Arc::new(Running::default());
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                // Without an id there is nothing to answer.
                eprintln!("milyan-toolbox: not a request: {error}");
                continue;
            }
        };
        let id = request.id;
        match request.op {
            Op::Exec {
                argv,
                cwd,
                env,
                timeout_ms,
            } => {
                let output = Arc::clone(&output);
                let running = Arc::clone(&running);
                // On the list before the next request is read, so that a
                // `StopAll` behind this one finds it, started or not.
                let (tell, told) = mpsc::channel();
                running.programs().insert(id, tell.clone());
                thread::spawn(move || {
                    let outcome = exec(&argv, cwd.as_deref(), &env, timeout_ms, tell, told);
                    running.ended(id);
                    answer(&output, id, outcome);
                });
            }
            Op::StopAll => {
                let output = Arc::clone(&output);
                let running = Arc::clone(&running);
                thread::spawn(move || {
                    running.stop_all();
                    answer(&output, id, Outcome::Stopped);
                });
            }
            op => answer(&output, id, handle(op)),
        }
    }
    Ok(())
}

/// Writes one answer as one line. A harness that has gone away is not an
/// error worth reporting: nobody is there to read it.
fn answer(output: &Mutex<impl Write>, id: u64, outcome: Outcome) {
    let mut line = serde_json::to_string(&Response { id, outcome }).unwrap_or_else(|error| {
        format!(r#"{{"id":{id},"outcome":{{"type":"failed","message":"{error}"}}}}"#)
    });
    line.push('\n');
    let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = output.write_all(line.as_bytes());
    let _ = output.flush();
}

/// Carries out one request on its own. What runs for other requests is known
/// to [`serve`] only, so here there is nothing for `StopAll` to stop.
pub fn handle(op: Op) -> Outcome {
    match op {
        Op::Hello => Outcome::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
        Op::Read { path } => read(Path::new(&path)),
        Op::Write { path, content } => write(Path::new(&path), &content.0),
        Op::Exec {
            argv,
            cwd,
            env,
            timeout_ms,
        } => {
            let (tell, told) = mpsc::channel();
            exec(&argv, cwd.as_deref(), &env, timeout_ms, tell, told)
        }
        Op::StopAll => Outcome::Stopped,
    }
}

fn failed(error: impl ToString) -> Outcome {
    Outcome::Failed {
        message: error.to_string(),
    }
}

fn read(path: &Path) -> Outcome {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return failed(error),
    };
    // One byte past the limit is enough to know the file is too large,
    // also for a file that does not say its size.
    let mut bytes = Vec::new();
    match file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() as u64 > MAX_FILE_BYTES => Outcome::TooLarge,
        Ok(_) => Outcome::File {
            content: Bytes(bytes),
        },
        Err(error) => failed(error),
    }
}

fn write(path: &Path, content: &[u8]) -> Outcome {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return failed(error);
    }
    match std::fs::write(path, content) {
        Ok(()) => Outcome::Written,
        Err(error) => failed(error),
    }
}

/// What one of a program's two outputs has produced so far.
#[derive(Default)]
struct Collected {
    /// At most [`MAX_STREAM_BYTES`].
    kept: Vec<u8>,
    /// Everything the program wrote, kept or not.
    total: usize,
}

impl Collected {
    fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.kept).into_owned();
        if self.total > self.kept.len() {
            text.push_str(&format!(
                "\n[output cut: {} of {} bytes shown]",
                self.kept.len(),
                self.total
            ));
        }
        text
    }
}

/// Reads a stream to its end on a thread of its own. The receiver gets a
/// message when the stream has ended.
fn collect(mut stream: impl Read + Send + 'static) -> (Arc<Mutex<Collected>>, mpsc::Receiver<()>) {
    let collected = Arc::new(Mutex::new(Collected::default()));
    let (ended, wait) = mpsc::channel();
    let shared = Arc::clone(&collected);
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let mut collected = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    let room = MAX_STREAM_BYTES - collected.kept.len();
                    collected.kept.extend_from_slice(&buffer[..count.min(room)]);
                    collected.total += count;
                }
            }
        }
        let _ = ended.send(());
    });
    (collected, wait)
}

fn exec(
    argv: &[String],
    cwd: Option<&str>,
    env: &[(String, String)],
    timeout_ms: Option<u64>,
    tell: mpsc::Sender<Told>,
    told: mpsc::Receiver<Told>,
) -> Outcome {
    let Some((program, args)) = argv.split_first() else {
        return failed("empty command");
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A group of its own, so that at the timeout the program goes with
        // everything it started: `sh -c "sleep 60"` must not leave `sleep`.
        .process_group(0);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Outcome::Exec {
                exit_code: CANNOT_START_EXIT_CODE,
                stdout: String::new(),
                stderr: format!("cannot start {program}: {error}"),
                timed_out: false,
            };
        }
    };
    let streams = [
        child.stdout.take().map(collect),
        child.stderr.take().map(collect),
    ];

    // The watcher ends the group at the timeout, or when it is told to. It
    // hears on the channel when the program ended first.
    let timed_out = Arc::new(AtomicBool::new(false));
    let watcher = {
        let group = Pid::from_child(&child);
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            let first = match timeout_ms {
                Some(limit) => told.recv_timeout(Duration::from_millis(limit)),
                None => told.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match first {
                Ok(Told::Ended) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Told::Stop) => {}
                Err(RecvTimeoutError::Timeout) => timed_out.store(true, Ordering::SeqCst),
            }
            let _ = kill_process_group(group, Signal::TERM);
            let forced_at = Instant::now() + KILL_AFTER;
            while let Ok(Told::Stop) =
                told.recv_timeout(forced_at.saturating_duration_since(Instant::now()))
            {}
            // Also when the program itself has ended: a process it started
            // may have ignored the request.
            let _ = kill_process_group(group, Signal::KILL);
        })
    };
    let status = child.wait();
    let _ = tell.send(Told::Ended);
    let _ = watcher.join();

    let [stdout, stderr] = streams.map(|stream| match stream {
        Some((collected, ended)) => {
            let _ = ended.recv_timeout(DRAIN_WAIT);
            collected
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .text()
        }
        None => String::new(),
    });
    match status {
        Ok(status) => Outcome::Exec {
            // No code means a signal ended the program.
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
            timed_out: timed_out.load(Ordering::SeqCst),
        },
        Err(error) => failed(format!("{program} failed: {error}")),
    }
}
