//! The Docker sandbox: the commands it builds, and a real container when a
//! Docker engine is there.
//!
//! The tests that need an engine skip themselves when `docker` does not
//! answer. With `MILYAN_REQUIRE_DOCKER=1`, as in CI, a missing engine is a
//! failure instead, so the tests cannot be skipped without anyone noticing.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use milyan::Error;
use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::docker::{
    CA_BUNDLE, DockerDriver, DockerOptions, LIMIT_SCRIPT, Layout, Network, WORKSPACE,
    container_name, container_path, exec_args, layout_path, network_args, network_name,
    parse_cgroup, proxy_args, proxy_name, run_args,
};
use milyan::sandbox::egress::DEFAULT_PROXY_IMAGE;
use milyan::sandbox::{ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec};

/// Small, and has `sh`, `cat`, `setsid` and `grep`.
const IMAGE: &str = "alpine:3.20";

fn spec(session: &str) -> SandboxSpec {
    SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new(session),
        image: IMAGE.into(),
    }
}

fn words(args: &[String]) -> String {
    args.join(" ")
}

#[test]
fn a_container_starts_locked_down() {
    let args = run_args(
        "milyan-s-1",
        &spec("s-1"),
        Path::new("/home/me/work"),
        &DockerOptions::default(),
        Some("501:20"),
    );
    let line = words(&args);
    assert!(line.starts_with("run --detach --init --name milyan-s-1 "));
    for part in [
        "--cap-drop ALL",
        "--security-opt no-new-privileges",
        "--pids-limit 512",
        "--network none",
        "--user 501:20",
        "--volume /home/me/work:/workspace",
        "--workdir /workspace",
        "--label milyan.tenant=tenant-a",
        "--label milyan.session=s-1",
    ] {
        assert!(line.contains(part), "missing {part} in: {line}");
    }
    // The image comes after every option, then the argument of `sleep`.
    assert!(line.ends_with("--entrypoint sleep alpine:3.20 2147483647"));
    // One directory is mounted and nothing else.
    assert_eq!(args.iter().filter(|arg| *arg == "--volume").count(), 1);
    assert!(!line.contains("--memory") && !line.contains("--cpus"));
}

#[test]
fn network_and_caps_follow_the_options() {
    let options = DockerOptions {
        network: Network::Open,
        memory_mb: Some(2048),
        cpus: Some(1.5),
        layout: Layout::Workspace,
        ca_cert: None,
        toolbox_dir: None,
    };
    let line = words(&run_args(
        "c",
        &spec("s-1"),
        Path::new("/w"),
        &options,
        None,
    ));
    assert!(!line.contains("--network"));
    assert!(line.contains("--memory 2048m"));
    assert!(line.contains("--cpus 1.5"));
    assert!(!line.contains("--user"));
}

#[test]
fn a_command_with_a_limit_runs_under_the_limit_script() {
    let request = ExecRequest {
        argv: vec!["sh".into(), "-c".into(), "echo $A; ls".into()],
        cwd: None,
        env: vec![("A".into(), "1 2".into())],
        timeout: Some(Duration::from_secs(120)),
    };
    assert_eq!(
        exec_args("c", &request, Some("/workspace/src")),
        [
            "exec",
            "--workdir",
            "/workspace/src",
            "--env",
            "A=1 2",
            "c",
            "sh",
            "-c",
            LIMIT_SCRIPT,
            "sh",
            "120",
            "sh",
            "-c",
            // One argument: Docker gets it as written, no shell on the way.
            "echo $A; ls",
        ]
    );
    let unlimited = ExecRequest {
        timeout: None,
        env: vec![],
        ..request
    };
    assert_eq!(
        exec_args("c", &unlimited, Some(WORKSPACE))[..4],
        ["exec", "--workdir", "/workspace", "c"]
    );
}

