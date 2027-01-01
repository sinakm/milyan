//! Kubernetes driver: one pod per session.
//!
//! The pod has the same two layouts as a Docker container (see
//! [`super::docker`]). Three things differ, because the pod runs on another
//! machine:
//!
//! 1. The workspace is copied, not mounted. The session's directory goes
//!    into the pod when the session starts and comes back when it ends. See
//!    [`sync`].
//! 2. The network is closed by a NetworkPolicy. A cluster only obeys one
//!    when its network plugin does, so the driver tries a connection from
//!    inside the pod and does not hand the pod to a session until the
//!    connection is refused.
//! 3. Nothing in the pod can be done as root from outside, so extra
//!    certificate authorities go into a bundle of their own that programs
//!    are pointed at.
//!
//! The driver talks to the cluster through the `kubectl` command line
//! program, so it signs in the way the person running the harness does:
//! any cluster and any sign-in plugin a kubeconfig can name.

pub mod manifest;
pub mod sync;

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use milyan_toolbox_protocol::{Bytes, MAX_FILE_BYTES, Op, Outcome};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use manifest::{CA_BUNDLE, SANDBOX_LABEL, TOOLBOX_PATH, TOOLS_DIR};
pub use manifest::{KubernetesOptions, proxy_name, sandbox_name};

use super::docker::{
    INSTALL_CA_SCRIPT, LIMIT_SCRIPT, Layout, Network, PROXY_START_TIMEOUT, STATS_SCRIPT,
    STOP_SCRIPT, TIMEOUT_CODES, TIMEOUT_GRACE, TOOLBOX_START_TIMEOUT, WORKSPACE, WRITE_SCRIPT,
    complaint, exec_in_toolbox, layout_path, parse_cgroup, stats_from_toolbox, timed_out,
    wrong_answer,
};
use super::egress::{ACCESS_LOG, PROXY_LOG, READY_LINE, denied_hosts};
use super::toolbox::{Stopped, Toolbox, binary_path};
use super::{ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec};
use crate::{Error, Result};

/// How long the cluster itself may take for one request: to make or remove
/// an object, or to copy a file.
pub(crate) const KUBECTL_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a pod may take to run after it was asked for. Pulling the
/// image counts.
const POD_START_TIMEOUT: Duration = Duration::from_secs(600);

/// How long the cluster may take to put a network policy in force for a
/// new pod.
const POLICY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a workspace may take to cross, each way.
const SYNC_TIMEOUT: Duration = Duration::from_secs(1800);

/// Reasons a container is waiting that do not go away by waiting more.
const FATAL_REASONS: [&str; 6] = [
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "CreateContainerConfigError",
    "CreateContainerError",
    "RunContainerError",
];

/// The line `kubectl exec` adds to stderr when the command's exit code was
/// not 0.
const EXIT_LINE: &str = "command terminated with exit code ";

/// Moves to the directory in `$1`, then becomes the rest of the arguments.
/// `kubectl exec` has no option for a working directory.
const CD_SCRIPT: &str = r#"cd "$1" || exit 126; shift; exec "$@""#;

/// Tries one connection to the cluster's API, an address every pod reaches
/// unless a network policy stops it. Prints `open`, `closed`, or `unknown`
/// when the image has neither `nc` nor `bash` to try with.
const PROBE_SCRIPT: &str = r#"host=$KUBERNETES_SERVICE_HOST; port=${KUBERNETES_SERVICE_PORT:-443}
if [ -z "$host" ]; then echo unknown
elif command -v nc >/dev/null 2>&1; then
  if nc -z -w 2 "$host" "$port" >/dev/null 2>&1; then echo open; else echo closed; fi
elif command -v bash >/dev/null 2>&1; then
  bash -c 'exec 3<>"/dev/tcp/$0/$1"' "$host" "$port" >/dev/null 2>&1 &
  try=$!
  (sleep 2; kill -9 "$try" 2>/dev/null) >/dev/null 2>&1 &
  if wait "$try" 2>/dev/null; then echo open; else echo closed; fi
else echo unknown
fi"#;

