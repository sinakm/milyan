//! Docker driver: one container per session.
//!
//! A container has one of two layouts. In the workspace layout a host
//! directory is mounted at `/workspace` and the container is locked down. In
//! the image layout the image is the environment, as benchmarks that ship one
//! image per task expect: nothing of the host is mounted, and the container
//! keeps the image's own working directory and user.
//!
//! With a toolbox directory in the options, the driver copies the toolbox
//! into the container and starts it once. Commands and files then go over
//! that one connection. Without it, each is a `docker exec` of its own.
//!
//! The driver talks to Docker through the `docker` command line program, so
//! it works with any engine that ships one (Docker Desktop, Rancher Desktop,
//! Colima, a remote daemon set through `DOCKER_HOST`).

use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use milyan_toolbox_protocol::{Bytes, MAX_FILE_BYTES, Op, Outcome};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::egress::{
    ACCESS_LOG, PROXY_ALIAS, PROXY_LOG, READY_LINE, START_SCRIPT, denied_hosts, proxy_environment,
    squid_config,
};
use super::local::TIMEOUT_EXIT_CODE;
use super::sweep::Owner;
use super::toolbox::{Stopped, TOOLBOX_PATH, Toolbox, binary_path};
use super::{ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec};
use crate::{Error, Result};

/// Where the session's directory is mounted in the container. Commands
/// start here.
pub const WORKSPACE: &str = "/workspace";

/// How long Docker itself may take to start or remove a container, or to
/// copy a file. Pulling an image counts towards the start.
pub(crate) const DOCKER_TIMEOUT: Duration = Duration::from_secs(600);

/// Extra time a command gets past its own limit before the harness stops
/// waiting for it. The container should have ended it by then.
pub(crate) const TIMEOUT_GRACE: Duration = Duration::from_secs(15);

/// Exit codes of a command that was ended at its limit: 143 when it went
/// on TERM, 137 when it took KILL.
pub(crate) const TIMEOUT_CODES: [i32; 2] = [137, 143];

/// The most processes a container may hold, so a fork bomb stays inside it.
const PIDS_LIMIT: u32 = 512;

/// The same limit in the image layout. Benchmark tasks build large programs
/// with many compiler processes at once.
const IMAGE_PIDS_LIMIT: u32 = 4096;

/// Labels of every container and network of a session.
pub const TENANT_LABEL: &str = "milyan.tenant";
pub const SESSION_LABEL: &str = "milyan.session";
pub const OWNER_HOST_LABEL: &str = "milyan.owner-host";
pub const OWNER_PID_LABEL: &str = "milyan.owner-pid";

/// The certificate bundle programs in a container are pointed at when extra
/// certificate authorities are installed.
pub const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Environment variables that tell common programs where the bundle is.
/// Some carry their own list of authorities and read no system file unless
/// told: Python's `requests` and `pip`, Node.js, `uv`.
pub const CA_BUNDLE_VARIABLES: [&str; 6] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "PIP_CERT",
    "NODE_EXTRA_CA_CERTS",
    "GIT_SSL_CAINFO",
];

/// Installs the certificates on stdin: where `update-ca-certificates` picks
/// them up when a package runs it later, at the end of every bundle the
/// image already has, and as the bundle itself when the image has none.
pub(crate) const INSTALL_CA_SCRIPT: &str = r#"set -e
extra=/usr/local/share/ca-certificates/milyan-extra.crt
mkdir -p /usr/local/share/ca-certificates /etc/ssl/certs
cat > "$extra"
for bundle in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem; do
  if [ -f "$bundle" ] && [ ! -L "$bundle" ]; then
    printf '\n' >> "$bundle"
    cat "$extra" >> "$bundle"
  fi
done
[ -e /etc/ssl/certs/ca-certificates.crt ] || cp "$extra" /etc/ssl/certs/ca-certificates.crt"#;

/// What a container holds and how far it is locked down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    /// The session's directory on the host is mounted at [`WORKSPACE`], and
    /// commands start there. The container runs as the person running the
    /// harness, with every Linux capability dropped. Paths outside the
    /// workspace are refused.
    #[default]
    Workspace,
    /// The image is the environment. Nothing of the host is mounted.
    /// Commands start in the image's working directory and run as the
    /// image's user, with the capabilities Docker gives by default: a task
    /// may need to install packages. Any path in the container may be read
    /// and written.
    Image,
}

