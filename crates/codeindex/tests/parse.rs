//! What the parser finds in a file of each language.

use milyan_codeindex::parse::{occurrences, parse};
use milyan_codeindex::{Language, SymbolKind};

/// The definitions of a file as `kind name line`, in file order.
fn defined(language: Language, source: &str) -> Vec<String> {
    parse(language, source.as_bytes())
        .definitions
        .iter()
        .map(|definition| {
            format!(
                "{} {} {}",
                definition.kind.as_str(),
                definition.name,
                definition.line
            )
        })
        .collect()
}

#[test]
fn every_language_has_a_query_its_grammar_accepts() {
    for language in Language::ALL {
        if let Err(error) = language.definitions_query() {
            panic!("{language:?}: {error}");
        }
    }
}

#[test]
fn a_file_name_ending_names_the_language() {
    let of = |name: &str| Language::of(std::path::Path::new(name));
    assert_eq!(of("src/main.rs"), Some(Language::Rust));
    assert_eq!(of("a/b/view.tsx"), Some(Language::Tsx));
    assert_eq!(of("include/x.h"), Some(Language::C));
    assert_eq!(of("x.hpp"), Some(Language::Cpp));
    assert_eq!(of("README.md"), None);
    assert_eq!(of("Makefile"), None);
}

#[test]
fn rust() {
    let source = "\
pub const LIMIT: u32 = 3;
pub struct Engine { speed: u32 }
pub enum Gear { Low, High }
pub trait Drive { fn go(&self); }
impl Drive for Engine {
    fn go(&self) { start(self.speed); }
}
pub fn start(speed: u32) {}
macro_rules! shout { () => {}; }
mod inner {}
";
    assert_eq!(
        defined(Language::Rust, source),
        [
            "constant LIMIT 1",
            "class Engine 2",
            "class Gear 3",
            "interface Drive 4",
            "method go 4",
            "method go 6",
            "function start 8",
            "macro shout 9",
            "module inner 10",
        ]
    );
}

#[test]
fn python() {
    let source = "\
LIMIT = 3

class Engine:
    def go(self):
        start(self.speed)

def start(speed):
    pass
";
    assert_eq!(
        defined(Language::Python, source),
        [
            "constant LIMIT 1",
            "class Engine 3",
            "function go 4",
            "function start 7",
        ]
    );
}

#[test]
fn javascript() {
    let source = "\
class Engine {
  go() { start(this.speed); }
}
function start(speed) {}
const stop = () => {};
";
    assert_eq!(
        defined(Language::JavaScript, source),
        [
            "class Engine 1",
            "method go 2",
            "function start 4",
            "function stop 5",
        ]
    );
}

#[test]
fn typescript_and_tsx() {
    let source = "\
interface Drive { go(): void }
type Speed = number;
enum Gear { Low, High }
class Engine implements Drive {
  go(): void { start(1); }
}
function start(speed: Speed): void {}
";
    let expected = [
        "interface Drive 1",
        "method go 1",
        "type Speed 2",
        "type Gear 3",
        "class Engine 4",
        "method go 5",
        "function start 7",
    ];
    assert_eq!(defined(Language::TypeScript, source), expected);
    assert_eq!(defined(Language::Tsx, source), expected);
}

#[test]
fn go() {
    let source = "\
package engine

type Engine struct{ speed int }

func (e *Engine) Go() { start(e.speed) }

func start(speed int) {}
";
    assert_eq!(
        defined(Language::Go, source),
        ["type Engine 3", "method Go 5", "function start 7"]
    );
}

#[test]
fn java() {
    let source = "\
interface Drive { void go(); }
enum Gear { LOW, HIGH }
class Engine implements Drive {
    public void go() { start(); }
    void start() {}
}
";
    assert_eq!(
        defined(Language::Java, source),
        [
            "interface Drive 1",
            "method go 1",
            "class Gear 2",
            "class Engine 3",
            "method go 4",
            "method start 5",
        ]
    );
}

#[test]
fn c() {
    let source = "\
#define LIMIT 3
#define SQUARE(x) ((x) * (x))
struct engine { int speed; };
typedef struct engine engine_t;
enum gear { LOW, HIGH };
void start(int speed);
void go(struct engine *e) { start(e->speed); }
";
    assert_eq!(
        defined(Language::C, source),
        [
            "macro LIMIT 1",
            "macro SQUARE 2",
            "class engine 3",
            "type engine_t 4",
            "type gear 5",
            "function start 6",
            "function go 7",
        ]
    );
}

#[test]
fn cpp() {
    let source = "\
namespace car {
class Engine {
 public:
  void go();
};
void Engine::go() { start(1); }
void start(int speed) {}
}
";
    assert_eq!(
        defined(Language::Cpp, source),
        [
            "module car 1",
            "class Engine 2",
            "function go 4",
            "method go 6",
            "function start 7",
        ]
    );
}

#[test]
fn a_definition_carries_its_line_and_the_column_of_its_name() {
    let parsed = parse(Language::Rust, b"\n    pub fn start(speed: u32) {}   \n");
    let start = &parsed.definitions[0];
    assert_eq!(start.kind, SymbolKind::Function);
    assert_eq!((start.line, start.column), (2, 12));
    // The line keeps its indent, which shows nesting, and loses its end.
    assert_eq!(start.text, "    pub fn start(speed: u32) {}");
}

#[test]
fn names_come_from_code_and_not_from_comments_or_strings() {
    let source = "\
// start is called below
fn go() { start(1); let text = \"start\"; }
fn start(speed: u32) {}
";
    let parsed = parse(Language::Rust, source.as_bytes());
    assert_eq!(parsed.names, ["go", "speed", "start", "text"]);

    let places = occurrences(Language::Rust, source.as_bytes(), "start");
    let at: Vec<(u32, u32)> = places
        .iter()
        .map(|place| (place.line, place.column))
        .collect();
    assert_eq!(at, [(2, 11), (3, 4)]);
    assert_eq!(
        places[0].text,
        "fn go() { start(1); let text = \"start\"; }"
    );
}

#[test]
fn a_name_inside_a_macro_call_is_found() {
    let source = "fn go() { println!(\"{}\", speed_limit); }";
    let places = occurrences(Language::Rust, source.as_bytes(), "speed_limit");
    assert_eq!(places.len(), 1);
}

#[test]
fn a_file_with_a_syntax_error_still_gives_what_could_be_read() {
    let source = "fn good() {}\nfn broken( {\nfn after() {}\n";
    let names: Vec<String> = parse(Language::Rust, source.as_bytes())
        .definitions
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(names.contains(&"good".to_string()), "{names:?}");
}

#[test]
fn a_long_line_is_cut() {
    let source = format!("fn start() {{ {} }}", "a();".repeat(200));
    let parsed = parse(Language::Rust, source.as_bytes());
    let text = &parsed.definitions[0].text;
    assert!(text.ends_with("..."));
    assert_eq!(
        text.chars().count(),
        milyan_codeindex::parse::MAX_LINE_CHARS + 3
    );
}

#[test]
fn bytes_that_are_not_text_do_no_harm() {
    let parsed = parse(Language::Python, &[0xff, 0xfe, b'\n', 0x00, 0x80]);
    assert!(parsed.definitions.is_empty());
}
