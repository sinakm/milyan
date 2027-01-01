//! Code index tools: `definition`, `references` and `outline`.
//!
//! The index runs in the harness and reads the workspace through the
//! sandbox: one command lists the source files with a checksum each, and
//! the files that changed since the last question are read and parsed
//! again. Nothing is installed in the sandbox and nothing is written to
//! the workspace.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use milyan_codeindex::{
    CodeIndex, Coverage, Files, Index, Language, Listed, Listing, MAX_FILE_BYTES,
    MAX_REFERENCE_FILES, Symbol,
};
use serde_json::Value;

use super::ToolSource;
use super::builtin::{cap, string_tool};
use crate::Result;
use crate::engine::{CallContext, ToolCall, ToolDef, ToolResult};
use crate::sandbox::{ExecRequest, Sandbox};

pub const DEFINITION: &str = "code_definition";
pub const REFERENCES: &str = "code_references";
pub const OUTLINE: &str = "code_outline";

/// The names of the code index tools.
pub const NAMES: [&str; 3] = [DEFINITION, REFERENCES, OUTLINE];

/// The most places one answer shows. The answer says how many there are.
pub const MAX_PLACES: usize = 200;

/// How long the command that lists the files may run.
const LIST_TIMEOUT: Duration = Duration::from_secs(120);

/// Directories that are not searched in a workspace that is no git
/// repository. In a repository, git's own ignore rules decide.
const SKIPPED_DIRS: [&str; 10] = [
    ".git",
    ".milyan",
    "node_modules",
    "target",
    "dist",
    "build",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
];

/// The exit code of the list command when the sandbox lacks `cksum`.
const NO_CKSUM: i32 = 3;

/// A shell script that prints one line per source file: checksum, size and
/// path, as `cksum` writes them.
///
/// In a git repository the files are those git tracks and those it would
/// add, so ignored files (build output, dependencies) are left out.
/// Elsewhere `find` lists them and well-known directories are skipped.
pub fn list_script() -> String {
    let endings: Vec<&str> = Language::all_extensions().collect();
    let specs: Vec<String> = endings.iter().map(|end| format!("'*.{end}'")).collect();
    let names: Vec<String> = endings
        .iter()
        .map(|end| format!("-name '*.{end}'"))
        .collect();
    let skipped: Vec<String> = SKIPPED_DIRS
        .iter()
        .map(|dir| format!("-name {dir}"))
        .collect();
    format!(
        "command -v cksum >/dev/null 2>&1 || exit {NO_CKSUM}\n\
         if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then\n\
         git ls-files -co --exclude-standard -z -- {specs} | xargs -0 cksum 2>/dev/null\n\
         else\n\
         find . \\( {skipped} \\) -prune -o -type f \\( {names} \\) -exec cksum {{}} + 2>/dev/null\n\
         fi\n\
         exit 0\n",
        specs = specs.join(" "),
        skipped = skipped.join(" -o "),
        names = names.join(" -o "),
    )
}

/// Reads what [`list_script`] printed. A line that is no `cksum` line is
/// skipped. When the output was cut, the last line may be half a line: it
/// is dropped and the listing is marked as not complete.
pub fn read_listing(output: &str) -> Listing {
    let mut lines: Vec<&str> = output.lines().collect();
    let cut = lines.iter().any(|line| line.starts_with("[output cut"));
    if cut {
        lines.retain(|line| !line.starts_with("[output cut"));
        lines.pop();
    }
    let files = lines
        .into_iter()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            let checksum = parts.next()?;
            let bytes = parts.next()?;
            let path = parts.next()?;
            checksum.parse::<u64>().ok()?;
            let size: u64 = bytes.parse().ok()?;
            let path = path.strip_prefix("./").unwrap_or(path);
            (!path.is_empty()).then(|| Listed {
                path: PathBuf::from(path),
                stamp: format!("{checksum} {bytes}"),
                bytes: size,
            })
        })
        .collect();
    Listing {
        files,
        complete: !cut,
    }
}