/// What a container reaches over the network.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Network {
    /// No network: the container reaches no host at all.
    #[default]
    None,
    /// Docker's ordinary network: any host.
    Open,
    /// Only `hosts`, through a proxy that runs beside the container from
    /// `proxy_image`. See [`super::egress`].
    Hosts {
        hosts: Vec<String>,
        proxy_image: String,
    },
}

/// How long the proxy may take to accept requests after its container
/// started.
pub(crate) const PROXY_START_TIMEOUT: Duration = Duration::from_secs(30);

/// Memory cap of the proxy's container, in MiB.
pub(crate) const PROXY_MEMORY_MB: u32 = 256;

/// How long the toolbox may take to give its first answer.
pub(crate) const TOOLBOX_START_TIMEOUT: Duration = Duration::from_secs(30);

/// What a container is allowed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DockerOptions {
    pub network: Network,
    /// Memory cap in MiB. `None` leaves it to the Docker engine.
    pub memory_mb: Option<u64>,
    /// CPU cap in cores, for example 1.5. `None` leaves it to the engine.
    pub cpus: Option<f64>,
    pub layout: Layout,
    /// A file on the host with extra certificate authorities, in PEM form,
    /// that the container must trust. For networks that inspect TLS traffic
    /// and sign it again with their own authority: without it nothing in the
    /// container can fetch over HTTPS there.
    pub ca_cert: Option<PathBuf>,
    /// A directory on the host with the toolbox binaries, one per
    /// architecture, as `scripts/build-toolbox.sh` makes them. `None`: no
    /// toolbox; every command and file is a `docker exec` of its own.
    pub toolbox_dir: Option<PathBuf>,
}

/// Starts one container per session from the image in the spec. In the
/// workspace layout the session's directory is mounted at [`WORKSPACE`]; in
/// the image layout nothing is. No other directory and no environment
/// variable of the host is visible in the container.
#[derive(Debug, Clone)]
pub struct DockerDriver {
    workdir: PathBuf,
    options: DockerOptions,
}

impl DockerDriver {
    /// A driver whose containers work in `workdir`. The image layout does
    /// not use the directory.
    pub fn new(workdir: impl Into<PathBuf>, options: DockerOptions) -> Self {
        Self {
            workdir: workdir.into(),
            options,
        }
    }
}

/// A container name for a session: unique on this machine while the process
/// lives, and made only of characters Docker accepts.
pub fn container_name(spec: &SandboxSpec) -> String {
    let clean: String = spec
        .session
        .as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("milyan-{clean}-{}", std::process::id())
}

/// The name of the closed network of a session whose container is `name`.
pub fn network_name(name: &str) -> String {
    format!("{name}-net")
}

