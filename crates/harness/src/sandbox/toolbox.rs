//! The harness's end of the line to a toolbox: the daemon that runs inside
//! a session's sandbox and does the session's file and command work.
//!
//! Without a toolbox every tool call starts a new `docker exec`. With one,
//! a tool call is a message on a connection that is already open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use milyan_toolbox_protocol::{Op, Outcome, PROTOCOL_VERSION, Request, Response};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};

use crate::{Error, Result};

/// Where the toolbox is put in a container.
pub const TOOLBOX_PATH: &str = "/milyan-toolbox";

/// How long the toolbox may take to end the programs that run. It forces them
/// after 5 s.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// The toolbox binary for containers of one architecture, as Docker names
/// architectures (`amd64`, `arm64`), in the directory the config names.
pub fn binary_path(dir: &Path, architecture: &str) -> PathBuf {
    dir.join(format!("milyan-toolbox-{architecture}"))
}

/// The toolbox is gone: its process ended or the connection broke. The
/// request may or may not have been carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

/// The requests that wait for an answer. `None` once the toolbox stopped.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Outcome>>>>>;

/// A connection to one running toolbox. Requests may be made from many
/// tasks at once; each gets the answer to its own.
pub struct Toolbox {
    /// Whole lines, for the task that writes them.
    lines: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    next_id: AtomicU64,
    reported: AtomicBool,
    /// The process that carries the connection, ended when this is dropped.
    process: Option<Child>,
}

impl std::fmt::Debug for Toolbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Toolbox")
            .field("stopped", &self.stopped())
            .finish()
    }
}

impl Toolbox {
    /// Talks to a toolbox that reads requests from `writer` and writes
    /// answers to `reader`. Needs a running Tokio runtime.
    pub fn connect(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        tokio::spawn(deliver(reader, Arc::clone(&pending)));
        let (lines, queue) = mpsc::unbounded_channel();
        tokio::spawn(send(writer, queue, Arc::clone(&pending)));
        Self {
            lines,
            pending,
            next_id: AtomicU64::new(1),
            reported: AtomicBool::new(false),
            process: None,
        }
    }

    /// Ties the life of `process` to this connection.
    pub fn owning(mut self, process: Child) -> Self {
        self.process = Some(process);
        self
    }

    /// Whether the toolbox is gone. It does not come back.
    pub fn stopped(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    /// True the first time it is called and never again: for a warning
    /// that is worth printing once.
    pub fn first_report(&self) -> bool {
        !self.reported.swap(true, Ordering::SeqCst)
    }

    /// Sends one request and waits for its answer, however long that takes.
    /// Dropping the future stops the waiting only: the toolbox still carries
    /// the request out. [`Toolbox::stop_all`] ends programs.
    pub async fn request(&self, op: Op) -> std::result::Result<Outcome, Stopped> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, wait) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .ok_or(Stopped)?
            .insert(id, answer);

        let mut line = serde_json::to_vec(&Request { id, op }).map_err(|_| Stopped)?;
        line.push(b'\n');
        self.lines.send(line).map_err(|_| Stopped)?;
        // The sender is dropped without an answer when the toolbox stops.
        wait.await.map_err(|_| Stopped)
    }

    /// Ends every program that runs for a request, also one whose request was
    /// dropped. Returns when they have ended.
    pub async fn stop_all(&self) -> Result<()> {
        match tokio::time::timeout(STOP_TIMEOUT, self.request(Op::StopAll)).await {
            Ok(Ok(Outcome::Stopped)) => Ok(()),
            Ok(Ok(other)) => Err(Error::Sandbox(format!(
                "the toolbox gave a wrong answer: {other:?}"
            ))),
            Ok(Err(Stopped)) => Err(Error::Sandbox(
                "the toolbox stopped before it ended the running commands".into(),
            )),
            Err(_) => Err(Error::Sandbox(format!(
                "the running commands did not end in {} s",
                STOP_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Checks that the toolbox answers and speaks this harness's protocol
    /// version.
    pub async fn hello(&self) -> Result<()> {
        match self.request(Op::Hello).await {
            Ok(Outcome::Hello { protocol_version }) if protocol_version == PROTOCOL_VERSION => {
                Ok(())
            }
            Ok(Outcome::Hello { protocol_version }) => Err(Error::Sandbox(format!(
                "the toolbox speaks protocol {protocol_version} and this harness speaks \
                 {PROTOCOL_VERSION}; build both from one source tree"
            ))),
            Ok(other) => Err(Error::Sandbox(format!(
                "the toolbox gave a wrong first answer: {other:?}"
            ))),
            Err(Stopped) => Err(Error::Sandbox(
                "the toolbox ended before its first answer".into(),
            )),
        }
    }
}

/// Writes the requests. A task of its own, so that a request whose future is
/// dropped never leaves half a line on the connection.
async fn send(
    mut writer: impl AsyncWrite + Unpin,
    mut queue: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Pending,
) {
    while let Some(line) = queue.recv().await {
        if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
            *pending.lock().unwrap_or_else(PoisonError::into_inner) = None;
            return;
        }
    }
}

/// Hands each answer to the request that waits for it, until the toolbox
/// stops or sends something that is no answer.
async fn deliver(reader: impl AsyncRead + Unpin, pending: Pending) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(response) = serde_json::from_str::<Response>(&line) else {
            break;
        };
        let waiting = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|waiting| waiting.remove(&response.id));
        // Nobody waits any more when the request's own time limit passed.
        if let Some(answer) = waiting {
            let _ = answer.send(response.outcome);
        }
    }
    // Dropping the senders fails every request that still waits.
    *pending.lock().unwrap_or_else(PoisonError::into_inner) = None;
}