/// Builds the bundle programs are pointed at from the image's own bundle
/// and the certificates on stdin. As root, also installs them where the
/// image keeps its certificates, for programs that read no variable.
const CA_SCRIPT: &str = r#"set -e
extra=/milyan/extra-ca.crt
bundle=$1
cat > "$extra"
: > "$bundle"
for own in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem; do
  if [ -f "$own" ]; then cat "$own" >> "$bundle"; printf '\n' >> "$bundle"; break; fi
done
cat "$extra" >> "$bundle"
if [ "$(id -u)" = 0 ]; then sh -c "$2" < "$extra" || true; fi"#;

/// Writes stdin to the file in `$1` and makes it a program.
const INSTALL_SCRIPT: &str = r#"cat > "$1" && chmod 755 "$1""#;

/// One cluster and namespace, as every `kubectl` call names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub context: String,
    pub namespace: String,
}

impl Target {
    /// The arguments of one `kubectl` call: the cluster and namespace
    /// first, then `rest`.
    pub fn args(&self, rest: &[&str]) -> Vec<String> {
        ["--context", &self.context, "--namespace", &self.namespace]
            .iter()
            .chain(rest)
            .map(|part| part.to_string())
            .collect()
    }
}

/// Starts one pod per session from the image in the spec.
#[derive(Debug, Clone)]
pub struct KubernetesDriver {
    workdir: PathBuf,
    options: KubernetesOptions,
}

impl KubernetesDriver {
    /// A driver whose pods work on a copy of `workdir`. The image layout
    /// does not use the directory.
    pub fn new(workdir: impl Into<PathBuf>, options: KubernetesOptions) -> Self {
        Self {
            workdir: workdir.into(),
            options,
        }
    }
}

/// What follows `kubectl exec <pod> --` to run one command. The command's
/// own arguments are passed one by one, never joined into a line for a
/// shell to split again.
pub fn exec_command(request: &ExecRequest, cwd: Option<&str>) -> Vec<String> {
    let mut command: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| command.extend(parts.iter().map(|part| part.to_string()));
    if let Some(limit) = request.timeout {
        push(&[
            "sh",
            "-c",
            LIMIT_SCRIPT,
            "sh",
            &limit.as_secs().max(1).to_string(),
        ]);
    }
    if let Some(cwd) = cwd {
        push(&["sh", "-c", CD_SCRIPT, "sh", cwd]);
    }
    if !request.env.is_empty() {
        push(&["env"]);
        for (key, value) in &request.env {
            push(&[&format!("{key}={value}")]);
        }
    }
    command.extend(request.argv.iter().cloned());
    command
}

/// Arguments of the `kubectl exec` that runs `command` in the session's
/// container of `pod`.
fn exec_args(target: &Target, pod: &str, stdin: bool, command: &[String]) -> Vec<String> {
    let mut args = target.args(&["exec"]);
    if stdin {
        args.push("--stdin".to_string());
    }
    args.extend([pod.to_string(), "--".to_string()]);
    args.extend(command.iter().cloned());
    args
}

/// A command's stderr without the line `kubectl` adds about the exit code.
pub fn without_exit_line(stderr: &str) -> String {
    match stderr.trim_end_matches('\n').rsplit_once('\n') {
        Some((before, last)) if last.starts_with(EXIT_LINE) => format!("{before}\n"),
        None if stderr.starts_with(EXIT_LINE) => String::new(),
        _ => stderr.to_string(),
    }
}

/// What a pod's status says about its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodState {
    /// Not there yet. Holds what the cluster says it waits for, if anything.
    Waiting(Option<String>),
    /// Its container runs. Holds the pod's address.
    Running(String),
    /// It will not start. Holds the reason.
    Failed(String),
}

