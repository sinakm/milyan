//! Code index for a repository: where a symbol is defined, where it is used,
//! and what a file contains.
//!
//! The index reads source files with tree-sitter. It knows names, not
//! meanings: two functions with one name are both "the definition", and a
//! use of either is a reference to both. In exchange it needs no build of
//! the project and works on code that does not compile.
//!
//! The files come through the [`Files`] trait, so the index does not care
//! whether the repository is on this machine or in a container. Before it
//! answers, the index asks for the list of files with a stamp for each and
//! reads again only the files whose stamp changed. An answer is therefore
//! never older than the files, whoever changed them.

pub mod language;
pub mod parse;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::Mutex;

pub use language::Language;
use parse::Parsed;

/// Name of this crate, used by the scaffold smoke test.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// A larger file is not read: it is generated code or data more often than
/// code somebody wrote.
pub const MAX_FILE_BYTES: u64 = 512 * 1024;

/// The most files the index holds. The rest of a larger repository is left
/// out, and [`Coverage`] says so.
pub const MAX_FILES: usize = 20_000;

/// The most files one `definition` or `references` question reads.
pub const MAX_REFERENCE_FILES: usize = 300;

/// How many files are read and parsed at a time.
const PARALLEL: usize = 8;

/// Shorthand for results from the index.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors the index can return.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The files could not be listed or read. The text says why.
    Files(String),
    /// The index reads no language with this file's name ending.
    Unsupported(PathBuf),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Files(why) => write!(f, "{why}"),
            Self::Unsupported(path) => write!(
                f,
                "{} is in no language the code index reads ({})",
                path.display(),
                Language::all_extensions().collect::<Vec<_>>().join(", ")
            ),
        }
    }
}

impl std::error::Error for Error {}

/// A position in a file. Lines and columns start at 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
}

/// What kind of thing a symbol is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Interface,
    Type,
    Constant,
    Macro,
    Module,
    Other,
}

impl SymbolKind {
    /// The kind a grammar's tag query names, as in `definition.function`.
    pub(crate) fn of_tag(tag: &str) -> Self {
        match tag {
            "function" => Self::Function,
            "method" => Self::Method,
            "class" => Self::Class,
            "interface" => Self::Interface,
            "type" => Self::Type,
            "constant" => Self::Constant,
            "macro" => Self::Macro,
            "module" => Self::Module,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Type => "type",
            Self::Constant => "constant",
            Self::Macro => "macro",
            Self::Module => "module",
            Self::Other => "other",
        }
    }
}

/// A named thing in the code, with where it is defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub location: Location,
    /// The source line the name is on.
    pub text: String,
}

/// One place a name is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub location: Location,
    /// The source line.
    pub text: String,
    /// This place is where the name is defined.
    pub is_definition: bool,
}

/// The answer to a `references` question.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct References {
    /// Ordered by file, then by position.
    pub places: Vec<Occurrence>,
    /// Files that hold the name and were not read, because the question
    /// had read [`MAX_REFERENCE_FILES`] already.
    pub files_left: usize,
}

/// How much of the repository the index holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coverage {
    /// Files read and held.
    pub files: usize,
    /// Files left out because they are above [`MAX_FILE_BYTES`].
    pub too_large: usize,
    /// Files that could not be read.
    pub unreadable: usize,
    /// Files left out because the index was full.
    pub over_limit: usize,
    /// The list of files itself was cut short, so there are files the index
    /// does not know of.
    pub list_cut: bool,
}

impl Coverage {
    /// Whether the index holds every source file there is.
    pub fn is_complete(&self) -> bool {
        self.too_large == 0 && self.unreadable == 0 && self.over_limit == 0 && !self.list_cut
    }
}

/// One file in a [`Listing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Relative to the root of the repository.
    pub path: PathBuf,
    /// Changes when the file's contents change: a checksum, or a size and
    /// a time.
    pub stamp: String,
    pub bytes: u64,
}