#[test]
fn paths_stay_under_the_workspace() {
    let path = |text: &str| container_path(Path::new(text));
    assert_eq!(path("src/main.py").as_deref(), Ok("/workspace/src/main.py"));
    assert_eq!(path("./a.txt").as_deref(), Ok("/workspace/a.txt"));
    assert_eq!(path("/workspace/a.txt").as_deref(), Ok("/workspace/a.txt"));
    assert_eq!(path("").as_deref(), Ok("/workspace"));
    for outside in ["../a.txt", "src/../../etc/passwd", "/etc/passwd"] {
        assert_eq!(
            path(outside),
            Err(Error::Sandbox(format!(
                "{outside} is outside the workspace"
            )))
        );
    }
}

#[test]
fn the_image_layout_mounts_nothing_and_keeps_what_the_image_sets() {
    let options = DockerOptions {
        network: Network::Open,
        memory_mb: Some(2048),
        cpus: Some(1.0),
        layout: Layout::Image,
        ca_cert: None,
        toolbox_dir: None,
    };
    let args = run_args(
        "c",
        &spec("s-1"),
        Path::new("/home/me/work"),
        &options,
        Some("501:20"),
    );
    let line = words(&args);
    // No host directory, and the image's own working directory, user,
    // capabilities and environment.
    for absent in [
        "--volume",
        "--workdir",
        "--user",
        "--cap-drop",
        "--security-opt",
        "--env",
        "--network",
    ] {
        assert!(!args.iter().any(|arg| arg == absent), "{absent} in: {line}");
    }
    for part in [
        "--pids-limit 4096",
        "--memory 2048m",
        "--cpus 1",
        "--label milyan.session=s-1",
    ] {
        assert!(line.contains(part), "missing {part} in: {line}");
    }
    assert!(line.ends_with("--entrypoint sleep alpine:3.20 2147483647"));

    // A command starts where the image says, and any path may be named.
    let request = ExecRequest {
        argv: vec!["ls".into()],
        cwd: None,
        env: vec![],
        timeout: None,
    };
    assert_eq!(exec_args("c", &request, None), ["exec", "c", "ls"]);
    let path = |text: &str| layout_path(Layout::Image, Path::new(text));
    assert_eq!(path("/etc/hosts").as_deref(), Ok("/etc/hosts"));
    assert_eq!(path("src/a.py").as_deref(), Ok("src/a.py"));
    assert_eq!(
        layout_path(Layout::Workspace, Path::new("/etc/hosts")),
        Err(Error::Sandbox("/etc/hosts is outside the workspace".into()))
    );
}

#[test]
fn container_names_use_only_characters_docker_accepts() {
    let name = container_name(&spec("s 1/é"));
    assert!(name.starts_with("milyan-s-1---"), "{name}");
    assert!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    );
}

#[test]
fn resource_use_is_read_from_the_control_group() {
    let text = "usage_usec 2500999\nuser_usec 2000000\nsystem_usec 500999\nmemory 41943040\n";
    assert_eq!(
        parse_cgroup(text),
        Some(ResourceStats {
            cpu_millis: 2500,
            memory_bytes: 41_943_040,
        })
    );
    assert_eq!(parse_cgroup("usage_usec 5\n"), None);
    assert_eq!(parse_cgroup("memory \nusage_usec 5\n"), None);
    assert_eq!(parse_cgroup(""), None);
}

/// Whether a Docker engine answers. Panics instead of saying no when the
/// environment says an engine must be there.
fn docker_is_there() -> bool {
    let answers = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !answers {
        assert!(
            std::env::var("MILYAN_REQUIRE_DOCKER").is_err(),
            "MILYAN_REQUIRE_DOCKER is set and no Docker engine answers"
        );
        eprintln!("skipped: no Docker engine answers");
    }
    answers
}

fn sh(script: &str, timeout: Option<u64>) -> ExecRequest {
    ExecRequest {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout: timeout.map(Duration::from_secs),
    }
}