/// The name of the proxy container of a session whose container is `name`.
pub fn proxy_name(name: &str) -> String {
    format!("{name}-proxy")
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// Arguments of the `docker network create` for a session's closed
/// network. `--internal`: Docker gives it no route to the outside.
pub fn network_args(name: &str, spec: &SandboxSpec) -> Vec<String> {
    let mut args = words(&["network", "create", "--internal"]);
    args.extend(labels(spec));
    args.push(network_name(name));
    args
}

/// Arguments of the `docker run` that starts a session's proxy. It starts
/// on Docker's ordinary network, which is its way out; joining the closed
/// network is a second step.
pub fn proxy_args(name: &str, spec: &SandboxSpec, hosts: &[String], image: &str) -> Vec<String> {
    let mut args = words(&["run", "--detach", "--name", &proxy_name(name)]);
    args.extend(labels(spec));
    args.extend(words(&[
        "--memory",
        &format!("{PROXY_MEMORY_MB}m"),
        "--pids-limit",
        &PIDS_LIMIT.to_string(),
        "--env",
        &format!("SQUID_CONF={}", squid_config(hosts)),
        "--entrypoint",
        "sh",
        image,
        "-c",
        START_SCRIPT,
    ]));
    args
}

/// The labels every container and network of a session carries: whose it
/// is, and which process on which machine made it, so that `milyan sweep`
/// can tell what a dead harness left behind.
fn labels(spec: &SandboxSpec) -> Vec<String> {
    let owner = Owner::here();
    [
        format!("{TENANT_LABEL}={}", spec.tenant.as_str()),
        format!("{SESSION_LABEL}={}", spec.session.as_str()),
        format!("{OWNER_HOST_LABEL}={}", owner.host),
        format!("{OWNER_PID_LABEL}={}", owner.pid),
    ]
    .into_iter()
    .flat_map(|label| ["--label".to_string(), label])
    .collect()
}

/// Arguments of the `docker run` that starts a session's container.
///
/// In the workspace layout the container runs as `user` (the person running
/// the harness), not as root, with every Linux capability dropped. In the
/// image layout `workdir` and `user` are not used. In both, the main process
/// only sleeps; the work arrives through `docker exec`.
pub fn run_args(
    name: &str,
    spec: &SandboxSpec,
    workdir: &Path,
    options: &DockerOptions,
    user: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--detach", "--init", "--name", name]
        .iter()
        .map(|part| part.to_string())
        .collect();
    let mut flag = |name: &str, value: String| {
        args.push(name.to_string());
        args.push(value);
    };
    for label in labels(spec).chunks(2) {
        flag(&label[0], label[1].clone());
    }
    match options.layout {
        Layout::Workspace => {
            flag("--cap-drop", "ALL".to_string());
            flag("--security-opt", "no-new-privileges".to_string());
            flag("--pids-limit", PIDS_LIMIT.to_string());
            flag("--workdir", WORKSPACE.to_string());
            // Whoever the user is in the container, it has a home it can
            // write.
            flag("--env", "HOME=/tmp".to_string());
            flag("--volume", format!("{}:{WORKSPACE}", workdir.display()));
            if let Some(user) = user {
                flag("--user", user.to_string());
            }
        }
        Layout::Image => flag("--pids-limit", IMAGE_PIDS_LIMIT.to_string()),
    }
    match &options.network {
        Network::None => flag("--network", "none".to_string()),
        Network::Open => {}
        Network::Hosts { .. } => {
            flag("--network", network_name(name));
            for (variable, value) in proxy_environment() {
                flag("--env", format!("{variable}={value}"));
            }
        }
    }
    if let Some(memory_mb) = options.memory_mb {
        flag("--memory", format!("{memory_mb}m"));
    }
    if let Some(cpus) = options.cpus {
        flag("--cpus", cpus.to_string());
    }
    if options.ca_cert.is_some() {
        for variable in CA_BUNDLE_VARIABLES {
            flag("--env", format!("{variable}={CA_BUNDLE}"));
        }
    }
    args.extend(
        ["--entrypoint", "sleep", &spec.image, "2147483647"]
            .iter()
            .map(|part| part.to_string()),
    );
    args
}

/// Runs a command with a time limit, inside the container. `$1` is the
/// limit in seconds; the rest is the command.
///
/// The command runs in a process group of its own, and at the limit the
/// whole group is ended: first asked (TERM), 5 s later forced (KILL). The
/// container's `timeout` program is not enough: BusyBox's ends only the
/// process it started, so `sh -c "sleep 60"` would leave `sleep` running.
/// Stopping `docker exec` on the host would leave everything running.
///
/// Needs `sh` and `setsid` in the image. Debian, Ubuntu and Alpine images
/// have both.
///
/// While the command runs, a file named after its process group is in
/// `/tmp/.milyan-running`, for [`STOP_SCRIPT`]. Without a `/tmp` to write to
/// the command runs all the same.
pub const LIMIT_SCRIPT: &str = r#"limit=$1; shift
running=/tmp/.milyan-running
mkdir -p "$running" 2>/dev/null
setsid "$@" &
child=$!
{ true > "$running/$child"; } 2>/dev/null
setsid sh -c 'sleep "$1"; kill -TERM -- "-$2"; sleep 5; kill -KILL -- "-$2"' sh "$limit" "$child" >/dev/null 2>&1 &
watcher=$!
wait "$child"
code=$?
kill -KILL -- "-$watcher" 2>/dev/null
rm -f "$running/$child"
exit "$code""#;

/// Ends every command that [`LIMIT_SCRIPT`] runs at this moment, with its
/// whole process group: first asked, 5 s later forced. Returns when they
/// have ended.
pub(crate) const STOP_SCRIPT: &str = r#"running=/tmp/.milyan-running
groups=
for file in "$running"/*; do
  [ -e "$file" ] && groups="$groups ${file##*/}"
done
[ -n "$groups" ] || exit 0
for group in $groups; do kill -TERM -- "-$group" 2>/dev/null; done
for second in 1 2 3 4 5; do
  left=
  for group in $groups; do kill -0 -- "-$group" 2>/dev/null && left=yes; done
  [ -n "$left" ] || break
  sleep 1
done
for group in $groups; do
  kill -KILL -- "-$group" 2>/dev/null
  rm -f "$running/$group"
done
exit 0"#;