/// The workspace of a sandbox, as the index reads it.
pub struct SandboxFiles {
    sandbox: Arc<dyn Sandbox>,
}

impl SandboxFiles {
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Files for SandboxFiles {
    async fn list(&self) -> std::result::Result<Listing, String> {
        let output = self
            .sandbox
            .exec(ExecRequest {
                argv: vec!["sh".into(), "-c".into(), list_script()],
                cwd: None,
                env: Vec::new(),
                timeout: Some(LIST_TIMEOUT),
            })
            .await
            .map_err(|error| error.to_string())?;
        match output.exit_code {
            0 => Ok(read_listing(&output.stdout)),
            NO_CKSUM => Err(
                "the code index needs the cksum program in the sandbox and it is not there; \
                 use search"
                    .into(),
            ),
            code => Err(format!(
                "the code index could not list the files (exit code {code}): {}; use search",
                output.stderr.trim()
            )),
        }
    }

    async fn read(&self, path: &Path) -> std::result::Result<Vec<u8>, String> {
        self.sandbox
            .read_file(path)
            .await
            .map_err(|error| error.to_string())
    }
}

/// The code index tools of one workspace.
pub struct CodeTools {
    index: Index,
}

impl CodeTools {
    /// Tools over the workspace of `sandbox`. Nothing is read before the
    /// first call.
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self {
            index: Index::new(Arc::new(SandboxFiles::new(sandbox))),
        }
    }
}

/// What a tool hands back: text for the model, or text the model sees as a
/// failed call.
type Outcome = std::result::Result<String, String>;

fn arg<'a>(input: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing string argument: {key}"))
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A line for the model when the index does not hold every file, so that
/// "not found" is not read as "does not exist".
fn gaps(coverage: &Coverage) -> Option<String> {
    if coverage.is_complete() {
        return None;
    }
    let mut parts = Vec::new();
    if coverage.list_cut || coverage.over_limit > 0 {
        parts.push("the repository has more source files than the index holds".to_string());
    }
    if coverage.too_large > 0 {
        parts.push(format!(
            "{} above {} KiB left out",
            plural(coverage.too_large, "file", "files"),
            MAX_FILE_BYTES / 1024
        ));
    }
    if coverage.unreadable > 0 {
        parts.push(format!(
            "{} could not be read",
            plural(coverage.unreadable, "file", "files")
        ));
    }
    Some(format!(
        "[index of {}: {}; search covers the rest]",
        plural(coverage.files, "file", "files"),
        parts.join(", ")
    ))
}

fn symbol_line(symbol: &Symbol) -> String {
    format!(
        "{}:{}: [{}] {}",
        symbol.location.path.display(),
        symbol.location.line,
        symbol.kind.as_str(),
        symbol.text.trim_start()
    )
}

impl CodeTools {
    async fn coverage_note(&self) -> Option<String> {
        gaps(&self.index.coverage().await)
    }

    async fn definition(&self, input: &Value) -> Outcome {
        let name = arg(input, "symbol")?;
        let found = self
            .index
            .definition(name)
            .await
            .map_err(|error| error.to_string())?;
        let note = self.coverage_note().await;
        let mut text = if found.is_empty() {
            let mut text = format!("no definition of {name} in the indexed code");
            let similar = self.index.similar(name, 8).await;
            if !similar.is_empty() {
                text.push_str(&format!("\nsimilar names: {}", similar.join(", ")));
            }
            text
        } else {
            let mut lines: Vec<String> = found.iter().take(MAX_PLACES).map(symbol_line).collect();
            if found.len() > MAX_PLACES {
                lines.push(format!("[{} more not shown]", found.len() - MAX_PLACES));
            }
            lines.join("\n")
        };
        if let Some(note) = note {
            text.push_str(&format!("\n{note}"));
        }
        Ok(text)
    }