fn listed(name: &str) -> bool {
    let output = Command::new("docker")
        .args([
            "ps",
            "--all",
            "--quiet",
            "--filter",
            &format!("name=^{name}$"),
        ])
        .output()
        .expect("docker ps runs");
    !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

async fn start(dir: &TempDir, session: &str, options: DockerOptions) -> Box<dyn Sandbox> {
    DockerDriver::new(dir.path(), options)
        .create(&spec(session))
        .await
        .expect("container starts")
}

#[tokio::test]
async fn a_real_container_runs_commands_and_shares_only_the_workspace() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("from-host.txt"), "host wrote this\n").expect("writes");
    let session = "it-run";
    let sandbox = start(&dir, session, DockerOptions::default()).await;
    let name = container_name(&spec(session));
    assert!(listed(&name));

    // Commands start in the workspace and see the host's file.
    let output = sandbox
        .exec(sh("pwd && cat from-host.txt", Some(30)))
        .await
        .expect("runs");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
    assert_eq!(output.stdout, "/workspace\nhost wrote this\n");

    // Exit codes and stderr come back as they are.
    let output = sandbox
        .exec(sh("echo oops >&2; exit 3", Some(30)))
        .await
        .expect("runs");
    assert_eq!((output.exit_code, output.stderr.as_str()), (3, "oops\n"));

    // Working directory and environment of one command.
    sandbox
        .write_file(Path::new("sub/dir/new.txt"), b"written through the sandbox")
        .await
        .expect("writes");
    let output = sandbox
        .exec(ExecRequest {
            argv: vec!["sh".into(), "-c".into(), "echo $GREETING; ls".into()],
            cwd: Some("sub/dir".into()),
            env: vec![("GREETING".into(), "hello there".into())],
            timeout: Some(Duration::from_secs(30)),
        })
        .await
        .expect("runs");
    assert_eq!(output.stdout, "hello there\nnew.txt\n");

    // Files go both ways through the mount, bytes unchanged.
    assert_eq!(
        std::fs::read(dir.path().join("sub/dir/new.txt")).expect("on the host"),
        b"written through the sandbox"
    );
    let bytes: Vec<u8> = (0..=255).collect();
    sandbox
        .write_file(Path::new("bytes.bin"), &bytes)
        .await
        .expect("writes");
    assert_eq!(
        sandbox.read_file(Path::new("bytes.bin")).await.as_deref(),
        Ok(bytes.as_slice())
    );
    assert!(matches!(
        sandbox.read_file(Path::new("missing.txt")).await,
        Err(Error::Sandbox(message)) if message.starts_with("cannot read missing.txt:")
    ));
    assert!(sandbox.read_file(Path::new("/etc/passwd")).await.is_err());

    // The container holds none of the harness's environment, has no
    // network, and does not run as root.
    let output = sandbox
        .exec(sh("env | cut -d= -f1 | sort | tr '\\n' ' '", Some(30)))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "HOME HOSTNAME PATH PWD SHLVL ");
    let output = sandbox
        .exec(sh("ls /sys/class/net | tr '\\n' ' '; id -u", Some(30)))
        .await
        .expect("runs");
    let (interfaces, uid) = output.stdout.split_once(' ').expect("two parts");
    assert_eq!(interfaces, "lo");
    assert_ne!(uid.trim(), "0");
    // Outside the workspace the file system refuses writes from this user.
    let output = sandbox
        .exec(sh("touch /etc/owned", Some(30)))
        .await
        .expect("runs");
    assert_ne!(output.exit_code, 0);

    let stats = sandbox.stats().await.expect("stats");
    assert!(stats.memory_bytes > 0);

    sandbox.destroy().await.expect("removed");
    assert!(!listed(&name));
    // The workspace is the host's directory and stays.
    assert!(dir.path().join("from-host.txt").is_file());
}