/// Arguments of the `docker exec` that runs one command in the container.
/// The command's own arguments are passed one by one, never joined into a
/// line for a shell to split again. Without `cwd` the command starts in the
/// container's own working directory.
pub fn exec_args(name: &str, request: &ExecRequest, cwd: Option<&str>) -> Vec<String> {
    let mut args = vec!["exec".to_string()];
    if let Some(cwd) = cwd {
        args.push("--workdir".to_string());
        args.push(cwd.to_string());
    }
    for (key, value) in &request.env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push(name.to_string());
    if let Some(limit) = request.timeout {
        args.extend(
            [
                "sh",
                "-c",
                LIMIT_SCRIPT,
                "sh",
                &limit.as_secs().max(1).to_string(),
            ]
            .iter()
            .map(|part| part.to_string()),
        );
    }
    args.extend(request.argv.iter().cloned());
    args
}

/// Maps a path from a tool call to a path in the container, under the
/// workspace.
pub fn container_path(path: &Path) -> Result<String> {
    let outside = || Error::Sandbox(format!("{} is outside the workspace", path.display()));
    let relative = if path.is_absolute() {
        path.strip_prefix(WORKSPACE).map_err(|_| outside())?
    } else {
        path
    };
    let mut full = WORKSPACE.to_string();
    for part in relative.components() {
        match part {
            Component::Normal(name) => {
                full.push('/');
                full.push_str(&name.to_string_lossy());
            }
            Component::CurDir => {}
            _ => return Err(outside()),
        }
    }
    Ok(full)
}

/// A path from a tool call as the container sees it, for the given layout.
/// In the image layout every path is allowed: a relative one starts at the
/// container's working directory.
pub fn layout_path(layout: Layout, path: &Path) -> Result<String> {
    match layout {
        Layout::Workspace => container_path(path),
        Layout::Image => Ok(path.to_string_lossy().into_owned()),
    }
}

/// Reads what the container's control group reports: `usage_usec` from
/// `cpu.stat`, and a `memory <bytes>` line this driver adds. `None` when
/// either number is missing, as on hosts with the older cgroup layout.
pub fn parse_cgroup(text: &str) -> Option<ResourceStats> {
    let number = |key: &str| {
        text.lines().find_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == key).then(|| value.trim().parse::<u64>().ok())?
        })
    };
    Some(ResourceStats {
        cpu_millis: number("usage_usec")? / 1_000,
        memory_bytes: number("memory")?,
    })
}

/// Prints CPU time used and the most memory held so far (the memory held
/// now, on kernels that do not record the peak).
pub(crate) const STATS_SCRIPT: &str = "cat /sys/fs/cgroup/cpu.stat && \
    echo \"memory $(cat /sys/fs/cgroup/memory.peak 2>/dev/null || cat /sys/fs/cgroup/memory.current)\"";

/// Writes stdin to the file named by the first argument, making its
/// directory first.
pub(crate) const WRITE_SCRIPT: &str = "mkdir -p \"$(dirname \"$1\")\" && cat > \"$1\"";

/// Runs `docker` with the given arguments and waits for it.
pub(crate) async fn docker(
    args: &[String],
    stdin: Option<&[u8]>,
    limit: Duration,
) -> Result<Output> {
    let mut command = Command::new("docker");
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| Error::Sandbox(format!("cannot start docker: {error}")))?;
    if let Some(bytes) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        // A command that exits before it has read everything closes the
        // pipe. Its exit code and stderr say what went wrong.
        let _ = pipe.write_all(bytes).await;
    }
    let what = args.first().map(String::as_str).unwrap_or("docker");
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(output) => {
            output.map_err(|error| Error::Sandbox(format!("docker {what} failed: {error}")))
        }
        Err(_) => Err(Error::Sandbox(format!(
            "docker {what} did not finish in {} s",
            limit.as_secs()
        ))),
    }
}

/// Last line of what Docker printed on stderr: the part that says what
/// went wrong.
pub(crate) fn complaint(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("no error message")
        .trim()
        .to_string()
}

/// The `uid:gid` of the person running the harness, so files the container
/// writes to the workspace belong to them. `None` where `id` does not exist.
async fn host_user() -> Option<String> {
    let mut parts = Vec::new();
    for flag in ["-u", "-g"] {
        let output = Command::new("id").arg(flag).output().await.ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        text.parse::<u32>().ok()?;
        parts.push(text);
    }
    Some(parts.join(":"))
}

