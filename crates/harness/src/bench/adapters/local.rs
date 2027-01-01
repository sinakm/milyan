//! Adapter for task files in a local directory: the harness's own small
//! benchmark, and the quickest way to add a task.
//!
//! One YAML file per task. The file name without its extension is the task
//! id.
//!
//! ```yaml
//! instruction: |
//!   Write fizzbuzz.py that prints fizzbuzz for 1 to 15.
//! setup: |          # optional: shell commands run before the agent starts
//!   git init -q
//! check: |          # shell commands; exit code 0 means solved
//!   python3 fizzbuzz.py | tail -1 | grep -qx fizzbuzz
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::bench::{BenchAdapter, Task, TaskLimits};
use crate::sandbox::{ExecRequest, Sandbox};
use crate::{Error, Result};

const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// One task file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskFile {
    instruction: String,
    setup: Option<String>,
    check: String,
    /// Longest `setup` or `check` may run. Defaults to 300.
    timeout_secs: Option<u64>,
}

/// The tasks of one directory.
#[derive(Debug, Clone)]
pub struct LocalTasks {
    dir: PathBuf,
    /// Task files by task id, filled when the tasks are listed.
    files: HashMap<String, TaskFile>,
    order: Vec<String>,
}

impl LocalTasks {
    pub const NAME: &'static str = "local";

    /// Reads every `.yaml` and `.yml` file in `dir`. Tasks are ordered by id.
    pub fn load(dir: &Path) -> Result<Self> {
        let io = |error: std::io::Error| Error::Io(format!("{}: {error}", dir.display()));
        let mut files = HashMap::new();
        for entry in std::fs::read_dir(dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            let is_yaml = matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("yaml" | "yml")
            );
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !is_yaml {
                continue;
            }
            let yaml = std::fs::read_to_string(&path)
                .map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
            let file: TaskFile = serde_saphyr::from_str(&yaml)
                .map_err(|error| Error::Config(format!("task {id}: {error}")))?;
            if file.instruction.trim().is_empty() || file.check.trim().is_empty() {
                return Err(Error::Config(format!(
                    "task {id}: instruction and check must not be empty"
                )));
            }
            files.insert(id.to_string(), file);
        }
        if files.is_empty() {
            return Err(Error::Config(format!("no task files in {}", dir.display())));
        }
        let mut order: Vec<String> = files.keys().cloned().collect();
        order.sort();
        Ok(Self {
            dir: dir.to_path_buf(),
            files,
            order,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, task: &Task) -> Result<&TaskFile> {
        self.files
            .get(&task.id)
            .ok_or_else(|| Error::Config(format!("no task named {}", task.id)))
    }
}

/// Runs shell commands in the sandbox's working directory.
async fn shell(sandbox: &dyn Sandbox, script: &str, timeout_secs: u64) -> Result<i32> {
    let output = sandbox
        .exec(ExecRequest {
            argv: vec!["sh".into(), "-c".into(), script.into()],
            cwd: None,
            env: vec![],
            timeout: Some(Duration::from_secs(timeout_secs)),
        })
        .await?;
    Ok(output.exit_code)
}

#[async_trait]
impl BenchAdapter for LocalTasks {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn tasks(&self) -> Result<Vec<Task>> {
        Ok(self
            .order
            .iter()
            .map(|id| Task {
                id: id.clone(),
                instruction: self.files[id].instruction.clone(),
                image: String::new(),
                limits: TaskLimits::default(),
            })
            .collect())
    }

    async fn prepare(&self, task: &Task, sandbox: &dyn Sandbox) -> Result<()> {
        let file = self.file(task)?;
        let Some(setup) = &file.setup else {
            return Ok(());
        };
        let timeout = file.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        match shell(sandbox, setup, timeout).await? {
            0 => Ok(()),
            code => Err(Error::Sandbox(format!(
                "setup of task {} ended with exit code {code}",
                task.id
            ))),
        }
    }

    async fn score(&self, task: &Task, sandbox: &dyn Sandbox) -> Result<bool> {
        let file = self.file(task)?;
        let timeout = file.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        Ok(shell(sandbox, &file.check, timeout).await? == 0)
    }
}
