//! Runs the injection check's filter over every text file under a
//! directory and says how many files would make it ask the judge, and how
//! fast it reads. The filter costs no model call; each file it flags would
//! cost one when a session reads it.
//!
//! `cargo run --release --example injection_scan -- <directory> [--show]`
//!
//! With `--show`, the first match of each flagged file is printed.

use std::path::{Path, PathBuf};
use std::time::Instant;

use milyan::guardrails::input::injection_detector::suspicious;

const SKIPPED: [&str; 6] = [".git", "target", "node_modules", ".venv", "dist", "build"];

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if !SKIPPED.iter().any(|skipped| name == *skipped) {
                files(&path, found);
            }
        } else {
            found.push(path);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        eprintln!("usage: injection_scan <directory> [--show]");
        std::process::exit(2);
    };
    let show = args.next().as_deref() == Some("--show");
    let mut paths = Vec::new();
    files(Path::new(&dir), &mut paths);
    paths.sort();

    let mut bytes = 0usize;
    let mut texts = Vec::new();
    for path in &paths {
        if let Ok(text) = std::fs::read_to_string(path) {
            bytes += text.len();
            texts.push((path, text));
        }
    }
    let started = Instant::now();
    let mut flagged = 0usize;
    for (path, text) in &texts {
        let found = suspicious(text);
        if let Some(first) = found.first() {
            flagged += 1;
            if show {
                let line: String = text[first.clone()]
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(120)
                    .collect();
                println!("{} ({}): {line}", path.display(), found.len());
            }
        }
    }
    let took = started.elapsed();
    println!(
        "{} text files, {:.1} MB, {:.0} ms, {:.0} MB/s",
        texts.len(),
        bytes as f64 / 1e6,
        took.as_secs_f64() * 1e3,
        bytes as f64 / 1e6 / took.as_secs_f64()
    );
    println!("{flagged} files would be shown to the judge");
}