/// The source files of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub files: Vec<Listed>,
    /// False when there are more files than the list holds.
    pub complete: bool,
}

/// Where the index gets files from.
#[async_trait]
pub trait Files: Send + Sync {
    /// Every source file, with a stamp for each. Called before each
    /// answer, so it must be cheap.
    async fn list(&self) -> std::result::Result<Listing, String>;

    /// The contents of one file.
    async fn read(&self, path: &Path) -> std::result::Result<Vec<u8>, String>;
}

/// Answers structural questions about a repository.
#[async_trait]
pub trait CodeIndex: Send + Sync {
    /// Where things with this name are defined.
    async fn definition(&self, symbol: &str) -> Result<Vec<Symbol>>;

    /// Every place the name is used.
    async fn references(&self, symbol: &str) -> Result<References>;

    /// The symbols a file defines, in file order.
    async fn outline(&self, file: &Path) -> Result<Vec<Symbol>>;
}

/// What the index holds of one file.
struct Entry {
    stamp: String,
    language: Language,
    /// `None` for a file that was left out; [`Left`] says why.
    held: Option<Held>,
    left: Option<Left>,
}

struct Held {
    definitions: Vec<Defined>,
    /// Ids of the names in the file, sorted.
    names: Vec<u32>,
}

/// One definition, as the index holds it: sixteen bytes. The source line
/// is read from the file when an answer needs it, so it is never held and
/// never old.
#[derive(Clone, Copy)]
struct Defined {
    name: u32,
    kind: SymbolKind,
    line: u32,
    column: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    TooLarge,
    Unreadable,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<PathBuf, Entry>,
    /// A number for each name, so a name in a file takes four bytes.
    name_ids: HashMap<Arc<str>, u32>,
    /// The name of each number.
    names: Vec<Arc<str>>,
    over_limit: usize,
    list_cut: bool,
}

impl State {
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(id) = self.name_ids.get(name) {
            return *id;
        }
        let id = self.names.len() as u32;
        let name: Arc<str> = Arc::from(name);
        self.names.push(name.clone());
        self.name_ids.insert(name, id);
        id
    }

    fn hold(&mut self, parsed: Parsed) -> Held {
        let mut names: Vec<u32> = parsed.names.iter().map(|name| self.intern(name)).collect();
        names.sort_unstable();
        let definitions = parsed
            .definitions
            .iter()
            .map(|definition| Defined {
                name: self.intern(&definition.name),
                kind: definition.kind,
                line: definition.line,
                column: definition.column,
            })
            .collect();
        Held { definitions, names }
    }

    fn coverage(&self) -> Coverage {
        let count = |left| {
            self.entries
                .values()
                .filter(|entry| entry.left == Some(left))
                .count()
        };
        Coverage {
            files: self
                .entries
                .values()
                .filter(|entry| entry.held.is_some())
                .count(),
            too_large: count(Left::TooLarge),
            unreadable: count(Left::Unreadable),
            over_limit: self.over_limit,
            list_cut: self.list_cut,
        }
    }
}

/// The index of one repository.
pub struct Index {
    files: Arc<dyn Files>,
    state: Mutex<State>,
}

impl Index {
    /// An empty index. Nothing is read before the first question.
    pub fn new(files: Arc<dyn Files>) -> Self {
        Self {
            files,
            state: Mutex::default(),
        }
    }

    /// Brings the index up to date with the files and says how much of the
    /// repository it holds.
    pub async fn refresh(&self) -> Result<Coverage> {
        let mut state = self.state.lock().await;
        self.bring_up_to_date(&mut state).await?;
        Ok(state.coverage())
    }

    /// How much of the repository the index held at the last question.
    /// No refresh: it costs nothing.
    pub async fn coverage(&self) -> Coverage {
        self.state.lock().await.coverage()
    }