#[tokio::test]
async fn a_command_past_its_limit_is_ended_inside_the_container() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let sandbox = start(&dir, "it-timeout", DockerOptions::default()).await;

    let started = Instant::now();
    let output = sandbox
        .exec(sh(
            "echo started > marker; sleep 60; echo late >> marker",
            Some(1),
        ))
        .await
        .expect("runs");
    assert_eq!(output.exit_code, 124);
    assert_eq!(output.stderr, "timed out after 1 s");
    assert!(started.elapsed() < Duration::from_secs(20));

    // The command and what it started are gone from the container, not
    // only from the host.
    let output = sandbox
        .exec(sh(
            "ps -o args | grep -c '[s]leep 60'; cat marker",
            Some(30),
        ))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "0\nstarted\n");

    // The command before this one had a limit of 30 s and ended inside
    // it. Its watcher, a `sleep 30`, is gone too. A command that ignores
    // TERM is forced out.
    let output = sandbox
        .exec(sh("ps -o args | grep -cx 'sleep 30'", Some(31)))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "0\n");
    let output = sandbox
        .exec(sh("trap '' TERM; sleep 60 & wait", Some(1)))
        .await
        .expect("runs");
    assert_eq!(output.stderr, "timed out after 1 s");
    let output = sandbox
        .exec(sh("ps -o args | grep -c '[s]leep 60'", Some(30)))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "0\n");

    sandbox.destroy().await.expect("removed");
}

#[test]
fn extra_certificate_authorities_are_announced_to_programs() {
    let with = DockerOptions {
        ca_cert: Some("/home/me/corporate.pem".into()),
        ..DockerOptions::default()
    };
    let line = words(&run_args("c", &spec("s-1"), Path::new("/w"), &with, None));
    for variable in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"] {
        let part = format!("--env {variable}={CA_BUNDLE}");
        assert!(line.contains(&part), "missing {part} in: {line}");
    }
    // The file's text goes in after the start; the file is not mounted.
    assert!(!line.contains("corporate.pem"));
    let without = words(&run_args(
        "c",
        &spec("s-1"),
        Path::new("/w"),
        &DockerOptions::default(),
        None,
    ));
    assert!(!without.contains("SSL_CERT_FILE"));
}

#[tokio::test]
async fn extra_certificate_authorities_reach_every_bundle_of_the_image() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let pem = "-----BEGIN CERTIFICATE-----\nbWlseWFu\n-----END CERTIFICATE-----\n";
    let file = dir.path().join("corporate.pem");
    std::fs::write(&file, pem).expect("writes");
    // Both layouts: the locked-down one runs as an ordinary user, and the
    // certificates still go in.
    for (session, layout) in [
        ("it-ca-workspace", Layout::Workspace),
        ("it-ca-image", Layout::Image),
    ] {
        let options = DockerOptions {
            layout,
            ca_cert: Some(file.clone()),
            ..DockerOptions::default()
        };
        let sandbox = start(&dir, session, options).await;
        let output = sandbox
            .exec(sh(
                "grep -c bWlseWFu /etc/ssl/certs/ca-certificates.crt /usr/local/share/ca-certificates/milyan-extra.crt; \
                 grep -c 'BEGIN CERTIFICATE' /etc/ssl/certs/ca-certificates.crt | awk '{print ($1 > 1)}'; echo $SSL_CERT_FILE",
                Some(30),
            ))
            .await
            .expect("runs");
        // Added to the image's own authorities, not put in their place.
        assert_eq!(
            output.stdout,
            "/etc/ssl/certs/ca-certificates.crt:1\n/usr/local/share/ca-certificates/milyan-extra.crt:1\n1\n/etc/ssl/certs/ca-certificates.crt\n",
            "{layout:?}"
        );
        sandbox.destroy().await.expect("removed");
    }

    let gone = DockerOptions {
        ca_cert: Some(dir.path().join("no-such.pem")),
        ..DockerOptions::default()
    };
    let error = DockerDriver::new(dir.path(), gone)
        .create(&spec("it-ca-gone"))
        .await
        .err()
        .expect("fails");
    assert!(
        matches!(&error, Error::Sandbox(message) if message.starts_with("cannot read the certificate file")),
        "{error:?}"
    );
    assert!(!listed(&container_name(&spec("it-ca-gone"))));
}

