//! Local driver: runs commands on the host. Development only.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::Command;

use super::{ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec};
use crate::{Error, Result};

/// Exit code reported for a command that ran past its timeout. The same
/// number the `timeout` program uses.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

/// The only variables of the harness's environment a command inherits. The
/// rest are dropped, API keys among them, so `env` inside the sandbox cannot
/// show the model a credential.
const PASSED_ENV: [&str; 8] = [
    "PATH", "HOME", "USER", "SHELL", "LANG", "LC_ALL", "TERM", "TMPDIR",
];

/// Runs commands directly on the host, in one directory. It isolates
/// nothing: a command can read and change anything the user can. Policy
/// files other than development must refuse it.
#[derive(Debug, Clone)]
pub struct LocalDriver {
    workdir: PathBuf,
}

impl LocalDriver {
    /// A driver whose sandboxes work in `workdir`.
    pub fn new(workdir: impl Into<PathBuf>) -> Self {
        Self {
            workdir: workdir.into(),
        }
    }
}

#[async_trait]
impl SandboxDriver for LocalDriver {
    async fn create(&self, _spec: &SandboxSpec) -> Result<Box<dyn Sandbox>> {
        let root = tokio::fs::canonicalize(&self.workdir)
            .await
            .map_err(|error| {
                Error::Sandbox(format!(
                    "cannot use {} as workspace: {error}",
                    self.workdir.display()
                ))
            })?;
        if !root.is_dir() {
            return Err(Error::Sandbox(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        Ok(Box::new(LocalSandbox { root }))
    }
}

/// A directory on the host, used as a workspace.
#[derive(Debug, Clone)]
pub struct LocalSandbox {
    root: PathBuf,
}

impl LocalSandbox {
    /// The workspace directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Maps a path from a tool call to a path under the workspace. This
    /// stops honest mistakes; it is not a security boundary, since `shell`
    /// can reach any path anyway.
    fn resolve(&self, path: &Path) -> Result<PathBuf> {
        let outside = || Error::Sandbox(format!("{} is outside the workspace", path.display()));
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.root).map_err(|_| outside())?
        } else {
            path
        };
        if relative
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(outside());
        }
        Ok(self.root.join(relative))
    }
}

/// The process group of one running command. Dropped before the command has
/// ended, it ends the whole group: killing the command alone would leave what
/// it started.
struct Group {
    id: Option<Pid>,
    ended: bool,
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.id
            && !self.ended
        {
            let _ = kill_process_group(id, Signal::KILL);
        }
    }
}

#[async_trait]
impl Sandbox for LocalSandbox {
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        let (program, args) = request
            .argv
            .split_first()
            .ok_or_else(|| Error::Sandbox("empty command".into()))?;
        let cwd = match &request.cwd {
            Some(cwd) => self.resolve(cwd)?,
            None => self.root.clone(),
        };

        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            // Dropping the child, as the timeout below does, kills it. Its
            // `Group` takes what it started with it.
            .kill_on_drop(true);
        for name in PASSED_ENV {
            if let Ok(value) = std::env::var(name) {
                command.env(name, value);
            }
        }
        command.envs(request.env.iter().map(|(name, value)| (name, value)));

        let child = command
            .spawn()
            .map_err(|error| Error::Sandbox(format!("cannot start {program}: {error}")))?;
        let mut group = Group {
            id: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(Pid::from_raw),
            ended: false,
        };
        let finished = child.wait_with_output();
        let output = match request.timeout {
            Some(limit) => match tokio::time::timeout(limit, finished).await {
                Ok(output) => output,
                Err(_) => {
                    return Ok(ExecOutput {
                        exit_code: TIMEOUT_EXIT_CODE,
                        stdout: String::new(),
                        stderr: format!("timed out after {} s", limit.as_secs()),
                    });
                }
            },
            None => finished.await,
        }
        .map_err(|error| Error::Sandbox(format!("{program} failed: {error}")))?;
        group.ended = true;

        Ok(ExecOutput {
            // No code means a signal ended the command.
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        let full = self.resolve(path)?;
        tokio::fs::read(&full)
            .await
            .map_err(|error| Error::Sandbox(format!("cannot read {}: {error}", path.display())))
    }

    async fn write_file(&self, path: &Path, contents: &[u8]) -> Result<()> {
        let full = self.resolve(path)?;
        let failed = |error| Error::Sandbox(format!("cannot write {}: {error}", path.display()));
        if let Some(parent) = full.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(failed)?;
        }
        tokio::fs::write(&full, contents).await.map_err(failed)
    }

    /// Has nothing left to do: a command whose future was dropped was killed
    /// at that moment, with its process group.
    async fn stop_commands(&self) -> Result<()> {
        Ok(())
    }

    async fn stats(&self) -> Result<ResourceStats> {
        Err(Error::NotImplemented("local sandbox: stats"))
    }

    /// Does nothing: the workspace is the user's own directory and stays.
    async fn destroy(&self) -> Result<()> {
        Ok(())
    }
}