    async fn references(&self, input: &Value) -> Outcome {
        let name = arg(input, "symbol")?;
        let found = self
            .index
            .references(name)
            .await
            .map_err(|error| error.to_string())?;
        let note = self.coverage_note().await;
        let mut text = if found.places.is_empty() {
            format!("{name} does not occur in the indexed code")
        } else {
            let mut files: Vec<&Path> = found
                .places
                .iter()
                .map(|place| place.location.path.as_path())
                .collect();
            files.dedup();
            let mut lines = vec![format!(
                "{} in {}",
                plural(found.places.len(), "place", "places"),
                plural(files.len(), "file", "files")
            )];
            lines.extend(found.places.iter().take(MAX_PLACES).map(|place| {
                format!(
                    "{}:{}: {}{}",
                    place.location.path.display(),
                    place.location.line,
                    if place.is_definition {
                        "[definition] "
                    } else {
                        ""
                    },
                    place.text.trim_start()
                )
            }));
            if found.places.len() > MAX_PLACES {
                lines.push(format!(
                    "[{} more not shown]",
                    found.places.len() - MAX_PLACES
                ));
            }
            lines.join("\n")
        };
        if found.files_left > 0 {
            text.push_str(&format!(
                "\n[{} more hold the name and were not read: the first {MAX_REFERENCE_FILES} \
                 files are shown; use search for the rest]",
                plural(found.files_left, "file", "files")
            ));
        }
        if let Some(note) = note {
            text.push_str(&format!("\n{note}"));
        }
        Ok(text)
    }

    async fn outline(&self, input: &Value) -> Outcome {
        let path = arg(input, "path")?;
        let path = path.strip_prefix("./").unwrap_or(path);
        let found = self
            .index
            .outline(Path::new(path))
            .await
            .map_err(|error| error.to_string())?;
        if found.is_empty() {
            return Ok(format!("{path} defines nothing the index knows of"));
        }
        // The line as it is in the file: its indent shows what is inside
        // what.
        Ok(found
            .iter()
            .map(|symbol| {
                format!(
                    "{}: [{}] {}",
                    symbol.location.line,
                    symbol.kind.as_str(),
                    symbol.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// The definitions of the three tools.
pub fn defs() -> Vec<ToolDef> {
    vec![
        string_tool(
            DEFINITION,
            "Find where a function, method, class, type, constant or macro is defined, by its \
             exact name. Returns file, line and the source line of each definition. Use it \
             instead of search when you know the name: it reads the syntax, so comments, \
             strings and uses of the name are not in the answer. It matches names only: \
             things in different files with one name are all returned.",
            &[(
                "symbol",
                "The exact name, without its module or class: start, not engine::start.",
            )],
        ),
        string_tool(
            REFERENCES,
            "Find every place a name is used in code: calls, imports, type uses and the \
             definitions themselves, with the source line of each. Use it to answer who calls \
             a function or what a change would touch. Names in comments and strings are not \
             counted. It matches names only, so uses of another thing with the same name are \
             in the answer too.",
            &[("symbol", "The exact name, without its module or class.")],
        ),
        string_tool(
            OUTLINE,
            "List what a source file defines, with line numbers, without reading the file. \
             Use it before read on a large file to find the part you need.",
            &[("path", "Path of the file, relative to the workspace root.")],
        ),
    ]
}

#[async_trait]
impl ToolSource for CodeTools {
    fn name(&self) -> &str {
        "code-index"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(defs())
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        let outcome = match call.name.as_str() {
            DEFINITION => self.definition(&call.input).await,
            REFERENCES => self.references(&call.input).await,
            OUTLINE => self.outline(&call.input).await,
            other => Err(format!("unknown code index tool: {other}")),
        };
        let (content, is_error) = match outcome {
            Ok(content) => (content, false),
            Err(content) => (content, true),
        };
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: cap(content),
            is_error,
        })
    }
}