#[tokio::test]
async fn caps_are_applied_and_a_bad_image_is_reported() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let options = DockerOptions {
        network: Network::Open,
        memory_mb: Some(64),
        cpus: Some(0.5),
        layout: Layout::Workspace,
        ca_cert: None,
        toolbox_dir: None,
    };
    let sandbox = start(&dir, "it-caps", options).await;
    let output = sandbox
        .exec(sh(
            "cat /sys/fs/cgroup/memory.max; cat /sys/fs/cgroup/cpu.max; ls /sys/class/net | grep -c eth",
            Some(30),
        ))
        .await
        .expect("runs");
    assert_eq!(output.stdout, "67108864\n50000 100000\n1\n");
    sandbox.destroy().await.expect("removed");

    let mut missing = spec("it-bad-image");
    missing.image = "milyan-no-such-image:0".into();
    let error = DockerDriver::new(dir.path(), DockerOptions::default())
        .create(&missing)
        .await
        .err()
        .expect("fails");
    assert!(
        matches!(&error, Error::Sandbox(message) if message.starts_with("cannot start a container from milyan-no-such-image:0:")),
        "{error:?}"
    );
    assert!(!listed(&container_name(&missing)));
}

fn hosts_only(hosts: &[&str]) -> DockerOptions {
    DockerOptions {
        network: Network::Hosts {
            hosts: hosts.iter().map(|host| host.to_string()).collect(),
            proxy_image: DEFAULT_PROXY_IMAGE.into(),
        },
        ..DockerOptions::default()
    }
}

#[test]
fn a_container_limited_to_hosts_joins_a_closed_network_and_is_sent_to_the_proxy() {
    let options = hosts_only(&["pypi.org", "*.pythonhosted.org"]);
    let spec = spec("s-1");
    let line = words(&run_args(
        "milyan-s-1",
        &spec,
        Path::new("/w"),
        &options,
        None,
    ));
    for part in [
        "--network milyan-s-1-net",
        "--env HTTP_PROXY=http://egress-proxy:3128",
        "--env HTTPS_PROXY=http://egress-proxy:3128",
        "--env http_proxy=http://egress-proxy:3128",
        "--env https_proxy=http://egress-proxy:3128",
        "--env NO_PROXY=localhost,127.0.0.1,::1",
        // Still locked down as any other container.
        "--cap-drop ALL",
    ] {
        assert!(line.contains(part), "missing {part} in: {line}");
    }

    // The network says whose it is and which process made it, as every
    // container does: `milyan sweep` reads that.
    let owner = milyan::sandbox::sweep::Owner::here();
    assert_eq!(
        words(&network_args("milyan-s-1", &spec)),
        format!(
            "network create --internal --label milyan.tenant=tenant-a \
             --label milyan.session=s-1 --label milyan.owner-host={} \
             --label milyan.owner-pid={} milyan-s-1-net",
            owner.host, owner.pid
        )
    );
    assert_eq!(network_name("milyan-s-1"), "milyan-s-1-net");
    assert_eq!(proxy_name("milyan-s-1"), "milyan-s-1-proxy");

    let proxy = proxy_args("milyan-s-1", &spec, &["pypi.org".into()], "some/squid:1");
    let line = words(&proxy);
    assert!(line.starts_with("run --detach --name milyan-s-1-proxy "));
    // Its way out is Docker's ordinary network: no --network here.
    assert!(!line.contains("--network"));
    assert!(line.contains("--label milyan.session=s-1"));
    assert!(line.contains("--memory 256m"));
    assert!(line.contains("--entrypoint sh some/squid:1 -c "));
    let config = proxy
        .iter()
        .find_map(|arg| arg.strip_prefix("SQUID_CONF="))
        .expect("the config travels in the environment");
    assert!(config.contains("acl allowed dstdom_regex -n -i ^pypi\\.org$\n"));
}

