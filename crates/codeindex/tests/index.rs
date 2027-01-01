//! The index over files that change between questions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use milyan_codeindex::{
    CodeIndex, Error, Files, Index, Listed, Listing, MAX_FILE_BYTES, MAX_FILES,
    MAX_REFERENCE_FILES, SymbolKind,
};

/// Files in memory. The stamp of a file is its length and a counter that
/// goes up on every write, so a write of the same length still shows.
#[derive(Default)]
struct Memory {
    files: Mutex<BTreeMap<PathBuf, (Vec<u8>, u64)>>,
    writes: Mutex<u64>,
    reads: AtomicUsize,
    /// What `list` says in place of the files, when set.
    list_fails: Mutex<Option<String>>,
    list_cut: Mutex<bool>,
    /// A size to claim for every file, when set.
    claimed_bytes: Mutex<Option<u64>>,
}

impl Memory {
    fn write(&self, path: &str, content: &str) {
        let mut writes = self.writes.lock().unwrap();
        *writes += 1;
        self.files
            .lock()
            .unwrap()
            .insert(PathBuf::from(path), (content.as_bytes().to_vec(), *writes));
    }

    fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(Path::new(path));
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Files for Memory {
    async fn list(&self) -> Result<Listing, String> {
        if let Some(why) = self.list_fails.lock().unwrap().clone() {
            return Err(why);
        }
        let claimed = *self.claimed_bytes.lock().unwrap();
        let files = self
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, (content, written))| Listed {
                path: path.clone(),
                stamp: format!("{} {written}", content.len()),
                bytes: claimed.unwrap_or(content.len() as u64),
            })
            .collect();
        Ok(Listing {
            files,
            complete: !*self.list_cut.lock().unwrap(),
        })
    }

    async fn read(&self, path: &Path) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|(content, _)| content.clone())
            .ok_or_else(|| format!("{}: no such file", path.display()))
    }
}

fn repository() -> (Arc<Memory>, Index) {
    let memory = Arc::new(Memory::default());
    memory.write("src/engine.rs", "pub fn start(speed: u32) {}\n");
    memory.write(
        "src/car.rs",
        "use crate::engine::start;\n\npub fn drive() {\n    start(3);\n}\n",
    );
    memory.write("tools/run.py", "def start():\n    pass\n");
    memory.write("README.md", "start here\n");
    let index = Index::new(memory.clone());
    (memory, index)
}

fn at(places: &[milyan_codeindex::Occurrence]) -> Vec<String> {
    places
        .iter()
        .map(|place| {
            format!(
                "{}:{}{}",
                place.location.path.display(),
                place.location.line,
                if place.is_definition { " def" } else { "" }
            )
        })
        .collect()
}

#[tokio::test]
async fn a_definition_is_found_in_every_file_that_has_one() {
    let (_memory, index) = repository();
    let found = index.definition("start").await.unwrap();
    let places: Vec<String> = found
        .iter()
        .map(|symbol| {
            format!(
                "{}:{}",
                symbol.location.path.display(),
                symbol.location.line
            )
        })
        .collect();
    assert_eq!(places, ["src/engine.rs:1", "tools/run.py:1"]);
    assert_eq!(found[0].kind, SymbolKind::Function);
    assert_eq!(found[0].text, "pub fn start(speed: u32) {}");
    assert!(index.definition("missing").await.unwrap().is_empty());
}

#[tokio::test]
async fn references_name_every_use_and_mark_the_definitions() {
    let (_memory, index) = repository();
    let found = index.references("start").await.unwrap();
    assert_eq!(
        at(&found.places),
        [
            "src/car.rs:1",
            "src/car.rs:4",
            "src/engine.rs:1 def",
            "tools/run.py:1 def",
        ]
    );
    assert_eq!(found.files_left, 0);
    assert_eq!(found.places[1].text, "    start(3);");
    assert!(index.references("missing").await.unwrap().places.is_empty());
}

#[tokio::test]
async fn only_a_changed_file_is_read_again() {
    let (memory, index) = repository();
    index.refresh().await.unwrap();
    // Three source files; the README is in no language the index reads.
    assert_eq!(memory.reads(), 3);

    index.refresh().await.unwrap();
    assert_eq!(memory.reads(), 3, "nothing changed, nothing is read");

    memory.write("src/engine.rs", "pub fn begin(speed: u32) {}\n");
    index.refresh().await.unwrap();
    assert_eq!(memory.reads(), 4);
    let found = index.definition("begin").await.unwrap();
    assert_eq!(found.len(), 1);
    // One more read: the answer shows the line as it is in the file now.
    assert_eq!(memory.reads(), 5);
    assert_eq!(found[0].text, "pub fn begin(speed: u32) {}");
    let left = index.definition("start").await.unwrap();
    assert_eq!(left.len(), 1, "the old definition is gone: {left:?}");
    assert_eq!(left[0].location.path, Path::new("tools/run.py"));
}

