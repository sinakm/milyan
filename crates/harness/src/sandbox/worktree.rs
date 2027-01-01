//! A workspace of its own for each subagent that runs beside others.
//!
//! Subagents that run at the same time in one directory overwrite each
//! other's files. So each gets a git worktree: a second checkout of the
//! same repository, in `.milyan/worktrees/<agent>` inside the workspace,
//! that starts as a copy of the workspace as it is, uncommitted changes
//! and new files included. When the subagent ends, what it changed is
//! taken as a patch and applied to the workspace it came from. A patch
//! that does not apply, because someone else changed the same lines in
//! the meantime, is kept as a file and reported; nothing is half applied.
//!
//! All of it runs as git commands in the sandbox. A workspace that is not
//! the top of a git repository, or a sandbox without git, gets no
//! worktrees: the subagents share the directory, as before.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::{ExecOutput, ExecRequest, ResourceStats, Sandbox};
use crate::Result;
use crate::engine::AgentId;
use crate::engine::workspace::{Fork, Joined, Workspaces};
use crate::secrets::redactor::Redactor;
use crate::tools::ToolSource;
use crate::tools::router::ToolRouter;
use crate::tools::workspace_sources;

/// Where the worktrees are, under the workspace. Kept out of git's view
/// with a line in the repository's own exclude file.
pub const WORKTREES_DIR: &str = ".milyan/worktrees";

/// How long one of the git scripts below may run.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// The exit code of the fork script when the workspace is not the top of a
/// git repository.
const NOT_A_REPOSITORY: i32 = 3;

/// Makes a commit of the directory as it is, tracked or not, without
/// touching the index, the branch or any file. Sets `tree` and `commit`.
/// `$1` is the agent's name.
const SNAPSHOT: &str = r#"
index="$(git rev-parse --absolute-git-dir)/milyan-index-$1"
rm -f "$index"
parent=""
if git rev-parse -q --verify HEAD >/dev/null; then
  GIT_INDEX_FILE="$index" git read-tree HEAD
  parent="-p HEAD"
fi
GIT_INDEX_FILE="$index" git add -A
tree=$(GIT_INDEX_FILE="$index" git write-tree)
rm -f "$index"
commit=$(git -c user.name=milyan -c user.email=milyan@localhost commit-tree "$tree" $parent -m "milyan snapshot")
"#;

/// Makes the worktree for agent `$1` and prints the commit it starts from.
fn fork_script() -> String {
    format!(
        r#"set -e
[ "$(git rev-parse --is-inside-work-tree 2>/dev/null)" = true ] || exit {NOT_A_REPOSITORY}
[ -z "$(git rev-parse --show-prefix)" ] || exit {NOT_A_REPOSITORY}
common=$(git rev-parse --git-common-dir)
mkdir -p "$common/info"
grep -qxF '.milyan/' "$common/info/exclude" 2>/dev/null || echo '.milyan/' >> "$common/info/exclude"
{SNAPSHOT}
git worktree add --quiet --detach "{WORKTREES_DIR}/$1" "$commit" >/dev/null
echo "$commit"
"#
    )
}

/// Applies what agent `$1` changed since commit `$2` to the workspace and
/// removes its worktree. Prints `unchanged`, `applied <files>` or
/// `conflict`; with `conflict`, git's reason is on stderr and the patch
/// stays at `<worktrees>/$1.patch`.
fn join_script() -> String {
    format!(
        r#"set -e
home=$(pwd)
patch="$home/{WORKTREES_DIR}/$1.patch"
cd "{WORKTREES_DIR}/$1"
{SNAPSHOT}
git diff --binary "$2" "$tree" > "$patch"
cd "$home"
status=unchanged
if [ -s "$patch" ]; then
  if why=$(git apply --check --whitespace=nowarn "$patch" 2>&1); then
    git apply --whitespace=nowarn "$patch"
    status="applied $(git apply --numstat "$patch" | wc -l | tr -d ' ')"
  else
    status=conflict
    printf '%s\n' "$why" >&2
  fi
fi
git worktree remove --force "{WORKTREES_DIR}/$1" >/dev/null 2>&1 || true
[ "$status" = conflict ] || rm -f "$patch"
echo "$status"
"#
    )
}

/// A sandbox seen from one directory inside it: commands start there and
/// relative paths are under it.
struct InDir {
    inner: Arc<dyn Sandbox>,
    dir: PathBuf,
}

impl InDir {
    fn place(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.dir.join(path)
        }
    }
}

#[async_trait]
impl Sandbox for InDir {
    async fn exec(&self, mut request: ExecRequest) -> Result<ExecOutput> {
        request.cwd = Some(match &request.cwd {
            Some(cwd) => self.place(cwd),
            None => self.dir.clone(),
        });
        self.inner.exec(request).await
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.inner.read_file(&self.place(path)).await
    }