/// Fetches `url` in the sandbox and gives curl's exit code and what it
/// printed: the HTTP status on success. `-k`: the test is about who can be
/// reached, and some networks re-sign TLS traffic.
async fn fetch(sandbox: &dyn Sandbox, options: &str, url: &str) -> (i32, String) {
    let script = format!("curl -sk -o /dev/null -m 20 -w '%{{http_code}}' {options} {url}");
    let output = sandbox.exec(sh(&script, Some(40))).await.expect("runs");
    (output.exit_code, output.stdout)
}

#[tokio::test]
async fn a_real_container_reaches_the_listed_hosts_and_no_other() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let session = "it-egress";
    let mut spec = spec(session);
    // Has curl; alpine does not, and cannot install it from here.
    spec.image = "curlimages/curl:8.11.1".into();
    let sandbox = DockerDriver::new(dir.path(), hosts_only(&["example.com", "*.wikipedia.org"]))
        .create(&spec)
        .await
        .expect("container and proxy start");
    let name = container_name(&spec);
    assert!(listed(&name) && listed(&proxy_name(&name)));
    let sandbox = sandbox.as_ref();

    // Listed, over TLS and plain; a host under a wildcard entry.
    assert_eq!(
        fetch(sandbox, "", "https://example.com").await,
        (0, "200".into())
    );
    assert_eq!(
        fetch(sandbox, "", "http://example.com").await,
        (0, "200".into())
    );
    let (code, status) = fetch(sandbox, "", "https://en.wikipedia.org/").await;
    assert!(
        code == 0 && status.starts_with(['2', '3']),
        "{code} {status}"
    );

    // Not listed: the proxy answers 403. curl reports a refused tunnel as
    // exit code 56.
    assert_eq!(fetch(sandbox, "", "https://github.com").await.0, 56);
    assert_eq!(
        fetch(sandbox, "", "http://neverssl.com").await,
        (0, "403".into())
    );
    // The wildcard entry does not cover the name itself, and a listed name
    // at the front of another host is another host.
    assert_eq!(fetch(sandbox, "", "https://wikipedia.org").await.0, 56);
    assert_eq!(
        fetch(sandbox, "", "https://example.com.evil.test").await.0,
        56
    );
    // A bare address, and a listed host on another port.
    assert_eq!(fetch(sandbox, "", "https://1.1.1.1").await.0, 56);
    assert_eq!(fetch(sandbox, "", "https://example.com:8443").await.0, 56);

    // Around the proxy there is nothing: no route and no names.
    let (code, _) = fetch(sandbox, "--noproxy '*'", "https://1.1.1.1").await;
    assert_eq!(code, 7, "a direct connection must fail");
    let (code, _) = fetch(sandbox, "--noproxy '*'", "https://example.com").await;
    assert_eq!(code, 6, "an outside name must not resolve");

    assert_eq!(
        sandbox.denied_hosts().await.expect("reads the log"),
        [
            "github.com",
            "neverssl.com",
            "wikipedia.org",
            "example.com.evil.test",
            "1.1.1.1",
            "example.com"
        ]
    );

    sandbox.destroy().await.expect("removed");
    assert!(!listed(&name) && !listed(&proxy_name(&name)));
    let networks = Command::new("docker")
        .args(["network", "ls", "--format", "{{.Name}}"])
        .output()
        .expect("docker network ls runs");
    assert!(!String::from_utf8_lossy(&networks.stdout).contains(&network_name(&name)));
}