/// Reads the state of a pod from `kubectl get pod -o json`.
pub fn pod_state(pod: &Value) -> PodState {
    let status = &pod["status"];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let phase = text(&status["phase"]);
    if phase == "Failed" || phase == "Succeeded" {
        let why = [&status["message"], &status["reason"]]
            .into_iter()
            .map(text)
            .find(|part| !part.is_empty())
            .unwrap_or_else(|| "its main process ended".to_string());
        return PodState::Failed(why);
    }
    let container = &status["containerStatuses"][0];
    let waiting = &container["state"]["waiting"];
    let reason = text(&waiting["reason"]);
    if FATAL_REASONS.contains(&reason.as_str()) {
        let message = text(&waiting["message"]);
        return PodState::Failed(if message.is_empty() {
            reason
        } else {
            format!("{reason}: {message}")
        });
    }
    let address = text(&status["podIP"]);
    if phase == "Running" && container["state"]["running"].is_object() && !address.is_empty() {
        return PodState::Running(address);
    }
    // A pod no node has room for says so in a condition.
    let unplaced = status["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|condition| condition["type"] == "PodScheduled" && condition["status"] == "False")
        .map(|condition| text(&condition["message"]));
    PodState::Waiting(unplaced.or((!reason.is_empty()).then_some(reason)))
}

/// Runs `kubectl` with the given arguments and waits for it.
pub(crate) async fn kubectl(
    args: &[String],
    stdin: Option<&[u8]>,
    limit: Duration,
) -> Result<Output> {
    let mut command = Command::new("kubectl");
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
        .map_err(|error| Error::Sandbox(format!("cannot start kubectl: {error}")))?;
    if let Some(bytes) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        // A command that exits before it has read everything closes the
        // pipe. Its exit code and stderr say what went wrong.
        let _ = pipe.write_all(bytes).await;
    }
    // The first four arguments name the cluster and the namespace.
    let what = args.get(4).map(String::as_str).unwrap_or("kubectl");
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(output) => {
            output.map_err(|error| Error::Sandbox(format!("kubectl {what} failed: {error}")))
        }
        Err(_) => Err(Error::Sandbox(format!(
            "kubectl {what} did not finish in {} s",
            limit.as_secs()
        ))),
    }
}

/// Fails with what `kubectl` printed when it did not succeed.
fn expect(output: Output, what: &str) -> Result<Output> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::Sandbox(format!(
            "cannot {what}: {}",
            complaint(&output)
        )))
    }
}

/// Asks the cluster for the objects in `objects`.
async fn apply(target: &Target, objects: &[Value], what: &str) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let list = serde_json::json!({ "apiVersion": "v1", "kind": "List", "items": objects });
    let args = target.args(&["create", "--filename", "-"]);
    let output = kubectl(&args, Some(list.to_string().as_bytes()), KUBECTL_TIMEOUT).await?;
    expect(output, what).map(|_| ())
}