    /// Names of definitions that look like `symbol`: the same letters in
    /// another case first, then names that contain it. For a hint when a
    /// name was not found. Uses the index as it is, without a refresh.
    pub async fn similar(&self, symbol: &str, limit: usize) -> Vec<String> {
        let state = self.state.lock().await;
        let wanted = symbol.to_lowercase();
        let mut same = Vec::new();
        let mut contains = Vec::new();
        let mut defined: Vec<u32> = state
            .entries
            .values()
            .filter_map(|entry| entry.held.as_ref())
            .flat_map(|held| held.definitions.iter().map(|definition| definition.name))
            .collect();
        defined.sort_unstable();
        defined.dedup();
        for name in defined
            .iter()
            .filter_map(|id| state.names.get(*id as usize))
        {
            let lower = name.to_lowercase();
            if lower == wanted {
                same.push(name.to_string());
            } else if !wanted.is_empty() && lower.contains(&wanted) {
                contains.push(name.to_string());
            }
        }
        for names in [&mut same, &mut contains] {
            names.sort();
            names.dedup();
        }
        same.into_iter().chain(contains).take(limit).collect()
    }

    async fn bring_up_to_date(&self, state: &mut State) -> Result<()> {
        let listing = self.files.list().await.map_err(Error::Files)?;
        state.list_cut = !listing.complete;

        let mut listed: BTreeMap<PathBuf, Listed> = BTreeMap::new();
        for file in listing.files {
            if Language::of(&file.path).is_some() {
                listed.insert(file.path.clone(), file);
            }
        }
        state.over_limit = listed.len().saturating_sub(MAX_FILES);
        while listed.len() > MAX_FILES {
            listed.pop_last();
        }
        state.entries.retain(|path, _| listed.contains_key(path));

        let changed: Vec<Listed> = listed
            .into_values()
            .filter(|file| {
                state
                    .entries
                    .get(&file.path)
                    .is_none_or(|entry| entry.stamp != file.stamp)
            })
            .collect();

        let files = &self.files;
        let mut read = std::pin::pin!(
            futures_util::stream::iter(changed)
                .filter_map(|file| async move {
                    let language = Language::of(&file.path)?;
                    Some((file, language))
                })
                .map(|(file, language)| async move {
                    if file.bytes > MAX_FILE_BYTES {
                        return (file, language, Err(Left::TooLarge));
                    }
                    let parsed = match files.read(&file.path).await {
                        Ok(source) => {
                            tokio::task::spawn_blocking(move || parse::parse(language, &source))
                                .await
                                .map_err(|_| Left::Unreadable)
                        }
                        Err(_) => Err(Left::Unreadable),
                    };
                    (file, language, parsed)
                })
                .buffer_unordered(PARALLEL)
        );

        // Each file is made small as it arrives: what the parser gives
        // back is many times what the index keeps of it.
        while let Some((file, language, parsed)) = read.next().await {
            let parsed: std::result::Result<Parsed, Left> = parsed;
            let (held, left) = match parsed {
                Ok(parsed) => (Some(state.hold(parsed)), None),
                Err(left) => (None, Some(left)),
            };
            state.entries.insert(
                file.path,
                Entry {
                    stamp: file.stamp,
                    language,
                    held,
                    left,
                },
            );
        }
        Ok(())
    }
}

fn symbol(path: &Path, definition: &parse::Definition) -> Symbol {
    Symbol {
        name: definition.name.clone(),
        kind: definition.kind,
        location: Location {
            path: path.to_path_buf(),
            line: definition.line,
            column: definition.column,
        },
        text: definition.text.clone(),
    }
}