#[tokio::test]
async fn a_proxy_that_cannot_start_leaves_nothing_behind() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let spec = spec("it-egress-bad");
    let options = DockerOptions {
        network: Network::Hosts {
            hosts: vec!["example.com".into()],
            proxy_image: "milyan-no-such-proxy:0".into(),
        },
        ..DockerOptions::default()
    };
    let error = DockerDriver::new(dir.path(), options)
        .create(&spec)
        .await
        .err()
        .expect("fails");
    assert!(
        matches!(&error, Error::Sandbox(text) if text.starts_with("cannot start the egress proxy: ")),
        "{error:?}"
    );
    let name = container_name(&spec);
    assert!(!listed(&name) && !listed(&proxy_name(&name)));
    let networks = Command::new("docker")
        .args(["network", "ls", "--format", "{{.Name}}"])
        .output()
        .expect("docker network ls runs");
    assert!(!String::from_utf8_lossy(&networks.stdout).contains(&network_name(&name)));
}

// ---- worktrees for subagents, inside a container ----

/// Small, and has git.
const GIT_IMAGE: &str = "alpine/git:2.45.2";

#[tokio::test]
async fn a_subagents_worktree_is_made_and_brought_back_inside_a_container() {
    use milyan::engine::AgentId;
    use milyan::engine::workspace::{Joined, Workspaces};
    use milyan::sandbox::worktree::GitWorktrees;
    use std::sync::Arc;

    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("kept.txt"), "start\n").expect("writes");
    let with_image = |session: &str, image: &str| SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new(session),
        image: image.into(),
    };
    let sandbox: Arc<dyn Sandbox> = Arc::from(
        DockerDriver::new(dir.path(), DockerOptions::default())
            .create(&with_image("it-worktree", GIT_IMAGE))
            .await
            .expect("container starts"),
    );
    let made = sandbox
        .exec(sh(
            "git init -q && git add -A && git -c user.name=t -c user.email=t@l commit -q -m start",
            Some(60),
        ))
        .await
        .expect("runs");
    assert_eq!(made.exit_code, 0, "stderr: {}", made.stderr);

    let worktrees = GitWorktrees::new(sandbox.clone(), Vec::new());
    let fork = worktrees
        .fork(&AgentId::new("sub-1"))
        .await
        .expect("a repository with git in the image can be forked");
    // The subagent's shell starts in its own directory.
    let call = milyan::engine::ToolCall {
        id: "call-1".into(),
        name: "shell".into(),
        input: serde_json::json!({"command": "pwd && cat kept.txt && echo more >> kept.txt && echo new > new.txt"}),
    };
    let ctx = milyan::engine::CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("it-worktree"),
        agent: AgentId::new("sub-1"),
        depth: 1,
    };
    let ran = fork.tools.call(&call, &ctx).await.expect("runs");
    assert!(
        ran.content
            .contains("/workspace/.milyan/worktrees/sub-1\nstart"),
        "{}",
        ran.content
    );
    // Not in the workspace yet.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("kept.txt")).expect("reads"),
        "start\n"
    );

    assert_eq!(worktrees.join(fork).await, Joined::Applied { files: 2 });
    assert_eq!(
        std::fs::read_to_string(dir.path().join("kept.txt")).expect("reads"),
        "start\nmore\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new.txt")).expect("reads"),
        "new\n"
    );
    assert!(!dir.path().join(".milyan/worktrees/sub-1").exists());
    sandbox.destroy().await.expect("removed");

    // An image without git: no fork, and the subagents share the
    // workspace.
    let plain: Arc<dyn Sandbox> =
        Arc::from(start(&dir, "it-worktree-none", DockerOptions::default()).await);
    let none = GitWorktrees::new(plain.clone(), Vec::new())
        .fork(&AgentId::new("sub-2"))
        .await;
    assert!(none.is_none());
    plain.destroy().await.expect("removed");
}

// ---- the code index over a container's workspace ----

