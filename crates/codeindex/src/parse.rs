//! Reads one source file: what it defines and which names occur in it.

use std::collections::BTreeSet;

use tree_sitter::{Node, Parser, QueryCursor, StreamingIterator, Tree};

use crate::SymbolKind;
use crate::language::Language;

/// The longest piece of a source line the index keeps or shows.
pub const MAX_LINE_CHARS: usize = 200;

/// One definition in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    pub kind: SymbolKind,
    /// Line and column of the name. Both start at 1; the column counts
    /// bytes.
    pub line: u32,
    pub column: u32,
    /// The source line the name is on.
    pub text: String,
}

/// One place a name occurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub line: u32,
    pub column: u32,
    pub text: String,
}

/// What the index keeps of one file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parsed {
    /// In file order.
    pub definitions: Vec<Definition>,
    /// Every name that occurs in the code, each once, sorted. Names in
    /// comments and in string literals are not among them.
    pub names: Vec<String>,
}

fn tree(language: Language, source: &[u8]) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    parser.parse(source, None)
}

/// Calls `found` for every name in the tree: the leaves whose kind is some
/// sort of identifier.
fn each_name<'tree>(tree: &'tree Tree, mut found: impl FnMut(Node<'tree>)) {
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.child_count() == 0 && node.kind().contains("identifier") {
            found(node);
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

/// The lines of a file, for showing the line a name is on.
struct Lines<'source> {
    source: &'source [u8],
    starts: Vec<usize>,
}

impl<'source> Lines<'source> {
    fn new(source: &'source [u8]) -> Self {
        let mut starts = vec![0];
        starts.extend(
            source
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'\n')
                .map(|(at, _)| at + 1),
        );
        Self { source, starts }
    }

    /// The line with this row (from 0), without its end and cut to
    /// [`MAX_LINE_CHARS`].
    fn text(&self, row: usize) -> String {
        let Some(&start) = self.starts.get(row) else {
            return String::new();
        };
        let end = self
            .starts
            .get(row + 1)
            .map_or(self.source.len(), |next| next - 1);
        let line = String::from_utf8_lossy(&self.source[start..end.max(start)]);
        let line = line.trim_end();
        match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((cut, _)) => format!("{}...", &line[..cut]),
            None => line.to_string(),
        }
    }
}

/// The text of one line of a file (lines start at 1), as the index shows
/// it. Empty when the file has no such line.
pub fn line_text(source: &[u8], line: u32) -> String {
    let Some(row) = (line as usize).checked_sub(1) else {
        return String::new();
    };
    Lines::new(source).text(row)
}

fn position(node: Node<'_>) -> (u32, u32) {
    let point = node.start_position();
    (point.row as u32 + 1, point.column as u32 + 1)
}

/// Reads a file. A file the grammar cannot make sense of still gives what
/// could be read: the parser recovers from errors.
pub fn parse(language: Language, source: &[u8]) -> Parsed {
    let Some(tree) = tree(language, source) else {
        return Parsed::default();
    };
    let lines = Lines::new(source);

    let mut names = BTreeSet::new();
    each_name(&tree, |node| {
        if let Ok(name) = node.utf8_text(source) {
            names.insert(name.to_string());
        }
    });

    let mut definitions: Vec<Definition> = Vec::new();
    if let Ok(query) = language.definitions_query() {
        let capture_names = query.capture_names();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), source);
        while let Some(found) = matches.next() {
            let mut name = None;
            let mut kind = None;
            for capture in found.captures() {
                match capture_names.get(capture.index as usize) {
                    Some(&"name") => name = Some(capture.node),
                    Some(other) => {
                        if let Some(what) = other.strip_prefix("definition.") {
                            kind = Some(SymbolKind::of_tag(what));
                        }
                    }
                    None => {}
                }
            }
            let (Some(name), Some(kind)) = (name, kind) else {
                continue;
            };
            let Ok(text) = name.utf8_text(source) else {
                continue;
            };
            let (line, column) = position(name);
            definitions.push(Definition {
                name: text.to_string(),
                kind,
                line,
                column,
                text: lines.text(name.start_position().row),
            });
        }
    }
    // Several patterns can find one definition; the first one names it.
    definitions.sort_by_key(|definition| (definition.line, definition.column));
    definitions.dedup_by_key(|definition| (definition.line, definition.column));

    Parsed {
        definitions,
        names: names.into_iter().collect(),
    }
}

/// Every place `name` occurs in the code of a file, in file order.
pub fn occurrences(language: Language, source: &[u8], name: &str) -> Vec<Place> {
    let Some(tree) = tree(language, source) else {
        return Vec::new();
    };
    let lines = Lines::new(source);
    let mut places = Vec::new();
    each_name(&tree, |node| {
        if node.utf8_text(source) == Ok(name) {
            let (line, column) = position(node);
            places.push(Place {
                line,
                column,
                text: lines.text(node.start_position().row),
            });
        }
    });
    places
}