#[async_trait]
impl SandboxDriver for DockerDriver {
    async fn create(&self, spec: &SandboxSpec) -> Result<Box<dyn Sandbox>> {
        let layout = self.options.layout;
        let (workdir, user) = match layout {
            Layout::Workspace => {
                let workdir = tokio::fs::canonicalize(&self.workdir)
                    .await
                    .map_err(|error| {
                        Error::Sandbox(format!(
                            "cannot use {} as workspace: {error}",
                            self.workdir.display()
                        ))
                    })?;
                (workdir, host_user().await)
            }
            Layout::Image => (self.workdir.clone(), None),
        };
        let name = container_name(spec);
        let mut sandbox = DockerSandbox {
            name: name.clone(),
            layout,
            proxied: matches!(self.options.network, Network::Hosts { .. }),
            toolbox: None,
        };
        let started = async {
            if let Network::Hosts { hosts, proxy_image } = &self.options.network {
                start_proxy(&name, spec, hosts, proxy_image).await?;
            }
            let args = run_args(&name, spec, &workdir, &self.options, user.as_deref());
            let output = docker(&args, None, DOCKER_TIMEOUT).await?;
            if !output.status.success() {
                return Err(Error::Sandbox(format!(
                    "cannot start a container from {}: {}",
                    spec.image,
                    complaint(&output)
                )));
            }
            if let Some(ca_cert) = &self.options.ca_cert {
                install_ca(&name, ca_cert).await?;
            }
            match &self.options.toolbox_dir {
                Some(dir) => start_toolbox(&name, &spec.image, dir).await.map(Some),
                None => Ok(None),
            }
        }
        .await;
        match started {
            Ok(toolbox) => sandbox.toolbox = toolbox.map(Arc::new),
            Err(error) => {
                // Whatever was made before the failure goes away again;
                // `docker run` can fail after it made the container.
                sandbox.remove_all().await;
                return Err(error);
            }
        }
        Ok(Box::new(sandbox))
    }
}

