//! How long the code index takes over a directory on this machine.
//!
//! `cargo run --release --example code_index_time -- <directory> [symbol]`
//!
//! Prints the time of the first question, which reads and parses every
//! file, and of the questions after it, which list the files and find
//! nothing changed.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::local::LocalDriver;
use milyan::sandbox::{Sandbox, SandboxDriver, SandboxSpec};
use milyan::tools::code::SandboxFiles;
use milyan_codeindex::{CodeIndex, Index};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let directory = arguments
        .next()
        .ok_or("usage: code_index_time <directory> [symbol]")?;
    let symbol = arguments.next().unwrap_or_else(|| "new".to_string());

    let sandbox: Arc<dyn Sandbox> = Arc::from(
        LocalDriver::new(Path::new(&directory))
            .create(&SandboxSpec {
                tenant: TenantId::new("local"),
                session: SessionId::new("code-index-time"),
                image: "none".into(),
            })
            .await?,
    );
    let index = Index::new(Arc::new(SandboxFiles::new(sandbox)));

    let started = Instant::now();
    let coverage = index.refresh().await?;
    println!("first question:  {:>8.1} ms  {coverage:?}", millis(started));

    let started = Instant::now();
    index.refresh().await?;
    println!("nothing changed: {:>8.1} ms", millis(started));

    let started = Instant::now();
    let found = index.definition(&symbol).await?;
    println!(
        "definition({symbol}): {:>8.1} ms  {} found",
        millis(started),
        found.len()
    );

    let started = Instant::now();
    let found = index.references(&symbol).await?;
    println!(
        "references({symbol}): {:>8.1} ms  {} places, {} files not read",
        millis(started),
        found.places.len(),
        found.files_left
    );
    Ok(())
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}
