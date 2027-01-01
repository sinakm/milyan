//! Runs the redactor over every text file under a directory and says what
//! it would remove and how fast it reads. For judging false alarms on a
//! repository before a session works in it.
//!
//! `cargo run --release --example redaction_scan -- <directory> [--show]`
//!
//! With `--show`, each line with a hit is printed after redaction, so the
//! output never holds a credential.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use milyan::secrets::redactor::Redactor;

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
        eprintln!("usage: redaction_scan <directory> [--show]");
        std::process::exit(2);
    };
    let show = args.next().as_deref() == Some("--show");
    let mut paths = Vec::new();
    files(Path::new(&dir), &mut paths);
    paths.sort();

    let redactor = Redactor::builtin();
    let mut bytes = 0usize;
    let mut read = 0usize;
    let mut with_hits = 0usize;
    let mut texts = Vec::new();
    for path in &paths {
        if let Ok(text) = std::fs::read_to_string(path) {
            bytes += text.len();
            read += 1;
            texts.push((path, text));
        }
    }
    let started = Instant::now();
    let mut by_file: BTreeMap<&PathBuf, usize> = BTreeMap::new();
    for (path, text) in &texts {
        let redacted = redactor.redact(text);
        if redacted.hits > 0 {
            with_hits += 1;
            by_file.insert(path, redacted.hits);
            if show {
                for line in redacted
                    .text
                    .lines()
                    .filter(|line| line.contains("[REDACTED:"))
                {
                    let line: String = line.trim().chars().take(160).collect();
                    println!("{}: {line}", path.display());
                }
            }
        }
    }
    let took = started.elapsed();
    println!(
        "{read} text files, {:.1} MB, {:.0} ms, {:.0} MB/s",
        bytes as f64 / 1e6,
        took.as_secs_f64() * 1e3,
        bytes as f64 / 1e6 / took.as_secs_f64()
    );
    println!("{with_hits} files with a hit");
    for (name, count) in redactor.hits() {
        println!("  {name}: {count}");
    }
}