/// Makes the session's closed network and starts its proxy on it. Returns
/// when the proxy takes requests.
async fn start_proxy(name: &str, spec: &SandboxSpec, hosts: &[String], image: &str) -> Result<()> {
    let step = |what: &'static str| {
        move |output: Output| {
            if output.status.success() {
                Ok(())
            } else {
                Err(Error::Sandbox(format!(
                    "cannot {what}: {}",
                    complaint(&output)
                )))
            }
        }
    };
    let proxy = proxy_name(name);
    docker(&network_args(name, spec), None, DOCKER_TIMEOUT)
        .await
        .and_then(step("make the session's closed network"))?;
    docker(&proxy_args(name, spec, hosts, image), None, DOCKER_TIMEOUT)
        .await
        .and_then(step("start the egress proxy"))?;
    let connect = words(&[
        "network",
        "connect",
        "--alias",
        PROXY_ALIAS,
        &network_name(name),
        &proxy,
    ]);
    docker(&connect, None, DOCKER_TIMEOUT)
        .await
        .and_then(step("put the egress proxy on the session's network"))?;

    let ready = words(&["exec", &proxy, "grep", "-q", READY_LINE, PROXY_LOG]);
    let deadline = Instant::now() + PROXY_START_TIMEOUT;
    loop {
        if docker(&ready, None, DOCKER_TIMEOUT).await?.status.success() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let logs = docker(
                &words(&["logs", "--tail", "20", &proxy]),
                None,
                DOCKER_TIMEOUT,
            )
            .await
            .map(|output| complaint(&output))
            .unwrap_or_default();
            return Err(Error::Sandbox(format!(
                "the egress proxy from {image} did not start: {logs}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Arguments of the `docker exec` that starts the toolbox in a container.
/// It runs as the container's user, in the container's working directory,
/// with the container's environment: where a command would start anyway.
pub fn toolbox_args(name: &str) -> Vec<String> {
    words(&["exec", "--interactive", name, TOOLBOX_PATH, "serve"])
}

/// The architecture of a running container, as Docker names it (`amd64`,
/// `arm64`).
///
/// The container is asked first: it knows which variant of an image built
/// for several architectures it runs. Engines that do not record that are
/// asked about the image. Neither answer is always there, so both are tried.
async fn architecture(name: &str, image: &str) -> Result<String> {
    let of_container =
        "{{with .ImageManifestDescriptor}}{{with .platform}}{{.architecture}}{{end}}{{end}}";
    let questions = [
        words(&["container", "inspect", "--format", of_container, name]),
        words(&["image", "inspect", "--format", "{{.Architecture}}", image]),
    ];
    for question in questions {
        let output = docker(&question, None, DOCKER_TIMEOUT).await?;
        let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !answer.is_empty() {
            return Ok(answer);
        }
    }
    Err(Error::Sandbox(format!(
        "cannot tell the architecture of the container from {image}, so no toolbox can be chosen"
    )))
}

/// Copies the toolbox for the image's architecture into the container and
/// starts it. Returns when it has answered.
async fn start_toolbox(name: &str, image: &str, dir: &Path) -> Result<Toolbox> {
    let architecture = architecture(name, image).await?;
    let binary = binary_path(dir, &architecture);
    if !binary.is_file() {
        return Err(Error::Sandbox(format!(
            "no toolbox for {architecture} containers: {} is not there; \
             scripts/build-toolbox.sh makes it",
            binary.display()
        )));
    }
    // `docker cp` needs no program in the image, so any image will do.
    let copy = words(&[
        "cp",
        &binary.to_string_lossy(),
        &format!("{name}:{TOOLBOX_PATH}"),
    ]);
    let output = docker(&copy, None, DOCKER_TIMEOUT).await?;
    if !output.status.success() {
        return Err(Error::Sandbox(format!(
            "cannot copy the toolbox into the container: {}",
            complaint(&output)
        )));
    }

    let mut process = Command::new("docker")
        .args(toolbox_args(name))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::Sandbox(format!("cannot start docker: {error}")))?;
    let (Some(stdin), Some(stdout)) = (process.stdin.take(), process.stdout.take()) else {
        return Err(Error::Sandbox("cannot talk to the toolbox".into()));
    };
    let toolbox = Toolbox::connect(stdout, stdin).owning(process);
    match tokio::time::timeout(TOOLBOX_START_TIMEOUT, toolbox.hello()).await {
        Ok(Ok(())) => Ok(toolbox),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(Error::Sandbox(format!(
            "the toolbox gave no answer in {} s",
            TOOLBOX_START_TIMEOUT.as_secs()
        ))),
    }
}

/// Makes the container trust the certificate authorities in a host file.
/// Runs as root in the container whoever its user is; the file is not
/// mounted, only its text goes in.
async fn install_ca(name: &str, ca_cert: &Path) -> Result<()> {
    let pem = tokio::fs::read(ca_cert).await.map_err(|error| {
        Error::Sandbox(format!(
            "cannot read the certificate file {}: {error}",
            ca_cert.display()
        ))
    })?;
    let args: Vec<String> = [
        "exec",
        "--interactive",
        "--user",
        "0",
        name,
        "sh",
        "-c",
        INSTALL_CA_SCRIPT,
    ]
    .iter()
    .map(|part| part.to_string())
    .collect();
    let output = docker(&args, Some(&pem), DOCKER_TIMEOUT).await?;
    if !output.status.success() {
        return Err(Error::Sandbox(format!(
            "cannot install the certificate file in the container: {}",
            complaint(&output)
        )));
    }
    Ok(())
}

pub(crate) fn remove_args(name: &str) -> Vec<String> {
    ["rm", "--force", "--volumes", name]
        .iter()
        .map(|part| part.to_string())
        .collect()
}

/// One running container.
#[derive(Debug, Clone)]
pub struct DockerSandbox {
    /// Whether the session has a proxy container and a network of its own.
    proxied: bool,
    name: String,
    layout: Layout,
    /// The session's toolbox, when the driver was given one.
    toolbox: Option<Arc<Toolbox>>,
}

/// What a command that ran past its limit comes back as.
pub(crate) fn timed_out(limit: Duration) -> ExecOutput {
    ExecOutput {
        exit_code: TIMEOUT_EXIT_CODE,
        stdout: String::new(),
        stderr: format!("timed out after {} s", limit.as_secs()),
    }
}

pub(crate) fn wrong_answer(outcome: Outcome) -> Error {
    Error::Sandbox(format!("the toolbox gave a wrong answer: {outcome:?}"))
}

/// What [`STATS_SCRIPT`] prints, read through the toolbox instead: the same
/// files, and no shell. `None` when a file is missing or the toolbox is
/// gone; the script then has its turn.
pub(crate) async fn stats_from_toolbox(toolbox: &Toolbox) -> Option<ResourceStats> {
    let read = async |file: &str| {
        let path = format!("/sys/fs/cgroup/{file}");
        match toolbox.request(Op::Read { path }).await {
            Ok(Outcome::File { content }) => Some(String::from_utf8_lossy(&content.0).into_owned()),
            _ => None,
        }
    };
    let cpu = read("cpu.stat").await?;
    let memory = match read("memory.peak").await {
        Some(peak) => peak,
        None => read("memory.current").await?,
    };
    parse_cgroup(&format!("{cpu}\nmemory {}", memory.trim()))
}

/// Runs a command through the toolbox.
pub(crate) async fn exec_in_toolbox(
    toolbox: &Toolbox,
    request: ExecRequest,
    cwd: Option<String>,
) -> Result<ExecOutput> {
    let limit = request.timeout;
    let asked = toolbox.request(Op::Exec {
        argv: request.argv,
        cwd,
        env: request.env,
        timeout_ms: limit.map(|limit| limit.as_millis().try_into().unwrap_or(u64::MAX)),
    });
    let answer = match limit {
        None => asked.await,
        Some(limit) => match tokio::time::timeout(limit + TIMEOUT_GRACE, asked).await {
            Ok(answer) => answer,
            Err(_) => return Ok(timed_out(limit)),
        },
    };
    match answer {
        Ok(Outcome::Exec {
            timed_out: true, ..
        }) => Ok(timed_out(limit.unwrap_or_default())),
        Ok(Outcome::Exec {
            exit_code,
            stdout,
            stderr,
            ..
        }) => Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        }),
        Ok(Outcome::Failed { message }) => Err(Error::Sandbox(message)),
        Ok(other) => Err(wrong_answer(other)),
        // The command may have run in part. Running it again on another
        // path could do its work twice, so the caller hears of it.
        Err(Stopped) => Err(Error::Sandbox(
            "the toolbox stopped before the command ended".into(),
        )),
    }
}

impl DockerSandbox {
    /// The toolbox, while it runs. Once it has stopped the session goes on
    /// without it, and says so once: the session is slower from there, which
    /// someone comparing run times must know.
    fn toolbox(&self) -> Option<&Toolbox> {
        let toolbox = self.toolbox.as_deref()?;
        if toolbox.stopped() {
            if toolbox.first_report() {
                eprintln!(
                    "[toolbox] stopped in {}. The session goes on through docker exec.",
                    self.name
                );
            }
            return None;
        }
        Some(toolbox)
    }

    /// Removes the proxy container and the session's network, if any.
    async fn remove_proxy(&self) -> Result<()> {
        if !self.proxied {
            return Ok(());
        }
        let proxy = proxy_name(&self.name);
        let network = network_name(&self.name);
        let container = docker(&remove_args(&proxy), None, DOCKER_TIMEOUT).await;
        let net = docker(
            &words(&["network", "rm", "--force", &network]),
            None,
            DOCKER_TIMEOUT,
        )
        .await;
        for (what, name, output) in [("container", &proxy, container), ("network", &network, net)] {
            let output = output?;
            if !output.status.success() {
                return Err(Error::Sandbox(format!(
                    "cannot remove {what} {name}: {}",
                    complaint(&output)
                )));
            }
        }
        Ok(())
    }

    /// Removes everything the session has in Docker, ignoring failures: for
    /// a start that did not finish.
    async fn remove_all(&self) {
        let _ = docker(&remove_args(&self.name), None, DOCKER_TIMEOUT).await;
        let _ = self.remove_proxy().await;
    }

    /// The container's name, as `docker ps` shows it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Runs a fixed shell script in the container, outside the model's
    /// reach: the model never chooses these commands.
    async fn script(
        &self,
        script: &str,
        argument: Option<&str>,
        stdin: Option<&[u8]>,
    ) -> Result<Output> {
        let mut args = vec!["exec".to_string()];
        if stdin.is_some() {
            args.push("--interactive".to_string());
        }
        args.extend(
            [self.name.as_str(), "sh", "-c", script, "sh"]
                .iter()
                .map(|part| part.to_string()),
        );
        args.extend(argument.map(str::to_string));
        docker(&args, stdin, DOCKER_TIMEOUT).await
    }
}

#[async_trait]
impl Sandbox for DockerSandbox {
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        if request.argv.is_empty() {
            return Err(Error::Sandbox("empty command".into()));
        }
        let cwd = match (&request.cwd, self.layout) {
            (Some(cwd), layout) => Some(layout_path(layout, cwd)?),
            (None, Layout::Workspace) => Some(WORKSPACE.to_string()),
            (None, Layout::Image) => None,
        };
        if let Some(toolbox) = self.toolbox() {
            return exec_in_toolbox(toolbox, request, cwd).await;
        }
        let args = exec_args(&self.name, &request, cwd.as_deref());
        let started = Instant::now();
        let output = match request.timeout {
            None => docker(&args, None, Duration::MAX).await?,
            Some(limit) => {
                let waited =
                    tokio::time::timeout(limit + TIMEOUT_GRACE, docker(&args, None, Duration::MAX));
                match waited.await {
                    Ok(output) => output?,
                    Err(_) => return Ok(timed_out(limit)),
                }
            }
        };
        // No code means a signal ended `docker exec` itself.
        let exit_code = output.status.code().unwrap_or(-1);
        if let Some(limit) = request.timeout
            && started.elapsed() >= limit
            && TIMEOUT_CODES.contains(&exit_code)
        {
            return Ok(timed_out(limit));
        }
        Ok(ExecOutput {
            exit_code,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        let full = layout_path(self.layout, path)?;
        if let Some(toolbox) = self.toolbox() {
            match toolbox.request(Op::Read { path: full.clone() }).await {
                Ok(Outcome::File { content }) => return Ok(content.0),
                Ok(Outcome::Failed { message }) => {
                    return Err(Error::Sandbox(format!(
                        "cannot read {}: {message}",
                        path.display()
                    )));
                }
                // Too large for one message, or no toolbox any more:
                // reading again another way does no harm.
                Ok(Outcome::TooLarge) | Err(Stopped) => {}
                Ok(other) => return Err(wrong_answer(other)),
            }
        }
        let output = self.script("cat -- \"$1\"", Some(&full), None).await?;
        if !output.status.success() {
            return Err(Error::Sandbox(format!(
                "cannot read {}: {}",
                path.display(),
                complaint(&output)
            )));
        }
        Ok(output.stdout)
    }

    async fn write_file(&self, path: &Path, contents: &[u8]) -> Result<()> {
        let full = layout_path(self.layout, path)?;
        if contents.len() as u64 <= MAX_FILE_BYTES
            && let Some(toolbox) = self.toolbox()
        {
            let asked = toolbox.request(Op::Write {
                path: full.clone(),
                content: Bytes(contents.to_vec()),
            });
            match asked.await {
                Ok(Outcome::Written) => return Ok(()),
                Ok(Outcome::Failed { message }) => {
                    return Err(Error::Sandbox(format!(
                        "cannot write {}: {message}",
                        path.display()
                    )));
                }
                // Writing the same bytes again does no harm.
                Err(Stopped) => {}
                Ok(other) => return Err(wrong_answer(other)),
            }
        }
        let output = self
            .script(WRITE_SCRIPT, Some(&full), Some(contents))
            .await?;
        if !output.status.success() {
            return Err(Error::Sandbox(format!(
                "cannot write {}: {}",
                path.display(),
                complaint(&output)
            )));
        }
        Ok(())
    }

    /// Without a toolbox this reaches the commands that have a time limit:
    /// every command of the model has one.
    async fn stop_commands(&self) -> Result<()> {
        if let Some(toolbox) = self.toolbox() {
            return toolbox.stop_all().await;
        }
        let output = self.script(STOP_SCRIPT, None, None).await?;
        if !output.status.success() {
            return Err(Error::Sandbox(format!(
                "cannot stop the running commands: {}",
                complaint(&output)
            )));
        }
        Ok(())
    }

    /// CPU time used by everything that ran in the container, and the most
    /// memory it held.
    async fn stats(&self) -> Result<ResourceStats> {
        if let Some(toolbox) = self.toolbox()
            && let Some(stats) = stats_from_toolbox(toolbox).await
        {
            return Ok(stats);
        }
        let output = self.script(STATS_SCRIPT, None, None).await?;
        parse_cgroup(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| Error::Sandbox("the container does not report its resource use".into()))
    }

    /// Removes the container. The workspace directory stays on the host; in
    /// the image layout everything the session wrote goes with the container.
    /// Read from the proxy's log of requests.
    async fn denied_hosts(&self) -> Result<Vec<String>> {
        if !self.proxied {
            return Ok(Vec::new());
        }
        let args = words(&["exec", &proxy_name(&self.name), "cat", ACCESS_LOG]);
        let output = docker(&args, None, DOCKER_TIMEOUT).await?;
        if !output.status.success() {
            return Err(Error::Sandbox(format!(
                "cannot read the egress proxy's log: {}",
                complaint(&output)
            )));
        }
        Ok(denied_hosts(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn destroy(&self) -> Result<()> {
        let output = docker(&remove_args(&self.name), None, DOCKER_TIMEOUT).await;
        // The proxy and the network go whether or not the container went.
        let rest = self.remove_proxy().await;
        let output = output?;
        if !output.status.success() {
            return Err(Error::Sandbox(format!(
                "cannot remove container {}: {}",
                self.name,
                complaint(&output)
            )));
        }
        rest
    }
}
