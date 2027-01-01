//! Measures what one tool call costs in a Docker sandbox, with and without
//! the toolbox: a command that does nothing, a small file read and a small
//! file write, each many times. With a kubeconfig context and a namespace,
//! the same in a pod. With a directory, that directory is the workspace, so
//! the start and the end show what copying it into a pod and back costs;
//! use a copy, the run writes one file into it.
//!
//!   scripts/build-toolbox.sh
//!   cargo run --release --example call_latency -- target/toolbox-dist [image] [calls] \
//!       [context] [namespace] [workspace]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::docker::{DockerDriver, DockerOptions};
use milyan::sandbox::kubernetes::{KubernetesDriver, KubernetesOptions};
use milyan::sandbox::{ExecRequest, Sandbox, SandboxDriver, SandboxSpec};

/// Median and slowest of the samples, in milliseconds.
fn summary(mut samples: Vec<Duration>) -> String {
    samples.sort();
    let ms = |duration: &Duration| duration.as_secs_f64() * 1000.0;
    format!(
        "median {:7.2} ms   slowest {:7.2} ms",
        ms(&samples[samples.len() / 2]),
        samples.last().map(ms).unwrap_or_default()
    )
}

async fn measure(sandbox: &dyn Sandbox, calls: usize) -> milyan::Result<()> {
    let file = Path::new("note.txt");
    sandbox.write_file(file, b"a small file\n").await?;
    let (mut exec, mut read, mut write) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..calls {
        let started = Instant::now();
        sandbox
            .exec(ExecRequest {
                argv: vec!["true".into()],
                cwd: None,
                env: vec![],
                timeout: Some(Duration::from_secs(120)),
            })
            .await?;
        exec.push(started.elapsed());

        let started = Instant::now();
        sandbox.read_file(file).await?;
        read.push(started.elapsed());

        let started = Instant::now();
        sandbox.write_file(file, b"a small file\n").await?;
        write.push(started.elapsed());
    }
    println!("  command  {}", summary(exec));
    println!("  read     {}", summary(read));
    println!("  write    {}", summary(write));
    Ok(())
}

#[tokio::main]
async fn main() -> milyan::Result<()> {
    let mut args = std::env::args().skip(1);
    let toolbox_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/toolbox-dist".into()));
    let image = args.next().unwrap_or_else(|| "alpine:3.20".into());
    let calls: usize = args.next().and_then(|text| text.parse().ok()).unwrap_or(50);
    let cluster = args.next().zip(args.next());
    let given = args.next().map(PathBuf::from);
    let workdir = given.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("milyan-latency-{}", std::process::id()))
    });
    std::fs::create_dir_all(&workdir).map_err(|error| milyan::Error::Sandbox(error.to_string()))?;

    let mut drivers: Vec<(&str, Box<dyn SandboxDriver>)> = Vec::new();
    for (label, toolbox_dir) in [
        ("docker exec", None),
        ("docker toolbox", Some(toolbox_dir.clone())),
    ] {
        let options = DockerOptions {
            toolbox_dir,
            ..DockerOptions::default()
        };
        drivers.push((label, Box::new(DockerDriver::new(&workdir, options))));
    }
    if let Some((context, namespace)) = &cluster {
        for (label, toolbox_dir) in [
            ("kubectl exec", None),
            ("pod toolbox", Some(toolbox_dir.clone())),
        ] {
            let mut options = KubernetesOptions::new(context, namespace);
            options.toolbox_dir = toolbox_dir;
            options.max_lifetime = Duration::from_secs(30 * 60);
            drivers.push((label, Box::new(KubernetesDriver::new(&workdir, options))));
        }
    }
    for (label, driver) in drivers {
        let spec = SandboxSpec {
            tenant: TenantId::new("latency"),
            session: SessionId::new(label.replace(' ', "-")),
            image: image.clone(),
        };
        let started = Instant::now();
        let sandbox = driver.create(&spec).await?;
        println!(
            "{label}: {image}, {calls} calls of each kind, start {:.2} s",
            started.elapsed().as_secs_f64()
        );
        let measured = measure(sandbox.as_ref(), calls).await;
        let started = Instant::now();
        sandbox.destroy().await?;
        println!("  end      {:.2} s", started.elapsed().as_secs_f64());
        measured?;
    }
    if given.is_none() {
        let _ = std::fs::remove_dir_all(&workdir);
    }
    Ok(())
}