    async fn write_file(&self, path: &Path, contents: &[u8]) -> Result<()> {
        self.inner.write_file(&self.place(path), contents).await
    }

    /// Ends the commands of the whole sandbox.
    async fn stop_commands(&self) -> Result<()> {
        self.inner.stop_commands().await
    }

    async fn stats(&self) -> Result<ResourceStats> {
        self.inner.stats().await
    }

    async fn denied_hosts(&self) -> Result<Vec<String>> {
        self.inner.denied_hosts().await
    }

    /// Does nothing: the sandbox belongs to the session, not to the agent
    /// that works in one directory of it.
    async fn destroy(&self) -> Result<()> {
        Ok(())
    }
}

/// Gives subagents git worktrees inside a sandbox.
#[derive(Clone)]
pub struct GitWorktrees {
    /// The sandbox, seen from the workspace the forks are made of.
    sandbox: Arc<dyn Sandbox>,
    /// The tool sources that do not work on files: they are the same for
    /// every agent.
    others: Vec<Arc<dyn ToolSource>>,
    /// Whether an agent gets the code index tools over its worktree.
    code_index: bool,
    /// Removes credentials from the tool results of every fork.
    redactor: Option<Arc<Redactor>>,
    /// One git command at a time: they share the repository's files.
    git: Arc<Mutex<()>>,
}

impl GitWorktrees {
    pub fn new(sandbox: Arc<dyn Sandbox>, others: Vec<Arc<dyn ToolSource>>) -> Self {
        Self {
            sandbox,
            others,
            code_index: false,
            redactor: None,
            git: Arc::default(),
        }
    }

    /// Removes credentials from the tool results of every fork.
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// Gives every fork the code index tools, over the fork's own files.
    pub fn with_code_index(mut self, code_index: bool) -> Self {
        self.code_index = code_index;
        self
    }

    async fn run(&self, script: String, arguments: &[&str]) -> Result<ExecOutput> {
        let mut argv = vec!["sh".to_string(), "-c".to_string(), script, "sh".to_string()];
        argv.extend(arguments.iter().map(|argument| argument.to_string()));
        let _one_at_a_time = self.git.lock().await;
        self.sandbox
            .exec(ExecRequest {
                argv,
                cwd: None,
                env: Vec::new(),
                timeout: Some(GIT_TIMEOUT),
            })
            .await
    }
}

#[async_trait]
impl Workspaces for GitWorktrees {
    async fn fork(&self, agent: &AgentId) -> Option<Fork> {
        let made = self.run(fork_script(), &[agent.as_str()]).await.ok()?;
        if made.exit_code != 0 {
            return None;
        }
        let base = made.stdout.trim().to_string();
        let dir = Path::new(WORKTREES_DIR).join(agent.as_str());
        let sandbox: Arc<dyn Sandbox> = Arc::new(InDir {
            inner: self.sandbox.clone(),
            dir: dir.clone(),
        });
        let mut sources = workspace_sources(sandbox.clone(), self.code_index);
        sources.extend(self.others.iter().cloned());
        Some(Fork {
            agent: agent.clone(),
            base,
            tools: match &self.redactor {
                Some(redactor) => ToolRouter::new(sources).with_redactor(redactor.clone()),
                None => ToolRouter::new(sources),
            },
            // A subagent of this subagent forks the worktree, not the
            // workspace.
            workspaces: Arc::new(Self {
                sandbox,
                others: self.others.clone(),
                code_index: self.code_index,
                redactor: self.redactor.clone(),
                git: self.git.clone(),
            }),
        })
    }

    async fn join(&self, fork: Fork) -> Joined {
        let agent = fork.agent.as_str();
        let ran = match self.run(join_script(), &[agent, &fork.base]).await {
            Ok(ran) => ran,
            Err(error) => return Joined::Failed(error.to_string()),
        };
        let said = ran.stdout.trim();
        match said.split_once(' ') {
            _ if ran.exit_code != 0 => Joined::Failed(format!(
                "git ended with code {}: {}",
                ran.exit_code,
                ran.stderr.trim()
            )),
            _ if said == "unchanged" => Joined::Unchanged,
            _ if said == "conflict" => Joined::Conflict {
                patch: format!("{WORKTREES_DIR}/{agent}.patch"),
                why: ran.stderr.trim().to_string(),
            },
            Some(("applied", files)) => Joined::Applied {
                files: files.parse().unwrap_or(0),
            },
            _ => Joined::Failed(format!("git said: {said}")),
        }
    }
}