/// Waits until the container of `pod` runs. Returns the pod's address.
async fn wait_running(target: &Target, pod: &str, image: &str) -> Result<String> {
    let args = target.args(&["get", "pod", pod, "--output", "json"]);
    let deadline = Instant::now() + POD_START_TIMEOUT;
    let mut last = None;
    loop {
        let output = kubectl(&args, None, KUBECTL_TIMEOUT).await?;
        let output = expect(output, "read the state of the pod")?;
        let state = serde_json::from_slice::<Value>(&output.stdout)
            .map(|pod| pod_state(&pod))
            .unwrap_or(PodState::Waiting(None));
        match state {
            PodState::Running(address) => return Ok(address),
            PodState::Failed(why) => {
                return Err(Error::Sandbox(format!(
                    "cannot start a pod from {image}: {why}"
                )));
            }
            PodState::Waiting(why) => last = why.or(last),
        }
        if Instant::now() >= deadline {
            return Err(Error::Sandbox(format!(
                "the pod from {image} did not start in {} s: {}",
                POD_START_TIMEOUT.as_secs(),
                last.unwrap_or_else(|| "the cluster gives no reason".to_string())
            )));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Runs a fixed shell script in a pod, outside the model's reach: the
/// model never chooses these commands.
async fn script(
    target: &Target,
    pod: &str,
    script: &str,
    arguments: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output> {
    let mut command: Vec<String> = ["sh", "-c", script, "sh"]
        .iter()
        .map(|part| part.to_string())
        .collect();
    command.extend(arguments.iter().map(|part| part.to_string()));
    let args = exec_args(target, pod, stdin.is_some(), &command);
    kubectl(&args, stdin, KUBECTL_TIMEOUT).await
}

/// Whether a pod can open a connection past its network policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Open,
    Closed,
    /// The image has no program to try with.
    Unknown,
}

/// Tries one connection out of `pod`.
pub async fn probe(target: &Target, pod: &str) -> Result<Probe> {
    let output = script(target, pod, PROBE_SCRIPT, &[], None).await?;
    let output = expect(output, "try a connection from the pod")?;
    Ok(match String::from_utf8_lossy(&output.stdout).trim() {
        "open" => Probe::Open,
        "closed" => Probe::Closed,
        _ => Probe::Unknown,
    })
}

/// Waits until the cluster refuses a connection out of `pod`. A policy
/// takes a moment to reach a new pod; a cluster whose network plugin
/// ignores policies never refuses.
pub async fn wait_closed(target: &Target, pod: &str, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        match probe(target, pod).await? {
            Probe::Closed => return Ok(()),
            Probe::Unknown => {
                return Err(Error::Sandbox(
                    "cannot check that the pod's network is closed: the image has neither nc \
                     nor bash. Use an image that has one of them"
                        .into(),
                ));
            }
            Probe::Open if Instant::now() >= deadline => {
                return Err(Error::Sandbox(format!(
                    "the pod still reaches the cluster's API {} s after its network policy was \
                     made: this cluster does not enforce NetworkPolicy, so it cannot close a \
                     session's network. Its network plugin must support network policies",
                    limit.as_secs()
                )));
            }
            Probe::Open => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// Why a proxy pod takes no requests: how its container ended, if it did,
/// and the last lines Squid wrote.
async fn proxy_trouble(target: &Target, proxy: &str) -> String {
    let state = "jsonpath={.status.containerStatuses[0].state}";
    let state = target.args(&["get", "pod", proxy, "--output", state]);
    let tail = [
        "tail".to_string(),
        "-n".to_string(),
        "5".to_string(),
        PROXY_LOG.to_string(),
    ];
    let tail = exec_args(target, proxy, false, &tail);
    let mut parts = Vec::new();
    for args in [state, tail] {
        if let Ok(output) = kubectl(&args, None, KUBECTL_TIMEOUT).await {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    if parts.is_empty() {
        "the cluster gives no reason".to_string()
    } else {
        parts.join("; ")
    }
}

/// Starts the session's proxy pod. Returns its address when it takes
/// requests.
async fn start_proxy(
    target: &Target,
    name: &str,
    spec: &SandboxSpec,
    hosts: &[String],
    image: &str,
    options: &KubernetesOptions,
) -> Result<String> {
    let proxy = proxy_name(name);
    let pod = manifest::proxy_pod(name, spec, hosts, image, options);
    apply(target, &[pod], "start the egress proxy").await?;
    let address = wait_running(target, &proxy, image).await?;
    let ready: Vec<String> = ["grep", "-q", READY_LINE, PROXY_LOG]
        .iter()
        .map(|part| part.to_string())
        .collect();
    let ready = exec_args(target, &proxy, false, &ready);
    let deadline = Instant::now() + PROXY_START_TIMEOUT;
    loop {
        if kubectl(&ready, None, KUBECTL_TIMEOUT)
            .await?
            .status
            .success()
        {
            return Ok(address);
        }
        if Instant::now() >= deadline {
            return Err(Error::Sandbox(format!(
                "the egress proxy from {image} did not start: {}",
                proxy_trouble(target, &proxy).await
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The architecture of a pod, as the toolbox binaries are named (`amd64`,
/// `arm64`). The pod is asked: that needs no right to read nodes.
async fn architecture(target: &Target, pod: &str) -> Result<String> {
    let command = ["uname".to_string(), "-m".to_string()];
    let output = kubectl(
        &exec_args(target, pod, false, &command),
        None,
        KUBECTL_TIMEOUT,
    )
    .await?;
    let output = expect(output, "ask the pod for its architecture")?;
    match String::from_utf8_lossy(&output.stdout).trim() {
        "x86_64" | "amd64" => Ok("amd64".to_string()),
        "aarch64" | "arm64" => Ok("arm64".to_string()),
        other => Err(Error::Sandbox(format!(
            "there is no toolbox for pods of architecture {other:?}"
        ))),
    }
}

/// Copies the toolbox for the pod's architecture into the pod and starts
/// it. Returns when it has answered.
async fn start_toolbox(target: &Target, pod: &str, dir: &Path) -> Result<Toolbox> {
    let architecture = architecture(target, pod).await?;
    let binary = binary_path(dir, &architecture);
    let bytes = tokio::fs::read(&binary).await.map_err(|error| {
        Error::Sandbox(format!(
            "no toolbox for {architecture} pods: cannot read {}: {error}; \
             scripts/build-toolbox.sh makes it",
            binary.display()
        ))
    })?;
    let output = script(target, pod, INSTALL_SCRIPT, &[TOOLBOX_PATH], Some(&bytes)).await?;
    expect(output, "copy the toolbox into the pod")?;

    let serve = [TOOLBOX_PATH.to_string(), "serve".to_string()];
    let mut process = Command::new("kubectl")
        .args(exec_args(target, pod, true, &serve))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::Sandbox(format!("cannot start kubectl: {error}")))?;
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

/// Makes the pod trust the certificate authorities in a host file. Only
/// the file's text goes in.
async fn install_ca(target: &Target, pod: &str, ca_cert: &Path) -> Result<()> {
    let pem = tokio::fs::read(ca_cert).await.map_err(|error| {
        Error::Sandbox(format!(
            "cannot read the certificate file {}: {error}",
            ca_cert.display()
        ))
    })?;
    let arguments = [CA_BUNDLE, INSTALL_CA_SCRIPT];
    let output = script(target, pod, CA_SCRIPT, &arguments, Some(&pem)).await?;
    expect(output, "install the certificate file in the pod").map(|_| ())
}

/// A blocking `kubectl exec` with its stdin and stdout as pipes, for a tar
/// stream.
fn tar_process(args: &[String]) -> std::io::Result<std::process::Child> {
    std::process::Command::new("kubectl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// What a finished `kubectl exec` of `tar` says went wrong, if anything.
fn tar_result(child: std::process::Child) -> std::io::Result<()> {
    let output = child.wait_with_output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(complaint(&output)))
    }
}

/// Runs blocking work on a thread of its own, with a time limit.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    match tokio::time::timeout(SYNC_TIMEOUT, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(std::io::Error::other(error)),
        Err(_) => Err(std::io::Error::other(format!(
            "not done in {} s",
            SYNC_TIMEOUT.as_secs()
        ))),
    }
}

/// Copies everything under `root` into the pod's workspace.
async fn copy_in(target: &Target, pod: &str, root: &Path) -> Result<sync::Manifest> {
    // `-o`: the files belong to the pod's user, not to the host's.
    let command: Vec<String> = ["tar", "-x", "-o", "-C", WORKSPACE, "-f", "-"]
        .iter()
        .map(|part| part.to_string())
        .collect();
    let args = exec_args(target, pod, true, &command);
    let root = root.to_path_buf();
    blocking(move || {
        let mut child = tar_process(&args)?;
        let packed = match child.stdin.take() {
            Some(pipe) => sync::pack(&root, pipe),
            None => Err(std::io::Error::other("kubectl has no stdin")),
        };
        // What `tar` in the pod says explains a broken pipe better than
        // the broken pipe does.
        tar_result(child)?;
        packed
    })
    .await
    .map_err(|error| Error::Sandbox(format!("cannot copy the workspace into the pod: {error}")))
}

/// Copies everything in a pod's workspace into `root` on the host, under
/// the rules of [`sync::unpack`].
pub async fn copy_out(target: &Target, pod: &str, root: &Path) -> std::io::Result<sync::Unpacked> {
    let command: Vec<String> = ["tar", "-c", "-C", WORKSPACE, "-f", "-", "."]
        .iter()
        .map(|part| part.to_string())
        .collect();
    let args = exec_args(target, pod, false, &command);
    let root = root.to_path_buf();
    blocking(move || {
        let mut child = tar_process(&args)?;
        let unpacked = match child.stdout.take() {
            Some(pipe) => sync::unpack(pipe, &root),
            None => Err(std::io::Error::other("kubectl has no stdout")),
        };
        tar_result(child)?;
        unpacked
    })
    .await
}

/// One running pod.
#[derive(Debug)]
pub struct KubernetesSandbox {
    target: Target,
    name: String,
    layout: Layout,
    /// Whether the session has a proxy pod.
    proxied: bool,
    /// The session's toolbox, when the driver was given one.
    toolbox: Option<Arc<Toolbox>>,
    /// The host directory the pod's workspace is a copy of, and what was
    /// copied. `None` in the image layout.
    workspace: Option<(PathBuf, sync::Manifest)>,
    /// Set once the workspace is back on the host.
    brought_back: AtomicBool,
}

impl KubernetesSandbox {
    /// The pod's name, as `kubectl get pods` shows it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The toolbox, while it runs. Once it has stopped the session goes on
    /// without it, and says so once: the session is slower from there.
    fn toolbox(&self) -> Option<&Toolbox> {
        let toolbox = self.toolbox.as_deref()?;
        if toolbox.stopped() {
            if toolbox.first_report() {
                eprintln!(
                    "[toolbox] stopped in {}. The session goes on through kubectl exec.",
                    self.name
                );
            }
            return None;
        }
        Some(toolbox)
    }

    /// Removes everything the session has in the cluster. Does not wait
    /// for the cluster to finish.
    async fn remove_all(&self) -> Result<()> {
        let args = self.target.args(&[
            "delete",
            "pod,networkpolicy",
            "--selector",
            &format!("{SANDBOX_LABEL}={}", self.name),
            "--ignore-not-found",
            "--wait=false",
        ]);
        let output = kubectl(&args, None, KUBECTL_TIMEOUT).await?;
        expect(output, &format!("remove the pod {}", self.name)).map(|_| ())
    }

    /// Copies the pod's workspace back over the host directory it came
    /// from, and removes there what the session removed.
    async fn bring_back(&self, root: &Path, manifest: &sync::Manifest) -> std::io::Result<()> {
        let unpacked = copy_out(&self.target, &self.name, root).await?;
        let (root, manifest) = (root.to_path_buf(), manifest.clone());
        let seen = unpacked.seen.clone();
        let (removed, root) =
            blocking(move || Ok((sync::remove_gone(&root, &manifest, &seen)?, root))).await?;
        eprintln!(
            "[sandbox] pod {}: {} files and directories copied back to {}, {removed} removed",
            self.name,
            unpacked.seen.len(),
            root.display()
        );
        for skipped in &unpacked.skipped {
            eprintln!("[sandbox] not copied back: {skipped}");
        }
        Ok(())
    }
}

#[async_trait]
impl SandboxDriver for KubernetesDriver {
    async fn create(&self, spec: &SandboxSpec) -> Result<Box<dyn Sandbox>> {
        let options = &self.options;
        let target = Target {
            context: options.context.clone(),
            namespace: options.namespace.clone(),
        };
        let workdir = match options.layout {
            Layout::Workspace => Some(tokio::fs::canonicalize(&self.workdir).await.map_err(
                |error| {
                    Error::Sandbox(format!(
                        "cannot use {} as workspace: {error}",
                        self.workdir.display()
                    ))
                },
            )?),
            Layout::Image => None,
        };
        let name = sandbox_name(spec);
        let mut sandbox = KubernetesSandbox {
            target: target.clone(),
            name: name.clone(),
            layout: options.layout,
            proxied: matches!(options.network, Network::Hosts { .. }),
            toolbox: None,
            workspace: None,
            brought_back: AtomicBool::new(false),
        };
        let started = async {
            // The policies first: they are there before the pod they close.
            let policies = manifest::policies(&name, spec, &options.network);
            apply(&target, &policies, "make the session's network policies").await?;
            let proxy = match &options.network {
                Network::Hosts { hosts, proxy_image } => {
                    Some(start_proxy(&target, &name, spec, hosts, proxy_image, options).await?)
                }
                _ => None,
            };
            let pod = manifest::sandbox_pod(&name, spec, options, proxy.as_deref());
            apply(&target, &[pod], "start the session's pod").await?;
            wait_running(&target, &name, &spec.image).await?;
            if options.network != Network::Open {
                wait_closed(&target, &name, POLICY_TIMEOUT).await?;
            }
            if let Some(ca_cert) = &options.ca_cert {
                install_ca(&target, &name, ca_cert).await?;
            }
            let workspace = match &workdir {
                Some(root) => {
                    let manifest = copy_in(&target, &name, root).await?;
                    eprintln!(
                        "[sandbox] pod {name}: {} files copied in from {}",
                        manifest.files.len(),
                        root.display()
                    );
                    Some((root.clone(), manifest))
                }
                None => None,
            };
            let toolbox = match &options.toolbox_dir {
                Some(dir) => Some(start_toolbox(&target, &name, dir).await?),
                None => None,
            };
            Ok((workspace, toolbox))
        }
        .await;
        match started {
            Ok((workspace, toolbox)) => {
                sandbox.workspace = workspace;
                sandbox.toolbox = toolbox.map(Arc::new);
            }
            Err(error) => {
                // Whatever was made before the failure goes away again.
                let _ = sandbox.remove_all().await;
                return Err(error);
            }
        }
        Ok(Box::new(sandbox))
    }
}

#[async_trait]
impl Sandbox for KubernetesSandbox {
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
        let command = exec_command(&request, cwd.as_deref());
        let args = exec_args(&self.target, &self.name, false, &command);
        let started = Instant::now();
        let output = match request.timeout {
            None => kubectl(&args, None, Duration::MAX).await?,
            Some(limit) => {
                let waited = tokio::time::timeout(
                    limit + TIMEOUT_GRACE,
                    kubectl(&args, None, Duration::MAX),
                );
                match waited.await {
                    Ok(output) => output?,
                    Err(_) => return Ok(timed_out(limit)),
                }
            }
        };
        // No code means a signal ended `kubectl exec` itself.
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
            stderr: without_exit_line(&String::from_utf8_lossy(&output.stderr)),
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
        let output = script(&self.target, &self.name, "cat -- \"$1\"", &[&full], None).await?;
        expect(output, &format!("read {}", path.display())).map(|output| output.stdout)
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
        let output = script(
            &self.target,
            &self.name,
            WRITE_SCRIPT,
            &[&full],
            Some(contents),
        )
        .await?;
        expect(output, &format!("write {}", path.display())).map(|_| ())
    }

    /// Without a toolbox this reaches the commands that have a time limit:
    /// every command of the model has one.
    async fn stop_commands(&self) -> Result<()> {
        if let Some(toolbox) = self.toolbox() {
            return toolbox.stop_all().await;
        }
        let output = script(&self.target, &self.name, STOP_SCRIPT, &[], None).await?;
        expect(output, "stop the running commands").map(|_| ())
    }

    /// CPU time used by everything that ran in the pod's container, and
    /// the most memory it held.
    async fn stats(&self) -> Result<ResourceStats> {
        if let Some(toolbox) = self.toolbox()
            && let Some(stats) = stats_from_toolbox(toolbox).await
        {
            return Ok(stats);
        }
        let output = script(&self.target, &self.name, STATS_SCRIPT, &[], None).await?;
        parse_cgroup(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| Error::Sandbox("the pod does not report its resource use".into()))
    }

    /// Read from the proxy's log of requests.
    async fn denied_hosts(&self) -> Result<Vec<String>> {
        if !self.proxied {
            return Ok(Vec::new());
        }
        let command = ["cat".to_string(), ACCESS_LOG.to_string()];
        let args = exec_args(&self.target, &proxy_name(&self.name), false, &command);
        let output = kubectl(&args, None, KUBECTL_TIMEOUT).await?;
        let output = expect(output, "read the egress proxy's log")?;
        Ok(denied_hosts(&String::from_utf8_lossy(&output.stdout)))
    }

    /// Copies the workspace back to the host, then removes the pod, its
    /// proxy and its network policies.
    ///
    /// When the copy fails the pod stays, so the session's work is not
    /// lost: the error names the pod. The cluster ends it at the end of its
    /// lifetime.
    async fn destroy(&self) -> Result<()> {
        if let Some((root, manifest)) = &self.workspace
            && !self.brought_back.load(Ordering::SeqCst)
        {
            self.bring_back(root, manifest).await.map_err(|error| {
                Error::Sandbox(format!(
                    "cannot copy the workspace back from the pod: {error}. The pod {} in \
                     namespace {} is left running with the session's work in {WORKSPACE}; \
                     {TOOLS_DIR} holds only the harness's own files",
                    self.name, self.target.namespace
                ))
            })?;
            self.brought_back.store(true, Ordering::SeqCst);
        }
        self.remove_all().await
    }
}