#[tokio::test]
async fn a_change_of_the_same_length_is_seen() {
    let (memory, index) = repository();
    index.definition("start").await.unwrap();
    memory.write("src/engine.rs", "pub fn other(speed: u32) {}\n");
    assert_eq!(index.definition("other").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_new_file_is_added_and_a_removed_file_is_dropped() {
    let (memory, index) = repository();
    index.definition("start").await.unwrap();

    memory.write("src/brake.rs", "pub fn stop() {}\n");
    assert_eq!(index.definition("stop").await.unwrap().len(), 1);

    memory.remove("tools/run.py");
    let found = index.definition("start").await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(index.refresh().await.unwrap().files, 3);
}

#[tokio::test]
async fn an_outline_reads_the_file_as_it_is_now() {
    let (memory, index) = repository();
    let outline = index.outline(Path::new("src/car.rs")).await.unwrap();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].name, "drive");
    assert_eq!(outline[0].location.line, 3);
    // One read, of that file: an outline needs no index.
    assert_eq!(memory.reads(), 1);

    memory.write("src/car.rs", "pub fn park() {}\npub fn drive() {}\n");
    let names: Vec<String> = index
        .outline(Path::new("src/car.rs"))
        .await
        .unwrap()
        .into_iter()
        .map(|symbol| symbol.name)
        .collect();
    assert_eq!(names, ["park", "drive"]);
}

#[tokio::test]
async fn an_outline_of_a_file_in_no_known_language_is_refused() {
    let (_memory, index) = repository();
    let refused = index.outline(Path::new("README.md")).await.unwrap_err();
    assert_eq!(refused, Error::Unsupported(PathBuf::from("README.md")));
    assert!(refused.to_string().contains("rs, py"), "{refused}");

    let missing = index.outline(Path::new("src/none.rs")).await.unwrap_err();
    assert_eq!(missing, Error::Files("src/none.rs: no such file".into()));
}

#[tokio::test]
async fn a_list_that_fails_is_an_error_and_not_an_empty_answer() {
    let (memory, index) = repository();
    *memory.list_fails.lock().unwrap() = Some("cksum not found".into());
    assert_eq!(
        index.definition("start").await.unwrap_err(),
        Error::Files("cksum not found".into())
    );
    assert_eq!(
        index.references("start").await.unwrap_err(),
        Error::Files("cksum not found".into())
    );
}

#[tokio::test]
async fn coverage_says_what_was_left_out() {
    let (memory, index) = repository();
    let coverage = index.refresh().await.unwrap();
    assert_eq!(coverage.files, 3);
    assert!(coverage.is_complete());

    *memory.list_cut.lock().unwrap() = true;
    *memory.claimed_bytes.lock().unwrap() = Some(MAX_FILE_BYTES + 1);
    memory.write("src/big.rs", "pub fn huge() {}\n");
    let coverage = index.refresh().await.unwrap();
    assert_eq!(coverage.files, 3);
    assert_eq!(coverage.too_large, 1);
    assert!(coverage.list_cut);
    assert!(!coverage.is_complete());
    // The large file was not read.
    assert_eq!(memory.reads(), 3);
    assert!(index.definition("huge").await.unwrap().is_empty());
}

#[tokio::test]
async fn files_past_the_limit_are_counted_and_left_out() {
    let memory = Arc::new(Memory::default());
    for number in 0..MAX_FILES + 2 {
        memory.write(&format!("src/f{number:06}.py"), "x = 1\n");
    }
    let index = Index::new(memory.clone());
    let coverage = index.refresh().await.unwrap();
    assert_eq!(coverage.files, MAX_FILES);
    assert_eq!(coverage.over_limit, 2);
    assert!(!coverage.is_complete());
}

#[tokio::test]
async fn a_question_reads_a_limited_number_of_files() {
    let memory = Arc::new(Memory::default());
    for number in 0..MAX_REFERENCE_FILES + 5 {
        memory.write(&format!("src/f{number:04}.py"), "shared()\n");
    }
    let index = Index::new(memory.clone());
    let found = index.references("shared").await.unwrap();
    assert_eq!(found.places.len(), MAX_REFERENCE_FILES);
    assert_eq!(found.files_left, 5);
}

#[tokio::test]
async fn similar_names_help_when_a_name_is_not_found() {
    let (memory, index) = repository();
    memory.write("src/more.rs", "pub fn restart() {}\npub fn Start() {}\n");
    index.refresh().await.unwrap();
    assert_eq!(
        index.similar("START", 5).await,
        ["Start", "start", "restart"]
    );
    assert_eq!(index.similar("START", 1).await, ["Start"]);
    assert!(index.similar("zzz", 5).await.is_empty());
}

#[tokio::test]
async fn questions_asked_at_once_read_each_file_once() {
    let (memory, index) = repository();
    let index = Arc::new(index);
    let asked = (0..8).map(|_| {
        let index = index.clone();
        tokio::spawn(async move { index.refresh().await.unwrap().files })
    });
    for answer in futures::future::join_all(asked).await {
        assert_eq!(answer.unwrap(), 3);
    }
    assert_eq!(memory.reads(), 3);
}

#[test]
fn the_index_can_be_used_as_a_trait_object() {
    fn takes(_: &dyn CodeIndex) {}
    let (_memory, index) = repository();
    takes(&index);
}
