//! The languages the index reads, each with its grammar and the query that
//! finds its definitions.

use std::path::Path;
use std::sync::OnceLock;

use tree_sitter::Query;

/// A language the index can parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Java,
    C,
    Cpp,
}

/// Definitions the grammars' own tag queries leave out.
const RUST_EXTRA: &str = r#"
(const_item name: (identifier) @name) @definition.constant
(static_item name: (identifier) @name) @definition.constant
(function_signature_item name: (identifier) @name) @definition.method
"#;

const TYPESCRIPT_EXTRA: &str = r#"
(class_declaration name: (type_identifier) @name) @definition.class
(type_alias_declaration name: (type_identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.type
"#;

const JAVA_EXTRA: &str = r#"
(enum_declaration name: (identifier) @name) @definition.class
(record_declaration name: (identifier) @name) @definition.class
"#;

const C_EXTRA: &str = r#"
(preproc_def name: (identifier) @name) @definition.macro
(preproc_function_def name: (identifier) @name) @definition.macro
"#;

const CPP_EXTRA: &str = r#"
(preproc_def name: (identifier) @name) @definition.macro
(preproc_function_def name: (identifier) @name) @definition.macro
(namespace_definition name: (namespace_identifier) @name) @definition.module
"#;

impl Language {
    /// Every language, in a fixed order.
    pub const ALL: [Language; 9] = [
        Language::Rust,
        Language::Python,
        Language::JavaScript,
        Language::TypeScript,
        Language::Tsx,
        Language::Go,
        Language::Java,
        Language::C,
        Language::Cpp,
    ];

    /// File name endings of this language, without the dot.
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Language::Rust => &["rs"],
            Language::Python => &["py", "pyi"],
            Language::JavaScript => &["js", "jsx", "mjs", "cjs"],
            Language::TypeScript => &["ts", "mts", "cts"],
            Language::Tsx => &["tsx"],
            Language::Go => &["go"],
            Language::Java => &["java"],
            Language::C => &["c", "h"],
            Language::Cpp => &["cc", "cpp", "cxx", "hh", "hpp", "hxx"],
        }
    }

    /// The language of a file, from the ending of its name.
    pub fn of(path: &Path) -> Option<Language> {
        let extension = path.extension()?.to_str()?;
        Language::ALL
            .into_iter()
            .find(|language| language.extensions().contains(&extension))
    }

    /// Every file name ending the index reads.
    pub fn all_extensions() -> impl Iterator<Item = &'static str> {
        Language::ALL
            .into_iter()
            .flat_map(|language| language.extensions().iter().copied())
    }

    pub(crate) fn grammar(self) -> tree_sitter::Language {
        match self {
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::Go => tree_sitter_go::LANGUAGE.into(),
            Language::Java => tree_sitter_java::LANGUAGE.into(),
            Language::C => tree_sitter_c::LANGUAGE.into(),
            Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        }
    }

    /// The text of the query that finds definitions: the grammar's own tag
    /// query and the additions above.
    fn definitions_source(self) -> String {
        match self {
            Language::Rust => [tree_sitter_rust::TAGS_QUERY, RUST_EXTRA].concat(),
            Language::Python => tree_sitter_python::TAGS_QUERY.to_string(),
            Language::JavaScript => tree_sitter_javascript::TAGS_QUERY.to_string(),
            // TypeScript's tag query holds only what JavaScript's lacks.
            Language::TypeScript | Language::Tsx => [
                tree_sitter_javascript::TAGS_QUERY,
                tree_sitter_typescript::TAGS_QUERY,
                TYPESCRIPT_EXTRA,
            ]
            .concat(),
            Language::Go => tree_sitter_go::TAGS_QUERY.to_string(),
            Language::Java => [tree_sitter_java::TAGS_QUERY, JAVA_EXTRA].concat(),
            Language::C => [tree_sitter_c::TAGS_QUERY, C_EXTRA].concat(),
            Language::Cpp => [tree_sitter_cpp::TAGS_QUERY, CPP_EXTRA].concat(),
        }
    }

    /// The compiled query that finds definitions. Compiled once per
    /// language. An `Err` holds what the grammar said against the query.
    pub fn definitions_query(self) -> Result<&'static Query, &'static str> {
        static QUERIES: [OnceLock<Result<Query, String>>; 9] = [const { OnceLock::new() }; 9];
        let slot = Language::ALL
            .iter()
            .position(|language| *language == self)
            .unwrap_or(0);
        QUERIES[slot]
            .get_or_init(|| {
                Query::new(&self.grammar(), &self.definitions_source())
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(String::as_str)
    }
}