#[tokio::test]
async fn the_code_index_reads_a_workspace_inside_a_container() {
    use milyan::engine::{AgentId, CallContext, ToolCall};
    use milyan::tools::ToolSource;
    use milyan::tools::code::CodeTools;
    use std::sync::Arc;

    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let write = |path: &str, text: &str| {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().expect("has a parent")).expect("makes directory");
        std::fs::write(full, text).expect("writes");
    };
    write("src/engine.py", "def start(speed):\n    pass\n");
    write("src/car.py", "from engine import start\n\nstart(3)\n");
    write("node_modules/lib/index.js", "function vendored() {}\n");
    write("build-out/gen.py", "def generated():\n    pass\n");

    let session = "it-code-index";
    let sandbox: Arc<dyn Sandbox> = Arc::from(
        DockerDriver::new(dir.path(), DockerOptions::default())
            .create(&SandboxSpec {
                tenant: TenantId::new("tenant-a"),
                session: SessionId::new(session),
                image: GIT_IMAGE.into(),
            })
            .await
            .expect("container starts"),
    );
    let tools = CodeTools::new(sandbox.clone());
    let ctx = CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new(session),
        agent: AgentId::new("main"),
        depth: 0,
    };
    let ask = async |name: &str, key: &str, value: &str| {
        let call = ToolCall {
            id: "call-1".into(),
            name: name.into(),
            input: serde_json::json!({key: value}),
        };
        tools.call(&call, &ctx).await.expect("source works").content
    };

    // No repository yet: the image's find lists the files.
    assert_eq!(
        ask("code_definition", "symbol", "start").await,
        "src/engine.py:1: [function] def start(speed):"
    );
    assert_eq!(
        ask("code_references", "symbol", "start").await,
        "3 places in 2 files\n\
         src/car.py:1: from engine import start\n\
         src/car.py:3: start(3)\n\
         src/engine.py:1: [definition] def start(speed):"
    );
    assert!(
        ask("code_definition", "symbol", "vendored")
            .await
            .starts_with("no definition")
    );
    assert!(
        ask("code_definition", "symbol", "generated")
            .await
            .starts_with("build-out/gen.py:1")
    );
    assert_eq!(
        ask("code_outline", "path", "src/engine.py").await,
        "1: [function] def start(speed):"
    );

    // A repository: git lists the files, and its ignore rules apply.
    let made = sandbox
        .exec(sh(
            "echo build-out/ > .gitignore && git init -q && echo 'def late():' > src/late.py",
            Some(60),
        ))
        .await
        .expect("runs");
    assert_eq!(made.exit_code, 0, "stderr: {}", made.stderr);
    assert!(
        ask("code_definition", "symbol", "generated")
            .await
            .starts_with("no definition")
    );
    assert!(
        ask("code_definition", "symbol", "late")
            .await
            .starts_with("src/late.py:1")
    );
    sandbox.destroy().await.expect("removed");
}

#[tokio::test]
async fn a_dropped_command_is_stopped_inside_the_container() {
    if !docker_is_there() {
        return;
    }
    let dir = TempDir::new().expect("temp dir");
    let sandbox = start(&dir, "it-stop", DockerOptions::default()).await;
    // This one has ended, and what it left in the background stays.
    sandbox
        .exec(sh("sleep 62 >/dev/null 2>&1 &", Some(30)))
        .await
        .expect("runs");
    let asked = sandbox.exec(sh(
        "echo up > up; trap '' TERM; sleep 61; sleep 61",
        Some(60),
    ));
    assert!(
        tokio::time::timeout(Duration::from_secs(3), asked)
            .await
            .is_err()
    );
    assert!(dir.path().join("up").exists());

    sandbox.stop_commands().await.expect("stops");

    let left = sandbox
        .exec(sh(
            "ps -o args | grep -c '[s]leep 61'; ps -o args | grep -c '[s]leep 62'",
            Some(30),
        ))
        .await
        .expect("runs");
    // With nothing running it has nothing to do.
    sandbox.stop_commands().await.expect("stops");
    sandbox.destroy().await.expect("removes");
    assert_eq!(left.stdout, "0\n1\n");
}
