//! Sandboxes: where commands the model writes actually run.

pub mod docker;
pub mod egress;
pub mod kubernetes;
pub mod local;
pub mod sweep;
pub mod toolbox;
pub mod worktree;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use crate::Result;
use crate::engine::{SessionId, TenantId};

/// What to create a sandbox from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    pub tenant: TenantId,
    pub session: SessionId,
    /// Container image. Benchmarks supply their own per task.
    pub image: String,
}

/// One command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    /// Program and arguments. Never passed through a shell by the harness.
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
}

/// What a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Resources a sandbox has used so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResourceStats {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
}

/// A running, isolated environment for one session.
#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput>;
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>>;
    async fn write_file(&self, path: &Path, contents: &[u8]) -> Result<()>;
    /// Ends every command that was started with [`Sandbox::exec`] and has not
    /// returned, with the processes it started. Returns when they have ended.
    ///
    /// Dropping the future of an `exec` stops the waiting, not always the
    /// command. Call this before anything that needs the sandbox to hold
    /// still. A process that a finished command left in the background, such
    /// as a server the agent was asked to start, goes on.
    async fn stop_commands(&self) -> Result<()>;
    async fn stats(&self) -> Result<ResourceStats>;
    /// The hosts the session asked for and was not allowed to reach, each
    /// once. Empty for a sandbox that does not filter by host.
    async fn denied_hosts(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Stops the sandbox and frees everything it held.
    async fn destroy(&self) -> Result<()>;
}

/// Creates sandboxes of one kind: local, Docker or Kubernetes.
#[async_trait]
pub trait SandboxDriver: Send + Sync {
    async fn create(&self, spec: &SandboxSpec) -> Result<Box<dyn Sandbox>>;
}