#[async_trait]
impl CodeIndex for Index {
    async fn definition(&self, name: &str) -> Result<Vec<Symbol>> {
        let mut state = self.state.lock().await;
        self.bring_up_to_date(&mut state).await?;
        let Some(id) = state.name_ids.get(name).copied() else {
            return Ok(Vec::new());
        };
        let holders: Vec<(PathBuf, Vec<Defined>)> = state
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                let defined: Vec<Defined> = entry
                    .held
                    .as_ref()?
                    .definitions
                    .iter()
                    .filter(|definition| definition.name == id)
                    .copied()
                    .collect();
                (!defined.is_empty()).then(|| (path.clone(), defined))
            })
            .collect();
        drop(state);

        // The source line of each comes from the file as it is now. Past
        // the limit of files a definition is still named, without its line.
        let files = &self.files;
        let mut found: Vec<Symbol> = futures_util::stream::iter(holders.into_iter().enumerate())
            .map(|(number, (path, defined))| async move {
                let source = match number < MAX_REFERENCE_FILES {
                    true => files.read(&path).await.unwrap_or_default(),
                    false => Vec::new(),
                };
                defined
                    .into_iter()
                    .map(|definition| Symbol {
                        name: name.to_string(),
                        kind: definition.kind,
                        location: Location {
                            path: path.clone(),
                            line: definition.line,
                            column: definition.column,
                        },
                        text: parse::line_text(&source, definition.line),
                    })
                    .collect::<Vec<_>>()
            })
            .buffer_unordered(PARALLEL)
            .concat()
            .await;
        found.sort_by(|a, b| {
            (&a.location.path, a.location.line, a.location.column).cmp(&(
                &b.location.path,
                b.location.line,
                b.location.column,
            ))
        });
        Ok(found)
    }

    async fn references(&self, name: &str) -> Result<References> {
        let mut state = self.state.lock().await;
        self.bring_up_to_date(&mut state).await?;
        let Some(id) = state.name_ids.get(name).copied() else {
            return Ok(References::default());
        };
        // The files that hold the name, each with the places it is defined.
        let mut holders: Vec<(PathBuf, Language, Vec<(u32, u32)>)> = state
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                let held = entry.held.as_ref()?;
                held.names.binary_search(&id).ok()?;
                let defined = held
                    .definitions
                    .iter()
                    .filter(|definition| definition.name == id)
                    .map(|definition| (definition.line, definition.column))
                    .collect();
                Some((path.clone(), entry.language, defined))
            })
            .collect();
        drop(state);
        let files_left = holders.len().saturating_sub(MAX_REFERENCE_FILES);
        holders.truncate(MAX_REFERENCE_FILES);

        let files = &self.files;
        let mut places: Vec<Occurrence> = futures_util::stream::iter(holders)
            .map(|(path, language, defined)| async move {
                let Ok(source) = files.read(&path).await else {
                    return Vec::new();
                };
                let name = name.to_string();
                let found = tokio::task::spawn_blocking(move || {
                    parse::occurrences(language, &source, &name)
                })
                .await
                .unwrap_or_default();
                found
                    .into_iter()
                    .map(|place| Occurrence {
                        is_definition: defined.contains(&(place.line, place.column)),
                        location: Location {
                            path: path.clone(),
                            line: place.line,
                            column: place.column,
                        },
                        text: place.text,
                    })
                    .collect()
            })
            .buffer_unordered(PARALLEL)
            .concat()
            .await;
        places.sort_by(|a, b| {
            (&a.location.path, a.location.line, a.location.column).cmp(&(
                &b.location.path,
                b.location.line,
                b.location.column,
            ))
        });
        Ok(References { places, files_left })
    }

    /// Reads the file as it is now; the index itself is not used, so a
    /// file the listing leaves out has an outline too.
    async fn outline(&self, file: &Path) -> Result<Vec<Symbol>> {
        let language = Language::of(file).ok_or_else(|| Error::Unsupported(file.to_path_buf()))?;
        let source = self.files.read(file).await.map_err(Error::Files)?;
        let parsed = tokio::task::spawn_blocking(move || parse::parse(language, &source))
            .await
            .map_err(|error| Error::Files(error.to_string()))?;
        Ok(parsed
            .definitions
            .iter()
            .map(|definition| symbol(file, definition))
            .collect())
    }
}
