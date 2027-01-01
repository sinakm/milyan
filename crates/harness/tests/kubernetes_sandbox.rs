//! The Kubernetes sandbox: the objects it asks a cluster for, the copy of
//! the workspace, and a real pod when a cluster is named.
//!
//! The tests that need a cluster run when `MILYAN_KUBE_CONTEXT` names a
//! kubeconfig context, and skip themselves otherwise. The context is never
//! guessed: the current one may be any cluster. With
//! `MILYAN_REQUIRE_KUBERNETES=1`, as in CI, a missing context is a failure.
//!
//! The tests make two namespaces and leave them: `milyan-test`, and
//! `milyan-test-restricted`, which enforces the "restricted" pod security
//! profile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use milyan::Error;
use milyan::config::Config;
use milyan::engine::{SessionId, TenantId};
use milyan::sandbox::docker::{Layout, Network};
use milyan::sandbox::egress::DEFAULT_PROXY_IMAGE;
use milyan::sandbox::kubernetes::manifest::{
    CA_BUNDLE, SANDBOX_LABEL, label_value, policies, proxy_pod, sandbox_pod,
};
use milyan::sandbox::kubernetes::sync::{Manifest, pack, remove_gone, unpack};
use milyan::sandbox::kubernetes::{
    KubernetesDriver, KubernetesOptions, PodState, Probe, Target, exec_command, pod_state, probe,
    proxy_name, sandbox_name, wait_closed, without_exit_line,
};
use milyan::sandbox::{ExecRequest, Sandbox, SandboxDriver, SandboxSpec};

/// Small, and has `sh`, `cat`, `setsid`, `tar` and `nc`.
const IMAGE: &str = "alpine:3.20";

const OPEN: &str = "milyan-test";
const RESTRICTED: &str = "milyan-test-restricted";

fn spec(session: &str) -> SandboxSpec {
    SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new(session),
        image: IMAGE.into(),
    }
}

fn options() -> KubernetesOptions {
    KubernetesOptions::new("some-cluster", "some-namespace")
}

fn hosts(names: &[&str]) -> Network {
    Network::Hosts {
        hosts: names.iter().map(|name| name.to_string()).collect(),
        proxy_image: DEFAULT_PROXY_IMAGE.into(),
    }
}

fn env_of(pod: &Value) -> BTreeMap<String, String> {
    pod["spec"]["containers"][0]["env"]
        .as_array()
        .expect("env is a list")
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().expect("name").to_string(),
                entry["value"].as_str().expect("value").to_string(),
            )
        })
        .collect()
}

#[test]
fn a_pod_starts_locked_down() {
    let pod = sandbox_pod("milyan-s-1", &spec("s-1"), &options(), None);
    assert_eq!(pod["kind"], "Pod");
    assert_eq!(pod["metadata"]["name"], "milyan-s-1");
    let labels = &pod["metadata"]["labels"];
    assert_eq!(labels[SANDBOX_LABEL], "milyan-s-1");
    assert_eq!(labels["milyan.dev/role"], "sandbox");
    assert_eq!(labels["milyan.dev/tenant"], "tenant-a");
    assert_eq!(labels["milyan.dev/session"], "s-1");

    let spec = &pod["spec"];
    // No token for the cluster's API, and no addresses of its services.
    assert_eq!(spec["automountServiceAccountToken"], false);
    assert_eq!(spec["enableServiceLinks"], false);
    assert_eq!(spec["restartPolicy"], "Never");
    // The cluster ends the pod when the harness does not.
    assert_eq!(spec["activeDeadlineSeconds"], 6 * 60 * 60);
    assert_eq!(
        spec["securityContext"],
        json!({
            "runAsNonRoot": true,
            "runAsUser": 1000,
            "runAsGroup": 1000,
            "fsGroup": 1000,
            "seccompProfile": { "type": "RuntimeDefault" },
        })
    );
    let container = &spec["containers"][0];
    assert_eq!(container["image"], IMAGE);
    assert_eq!(container["command"], json!(["sleep", "2147483647"]));
    assert_eq!(container["workingDir"], "/workspace");
    assert_eq!(
        container["securityContext"],
        json!({ "allowPrivilegeEscalation": false, "capabilities": { "drop": ["ALL"] } })
    );
    // Nothing of a node is mounted: both volumes start empty.
    assert_eq!(
        spec["volumes"],
        json!([
            { "name": "milyan", "emptyDir": {} },
            { "name": "workspace", "emptyDir": {} },
        ])
    );
    assert_eq!(
        env_of(&pod),
        BTreeMap::from([("HOME".into(), "/tmp".into())])
    );
    assert!(container.get("resources").is_none());
    assert!(spec.get("runtimeClassName").is_none());
}

#[test]
fn caps_and_placement_follow_the_options() {
    let mut options = options();
    options.memory_mb = Some(512);
    options.cpus = Some(1.5);
    options.runtime_class = Some("gvisor".into());
    options.node_selector = BTreeMap::from([("pool".to_string(), "agents".to_string())]);
    options.image_pull_secrets = vec!["registry-key".into()];
    options.max_lifetime = Duration::from_secs(30 * 60);
    options.ca_cert = Some(PathBuf::from("/etc/corp-ca.pem"));
    let pod = sandbox_pod("milyan-s-1", &spec("s-1"), &options, None);
    let spec = &pod["spec"];
    assert_eq!(
        spec["containers"][0]["resources"],
        json!({ "limits": { "memory": "512Mi", "cpu": "1500m" } })
    );
    assert_eq!(spec["runtimeClassName"], "gvisor");
    assert_eq!(spec["nodeSelector"], json!({ "pool": "agents" }));
    assert_eq!(
        spec["imagePullSecrets"],
        json!([{ "name": "registry-key" }])
    );
    assert_eq!(spec["activeDeadlineSeconds"], 1800);
    let env = env_of(&pod);
    for variable in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"] {
        assert_eq!(env[variable], CA_BUNDLE);
    }
}

#[test]
fn the_image_layout_keeps_what_the_image_sets() {
    let mut options = options();
    options.layout = Layout::Image;
    let pod = sandbox_pod("milyan-s-1", &spec("s-1"), &options, None);
    let spec = &pod["spec"];
    assert!(spec.get("securityContext").is_none());
    let container = &spec["containers"][0];
    assert!(container.get("securityContext").is_none());
    assert!(container.get("workingDir").is_none());
    assert_eq!(
        spec["volumes"],
        json!([{ "name": "milyan", "emptyDir": {} }])
    );
    assert!(env_of(&pod).is_empty());
    // Still no token for the cluster's API.
    assert_eq!(spec["automountServiceAccountToken"], false);
}

#[test]
fn the_network_is_closed_by_policies() {
    let spec = spec("s-1");
    assert!(policies("milyan-s-1", &spec, &Network::Open).is_empty());

    // No traffic at all: both directions are named and neither has a rule.
    let closed = policies("milyan-s-1", &spec, &Network::None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["kind"], "NetworkPolicy");
    assert_eq!(
        closed[0]["spec"],
        json!({
            "podSelector": { "matchLabels": {
                SANDBOX_LABEL: "milyan-s-1", "milyan.dev/role": "sandbox",
            } },
            "policyTypes": ["Ingress", "Egress"],
        })
    );

    // Listed hosts: the pod reaches its own proxy, on the proxy's port,
    // and nothing else. The cluster's name service is not on the list.
    let listed = policies("milyan-s-1", &spec, &hosts(&["pypi.org"]));
    assert_eq!(listed.len(), 2);
    let own_proxy = json!({ "matchLabels": {
        SANDBOX_LABEL: "milyan-s-1", "milyan.dev/role": "proxy",
    } });
    assert_eq!(
        listed[0]["spec"]["egress"],
        json!([{
            "to": [{ "podSelector": own_proxy }],
            "ports": [{ "protocol": "TCP", "port": 3128 }],
        }])
    );
    assert!(listed[0]["spec"].get("ingress").is_none());
    // The proxy takes connections from the session's pod only.
    assert_eq!(listed[1]["metadata"]["name"], "milyan-s-1-proxy");
    assert_eq!(listed[1]["spec"]["podSelector"], own_proxy);
    assert_eq!(
        listed[1]["spec"]["ingress"][0]["from"][0]["podSelector"]["matchLabels"]["milyan.dev/role"],
        "sandbox"
    );
    assert_eq!(listed[1]["spec"]["egress"], json!([{}]));
}

#[test]
fn a_pod_limited_to_hosts_is_sent_to_its_proxy_by_address() {
    let spec = spec("s-1");
    let mut options = options();
    options.network = hosts(&["pypi.org", "*.pythonhosted.org"]);
    let pod = sandbox_pod("milyan-s-1", &spec, &options, Some("10.42.0.7"));
    let env = env_of(&pod);
    // An address, not a name: the pod has no name service to ask.
    assert_eq!(env["HTTPS_PROXY"], "http://10.42.0.7:3128");
    assert_eq!(env["http_proxy"], "http://10.42.0.7:3128");
    assert_eq!(env["NO_PROXY"], "localhost,127.0.0.1,::1");

    let hosts = ["pypi.org".to_string(), "*.pythonhosted.org".to_string()];
    let proxy = proxy_pod("milyan-s-1", &spec, &hosts, DEFAULT_PROXY_IMAGE, &options);
    assert_eq!(proxy["metadata"]["name"], "milyan-s-1-proxy");
    assert_eq!(proxy["metadata"]["labels"]["milyan.dev/role"], "proxy");
    assert_eq!(proxy["metadata"]["labels"][SANDBOX_LABEL], "milyan-s-1");
    let pod_spec = &proxy["spec"];
    assert_eq!(pod_spec["securityContext"]["runAsNonRoot"], true);
    assert_eq!(pod_spec["automountServiceAccountToken"], false);
    let container = &pod_spec["containers"][0];
    assert_eq!(container["image"], DEFAULT_PROXY_IMAGE);
    assert_eq!(
        container["securityContext"]["capabilities"]["drop"],
        json!(["ALL"])
    );
    let config = env_of(&proxy)["SQUID_CONF"].clone();
    assert!(config.contains(r"^pypi\.org$"), "{config}");
    assert!(config.contains(r"^(.+\.)pythonhosted\.org$"), "{config}");
}

#[test]
fn names_and_labels_use_only_what_kubernetes_accepts() {
    let mut odd = spec("S 1/..Über_Session");
    let name = sandbox_name(&odd);
    assert_eq!(
        name,
        format!("milyan-s-1----ber-session-{}", std::process::id())
    );
    assert_eq!(proxy_name(&name), format!("{name}-proxy"));
    odd.session = SessionId::new("x".repeat(200));
    assert!(proxy_name(&sandbox_name(&odd)).len() <= 63);

    assert_eq!(label_value("tenant a/b"), "tenant-a-b");
    assert_eq!(label_value("--edge--"), "edge");
    assert_eq!(label_value(&"y".repeat(100)).len(), 63);
}

#[test]
fn a_command_is_wrapped_for_its_limit_directory_and_environment() {
    let request = ExecRequest {
        argv: vec!["echo".into(), "two words".into()],
        cwd: None,
        env: vec![("GREETING".into(), "hello there".into())],
        timeout: Some(Duration::from_secs(30)),
    };
    let command = exec_command(&request, Some("/workspace/sub"));
    // The limit is outermost, so it also ends what the inner shells start.
    assert_eq!(&command[..2], ["sh", "-c"]);
    assert!(command[2].contains("kill -TERM"));
    assert_eq!(&command[3..5], ["sh", "30"]);
    assert_eq!(&command[5..7], ["sh", "-c"]);
    assert!(command[7].starts_with("cd \"$1\""));
    assert_eq!(
        &command[8..],
        [
            "sh",
            "/workspace/sub",
            "env",
            "GREETING=hello there",
            "echo",
            "two words"
        ]
    );

    let plain = ExecRequest {
        argv: vec!["true".into()],
        cwd: None,
        env: vec![],
        timeout: None,
    };
    assert_eq!(exec_command(&plain, None), ["true"]);
}

#[test]
fn the_line_kubectl_adds_about_the_exit_code_is_dropped() {
    assert_eq!(
        without_exit_line("oops\ncommand terminated with exit code 3\n"),
        "oops\n"
    );
    assert_eq!(
        without_exit_line("command terminated with exit code 1\n"),
        ""
    );
    assert_eq!(without_exit_line("oops\n"), "oops\n");
    assert_eq!(without_exit_line(""), "");
}

#[test]
fn the_state_of_a_pod_is_read_from_its_status() {
    let running = json!({ "status": {
        "phase": "Running", "podIP": "10.42.0.9",
        "containerStatuses": [{ "state": { "running": { "startedAt": "now" } } }],
    } });
    assert_eq!(pod_state(&running), PodState::Running("10.42.0.9".into()));

    let pulling = json!({ "status": {
        "phase": "Pending",
        "containerStatuses": [{ "state": { "waiting": { "reason": "ContainerCreating" } } }],
    } });
    assert_eq!(
        pod_state(&pulling),
        PodState::Waiting(Some("ContainerCreating".into()))
    );

    let no_image = json!({ "status": {
        "phase": "Pending",
        "containerStatuses": [{ "state": { "waiting": {
            "reason": "ErrImagePull", "message": "manifest unknown",
        } } }],
    } });
    assert_eq!(
        pod_state(&no_image),
        PodState::Failed("ErrImagePull: manifest unknown".into())
    );

    let no_room = json!({ "status": {
        "phase": "Pending",
        "conditions": [{
            "type": "PodScheduled", "status": "False",
            "message": "0/1 nodes are available: 1 Insufficient memory.",
        }],
    } });
    assert_eq!(
        pod_state(&no_room),
        PodState::Waiting(Some(
            "0/1 nodes are available: 1 Insufficient memory.".into()
        ))
    );

    let ended = json!({ "status": { "phase": "Failed", "reason": "DeadlineExceeded" } });
    assert_eq!(
        pod_state(&ended),
        PodState::Failed("DeadlineExceeded".into())
    );
    assert_eq!(pod_state(&json!({})), PodState::Waiting(None));
}

fn paths(names: &[&str]) -> std::collections::BTreeSet<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn a_workspace_crosses_as_one_stream_and_comes_back_the_same() {
    let from = TempDir::new().expect("temp dir");
    std::fs::create_dir_all(from.path().join("src/deep")).expect("dirs");
    std::fs::write(from.path().join("README.md"), "read me\n").expect("writes");
    std::fs::write(from.path().join("src/deep/main.py"), "print(1)\n").expect("writes");
    std::os::unix::fs::symlink("README.md", from.path().join("link")).expect("links");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(from.path().join("run.sh"), "#!/bin/sh\n").expect("writes");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(from.path().join("run.sh"), mode).expect("mode");
    }

    let mut stream = Vec::new();
    let manifest = pack(from.path(), &mut stream).expect("packs");
    assert_eq!(
        manifest.files,
        paths(&["README.md", "link", "run.sh", "src/deep/main.py"])
    );
    assert_eq!(manifest.dirs, paths(&["src", "src/deep"]));

    let to = TempDir::new().expect("temp dir");
    let unpacked = unpack(stream.as_slice(), to.path()).expect("unpacks");
    assert!(unpacked.skipped.is_empty(), "{:?}", unpacked.skipped);
    assert_eq!(unpacked.seen.len(), 6);
    assert_eq!(
        std::fs::read_to_string(to.path().join("src/deep/main.py")).expect("reads"),
        "print(1)\n"
    );
    // A link stays a link, and a program stays a program.
    assert_eq!(
        std::fs::read_link(to.path().join("link")).expect("is a link"),
        PathBuf::from("README.md")
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(to.path().join("run.sh")).expect("there");
    assert_eq!(mode.permissions().mode() & 0o777, 0o755);
}

#[test]
fn what_the_session_removed_is_removed_and_nothing_else() {
    let root = TempDir::new().expect("temp dir");
    std::fs::create_dir_all(root.path().join("old")).expect("dirs");
    std::fs::write(root.path().join("old/gone.txt"), "x").expect("writes");
    std::fs::write(root.path().join("kept.txt"), "x").expect("writes");
    let manifest = pack(root.path(), std::io::sink()).expect("packs");
    // Made on the host while the session ran: not the session's to remove.
    std::fs::write(root.path().join("made-later.txt"), "x").expect("writes");

    let removed = remove_gone(root.path(), &manifest, &paths(&["kept.txt"])).expect("removes");
    assert_eq!(removed, 1);
    assert!(!root.path().join("old").exists());
    assert!(root.path().join("kept.txt").exists());
    assert!(root.path().join("made-later.txt").exists());
}

/// A tar entry with any path and type, as a hostile pod could send it.
/// The library's own writer refuses some of these paths, so the header is
/// filled in by hand.
fn raw_entry(path: &str, kind: tar::EntryType, link: Option<&str>, data: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    {
        let bytes = header.as_old_mut();
        bytes.name[..path.len()].copy_from_slice(path.as_bytes());
        if let Some(link) = link {
            bytes.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
    }
    header.set_entry_type(kind);
    header.set_mode(0o644);
    header.set_size(data.len() as u64);
    header.set_cksum();
    let mut out = header.as_bytes().to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

#[test]
fn what_comes_back_cannot_leave_the_workspace() {
    let outside = TempDir::new().expect("temp dir");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "the host's own\n").expect("writes");
    let outside_path = outside.path().to_string_lossy().into_owned();

    let root = TempDir::new().expect("temp dir");
    std::fs::create_dir(root.path().join("docs")).expect("dir");
    std::fs::write(root.path().join("docs/guide.md"), "guide\n").expect("writes");
    let manifest = pack(root.path(), std::io::sink()).expect("packs");

    let mut stream = Vec::new();
    // A path that climbs out, and one that starts at the root.
    stream.extend(raw_entry(
        "../climbed.txt",
        tar::EntryType::Regular,
        None,
        b"x",
    ));
    stream.extend(raw_entry(
        &format!("{outside_path}/absolute.txt"),
        tar::EntryType::Regular,
        None,
        b"x",
    ));
    // A link to a directory outside, then a file written through it.
    stream.extend(raw_entry(
        "escape",
        tar::EntryType::Symlink,
        Some(&outside_path),
        b"",
    ));
    stream.extend(raw_entry(
        "escape/secret.txt",
        tar::EntryType::Regular,
        None,
        b"overwritten\n",
    ));
    // The directory the host had becomes a link to the outside.
    stream.extend(raw_entry(
        "docs",
        tar::EntryType::Symlink,
        Some(&outside_path),
        b"",
    ));
    // Not a file, a directory or a link.
    stream.extend(raw_entry("pipe", tar::EntryType::Fifo, None, b""));
    stream.extend(raw_entry(
        "fine.txt",
        tar::EntryType::Regular,
        None,
        b"fine\n",
    ));
    stream.extend([0u8; 1024]);

    let unpacked = unpack(stream.as_slice(), root.path()).expect("the stream is read");
    assert_eq!(
        std::fs::read_to_string(root.path().join("fine.txt")).expect("reads"),
        "fine\n"
    );
    // Nothing was written outside the workspace.
    assert_eq!(
        std::fs::read_to_string(&secret).expect("reads"),
        "the host's own\n"
    );
    assert!(!outside.path().join("absolute.txt").exists());
    assert!(
        !root
            .path()
            .parent()
            .expect("parent")
            .join("climbed.txt")
            .exists()
    );
    assert!(!root.path().join("pipe").exists());
    let skipped = unpacked.skipped.join("\n");
    for name in ["climbed.txt", "absolute.txt", "escape/secret.txt", "pipe"] {
        assert!(skipped.contains(name), "{name} is not in: {skipped}");
    }

    // The session "removed" docs/guide.md. Whatever docs is now, nothing
    // outside the workspace is removed in its name.
    std::fs::write(outside.path().join("guide.md"), "the host's own\n").expect("writes");
    remove_gone(root.path(), &manifest, &unpacked.seen).expect("removes");
    assert!(outside.path().join("guide.md").exists());
    assert!(secret.exists());
}

#[test]
fn an_empty_manifest_removes_nothing() {
    let root = TempDir::new().expect("temp dir");
    std::fs::write(root.path().join("a.txt"), "x").expect("writes");
    let removed = remove_gone(root.path(), &Manifest::default(), &paths(&[])).expect("runs");
    assert_eq!(removed, 0);
    assert!(root.path().join("a.txt").exists());
}

const KUBERNETES_CONFIG: &str = "
tenant: local
policy: policies/production.yaml
models:
  - name: main
    dialect: anthropic
    baseUrl: https://example.test
    model: some-model
    apiKeyRef: MAIN_MODEL_KEY
sandbox:
  driver: kubernetes
  image: ubuntu:24.04
";

#[test]
fn the_config_must_name_the_cluster_and_the_namespace() {
    let error = |yaml: &str| match Config::from_yaml(yaml) {
        Err(Error::Config(message)) => message,
        other => panic!("expected a config error, got {other:?}"),
    };
    assert!(error(KUBERNETES_CONFIG).contains("sandbox.kubernetes is missing"));

    let named = format!(
        "{KUBERNETES_CONFIG}  kubernetes:\n    context: agents\n    namespace: team-a\n    \
         runtimeClass: gvisor\n    maxLifetimeMinutes: 90\n    nodeSelector:\n      pool: agents\n"
    );
    let config = Config::from_yaml(&named).expect("parses");
    let cluster = config.sandbox.kubernetes.expect("is read");
    assert_eq!(cluster.context, "agents");
    assert_eq!(cluster.namespace, "team-a");
    assert_eq!(cluster.runtime_class.as_deref(), Some("gvisor"));
    assert_eq!(cluster.max_lifetime_minutes, Some(90));
    assert_eq!(cluster.node_selector["pool"], "agents");

    let empty =
        format!("{KUBERNETES_CONFIG}  kubernetes:\n    context: ''\n    namespace: team-a\n");
    assert!(error(&empty).contains("must not be empty"));
    let no_namespace = format!("{KUBERNETES_CONFIG}  kubernetes:\n    context: agents\n");
    assert!(error(&no_namespace).contains("namespace"));
}

// ---------------------------------------------------------------------
// From here on: a real cluster.
// ---------------------------------------------------------------------

/// The context the tests may use. Panics instead of saying none when the
/// environment says a cluster must be there.
fn context() -> Option<String> {
    let context = std::env::var("MILYAN_KUBE_CONTEXT")
        .ok()
        .filter(|context| !context.is_empty());
    if context.is_none() {
        assert!(
            std::env::var("MILYAN_REQUIRE_KUBERNETES").is_err(),
            "MILYAN_REQUIRE_KUBERNETES is set and MILYAN_KUBE_CONTEXT names no cluster"
        );
        eprintln!("skipped: MILYAN_KUBE_CONTEXT names no cluster");
    }
    context
}

fn kubectl(context: &str, namespace: &str, args: &[&str]) -> std::process::Output {
    Command::new("kubectl")
        .args(["--context", context, "--namespace", namespace])
        .args(args)
        .output()
        .expect("kubectl runs")
}

/// Options for the cluster under test, with the namespace made first.
fn cluster(context: &str, namespace: &str) -> KubernetesOptions {
    if !kubectl(context, namespace, &["get", "namespace", namespace])
        .status
        .success()
    {
        // Two tests may make it at once; the loser's error does not matter.
        kubectl(context, namespace, &["create", "namespace", namespace]);
    }
    if namespace == RESTRICTED {
        let label = "pod-security.kubernetes.io/enforce=restricted";
        let labelled = kubectl(
            context,
            namespace,
            &["label", "namespace", namespace, label, "--overwrite"],
        );
        assert!(labelled.status.success(), "the namespace is labelled");
    }
    let mut options = KubernetesOptions::new(context, namespace);
    // The tests are fast; a pod one of them leaves behind does not stay.
    options.max_lifetime = Duration::from_secs(15 * 60);
    options
}

/// What the cluster still holds of a sandbox, by kind and name.
fn left(context: &str, namespace: &str, name: &str) -> String {
    let selector = format!("{SANDBOX_LABEL}={name}");
    let output = kubectl(
        context,
        namespace,
        &[
            "get",
            "pod,networkpolicy",
            "--selector",
            &selector,
            "--output",
            "name",
        ],
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Waits until the cluster holds nothing of a sandbox. Removal is asked
/// for and not waited for, so it takes a moment.
fn gone(context: &str, namespace: &str, name: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if left(context, namespace, name).is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

fn sh(script: &str, timeout: Option<u64>) -> ExecRequest {
    ExecRequest {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        timeout: timeout.map(Duration::from_secs),
    }
}

async fn run(sandbox: &dyn Sandbox, script: &str) -> (i32, String) {
    let output = sandbox.exec(sh(script, Some(60))).await.expect("runs");
    (output.exit_code, output.stdout)
}

/// Everything a session does to a pod in the workspace layout, with or
/// without a toolbox.
async fn a_session_in_a_pod(context: &str, session: &str, toolbox: Option<PathBuf>) {
    let dir = TempDir::new().expect("temp dir");
    std::fs::create_dir(dir.path().join("src")).expect("dir");
    std::fs::write(dir.path().join("from-host.txt"), "host wrote this\n").expect("writes");
    std::fs::write(dir.path().join("src/old.py"), "old\n").expect("writes");
    std::fs::write(dir.path().join("doomed.txt"), "x\n").expect("writes");

    let mut options = cluster(context, RESTRICTED);
    options.toolbox_dir = toolbox;
    let spec = spec(session);
    let name = sandbox_name(&spec);
    let sandbox = KubernetesDriver::new(dir.path(), options)
        .create(&spec)
        .await
        .expect("the restricted namespace admits the pod, and it starts");
    let sandbox = sandbox.as_ref();
    let held = left(context, RESTRICTED, &name);
    assert!(held.contains(&format!("pod/{name}")), "{held}");
    assert!(
        held.contains(&format!("networkpolicy.networking.k8s.io/{name}")),
        "{held}"
    );

    // Commands start in the workspace and see the host's file.
    assert_eq!(
        run(sandbox, "pwd && cat from-host.txt").await,
        (0, "/workspace\nhost wrote this\n".into())
    );
    // Not root, and no token for the cluster's API.
    assert_eq!(run(sandbox, "id -u").await, (0, "1000\n".into()));
    let (code, _) = run(sandbox, "ls /var/run/secrets/kubernetes.io/serviceaccount").await;
    assert_ne!(code, 0);

    // Exit codes and stderr come back as they are, without kubectl's note.
    let failed = sandbox
        .exec(sh("echo oops >&2; exit 3", Some(30)))
        .await
        .expect("runs");
    assert_eq!((failed.exit_code, failed.stderr.as_str()), (3, "oops\n"));

    // Arguments are not split again; the environment and directory arrive.
    let output = sandbox
        .exec(ExecRequest {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo \"$1|$GREETING|$PWD\"".into(),
                "sh".into(),
                "two words".into(),
            ],
            cwd: Some(PathBuf::from("src")),
            env: vec![("GREETING".into(), "hello there".into())],
            timeout: Some(Duration::from_secs(30)),
        })
        .await
        .expect("runs");
    assert_eq!(output.stdout, "two words|hello there|/workspace/src\n");

    // Files go in and out through the sandbox, and stay in the workspace.
    sandbox
        .write_file(Path::new("src/new/made.py"), b"made in the pod\n")
        .await
        .expect("writes");
    assert_eq!(
        sandbox
            .read_file(Path::new("src/new/made.py"))
            .await
            .expect("reads"),
        b"made in the pod\n"
    );
    assert!(sandbox.read_file(Path::new("/etc/passwd")).await.is_err());
    assert!(
        sandbox
            .write_file(Path::new("../out.txt"), b"x")
            .await
            .is_err()
    );

    // A command past its limit is ended in the pod, children and all.
    let started = Instant::now();
    let slow = sandbox
        .exec(sh("sh -c 'sleep 300' & sleep 300", Some(2)))
        .await
        .expect("runs");
    assert_eq!(slow.exit_code, 124, "stderr: {}", slow.stderr);
    assert!(started.elapsed() < Duration::from_secs(30));
    tokio::time::sleep(Duration::from_secs(7)).await;
    let (_, sleeping) = run(sandbox, "ps | grep -c '[s]leep 300' || true").await;
    assert_eq!(sleeping.trim(), "0", "nothing of the command is left");

    let stats = sandbox.stats().await.expect("reports");
    assert!(stats.memory_bytes > 0);

    // The session changes the workspace: one file edited, one removed,
    // one link made. The host sees none of it until the session ends.
    let changed = run(
        sandbox,
        "echo new > src/old.py && rm doomed.txt && ln -s from-host.txt link && mkdir empty",
    )
    .await;
    assert_eq!(changed.0, 0);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/old.py")).expect("reads"),
        "old\n"
    );

    sandbox
        .destroy()
        .await
        .expect("the workspace comes back and the pod goes");
    let read = |path: &str| std::fs::read_to_string(dir.path().join(path)).expect("reads");
    assert_eq!(read("src/old.py"), "new\n");
    assert_eq!(read("src/new/made.py"), "made in the pod\n");
    assert_eq!(read("from-host.txt"), "host wrote this\n");
    assert!(!dir.path().join("doomed.txt").exists());
    assert!(dir.path().join("empty").is_dir());
    assert_eq!(
        std::fs::read_link(dir.path().join("link")).expect("is a link"),
        PathBuf::from("from-host.txt")
    );
    assert!(
        gone(context, RESTRICTED, &name),
        "left: {}",
        left(context, RESTRICTED, &name)
    );
    // A second call has nothing left to do, and says so by succeeding.
    sandbox.destroy().await.expect("nothing to remove");
}

#[tokio::test]
async fn a_real_pod_runs_commands_on_a_copy_of_the_workspace() {
    let Some(context) = context() else { return };
    a_session_in_a_pod(&context, "it-run", None).await;
}

#[tokio::test]
async fn a_real_pod_does_the_same_through_a_toolbox() {
    let Some(context) = context() else { return };
    let Some(toolbox) = std::env::var("MILYAN_TOOLBOX_DIR").ok().map(PathBuf::from) else {
        assert!(
            std::env::var("MILYAN_REQUIRE_KUBERNETES").is_err(),
            "MILYAN_REQUIRE_KUBERNETES is set and MILYAN_TOOLBOX_DIR is not"
        );
        eprintln!("skipped: MILYAN_TOOLBOX_DIR is not set");
        return;
    };
    a_session_in_a_pod(&context, "it-toolbox", Some(toolbox)).await;
}

#[tokio::test]
async fn a_closed_pod_reaches_nothing_and_an_open_one_shows_the_check_works() {
    let Some(context) = context() else { return };
    let dir = TempDir::new().expect("temp dir");

    // Open: no policy. The same check that must fail in a closed pod
    // succeeds here, so a "closed" answer means the policy, not the check.
    let mut open = cluster(&context, OPEN);
    open.network = Network::Open;
    let open_spec = spec("it-open");
    let open_name = sandbox_name(&open_spec);
    let target = Target {
        context: context.clone(),
        namespace: OPEN.into(),
    };
    let open_pod = KubernetesDriver::new(dir.path(), open)
        .create(&open_spec)
        .await
        .expect("starts");
    assert_eq!(
        probe(&target, &open_name).await.expect("probes"),
        Probe::Open
    );
    // This is also what a cluster that ignores network policies looks
    // like to a closed session: the driver gives up and says why.
    let error = wait_closed(&target, &open_name, Duration::from_secs(2))
        .await
        .expect_err("an open pod never closes");
    assert!(
        error.to_string().contains("does not enforce NetworkPolicy"),
        "{error}"
    );
    assert!(left(&context, OPEN, &open_name).starts_with("pod/"));
    assert!(!left(&context, OPEN, &open_name).contains("networkpolicy"));

    // Closed: the driver waited for the policy before it returned.
    let closed_spec = spec("it-closed");
    let closed_name = sandbox_name(&closed_spec);
    let closed_pod = KubernetesDriver::new(dir.path(), cluster(&context, OPEN))
        .create(&closed_spec)
        .await
        .expect("starts");
    assert_eq!(
        probe(&target, &closed_name).await.expect("probes"),
        Probe::Closed
    );
    // No outside address, no name, and no other pod of the namespace.
    let (code, _) = run(closed_pod.as_ref(), "nc -z -w 3 1.1.1.1 443").await;
    assert_ne!(code, 0, "an outside address must not answer");
    let (code, _) = run(closed_pod.as_ref(), "nslookup -timeout=3 example.com").await;
    assert_ne!(code, 0, "no name resolves");
    let address = kubectl(
        &context,
        OPEN,
        &[
            "get",
            "pod",
            &open_name,
            "--output",
            "jsonpath={.status.podIP}",
        ],
    );
    let address = String::from_utf8_lossy(&address.stdout).trim().to_string();
    assert!(!address.is_empty());
    let listen = open_pod
        .exec(sh(
            "(while true; do nc -l -p 8080; done) >/dev/null 2>&1 &",
            Some(10),
        ))
        .await
        .expect("runs");
    assert_eq!(listen.exit_code, 0);
    let knock = format!("nc -z -w 3 {address} 8080");
    // The open pod answers at its address, so a refusal below is the policy.
    assert_eq!(
        run(open_pod.as_ref(), &knock).await.0,
        0,
        "the listener answers"
    );
    assert_ne!(
        run(closed_pod.as_ref(), &knock).await.0,
        0,
        "another pod must not answer"
    );
    assert_eq!(
        run(open_pod.as_ref(), &knock).await.0,
        0,
        "the listener still answers"
    );

    open_pod.destroy().await.expect("removed");
    closed_pod.destroy().await.expect("removed");
    assert!(gone(&context, OPEN, &open_name) && gone(&context, OPEN, &closed_name));
}

/// Runs curl in the sandbox. Returns curl's exit code and what `-w`
/// printed. `-k`: the test is about who can be reached, and some networks
/// re-sign TLS traffic.
async fn fetch(sandbox: &dyn Sandbox, options: &str, url: &str) -> (i32, String) {
    let script = format!("curl -sk -o /dev/null -m 20 -w '%{{http_code}}' {options} {url}");
    run(sandbox, &script).await
}

#[tokio::test]
async fn a_real_pod_reaches_the_listed_hosts_and_no_other() {
    let Some(context) = context() else { return };
    let dir = TempDir::new().expect("temp dir");
    let mut spec = spec("it-egress");
    // Has curl; alpine does not, and cannot install it from here.
    spec.image = "curlimages/curl:8.11.1".into();
    let mut options = cluster(&context, RESTRICTED);
    options.network = hosts(&["example.com", "*.wikipedia.org"]);
    let name = sandbox_name(&spec);
    let sandbox = KubernetesDriver::new(dir.path(), options)
        .create(&spec)
        .await
        .expect("pod and proxy start in the restricted namespace");
    let sandbox = sandbox.as_ref();
    let held = left(&context, RESTRICTED, &name);
    for part in [
        format!("pod/{name}"),
        format!("pod/{name}-proxy"),
        format!("networkpolicy.networking.k8s.io/{name}-proxy"),
    ] {
        assert!(held.contains(&part), "{part} is not in: {held}");
    }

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
    assert_eq!(fetch(sandbox, "", "https://wikipedia.org").await.0, 56);
    assert_eq!(fetch(sandbox, "", "https://1.1.1.1").await.0, 56);
    // The cluster's own API is not a listed host either.
    assert_eq!(
        fetch(sandbox, "", "https://kubernetes.default.svc").await.0,
        56
    );

    // Around the proxy there is nothing: no route and no names.
    let (code, _) = fetch(sandbox, "--noproxy '*'", "https://1.1.1.1").await;
    assert_ne!(code, 0, "a direct connection must fail");
    let (code, _) = fetch(sandbox, "--noproxy '*'", "https://example.com").await;
    assert_eq!(code, 6, "an outside name must not resolve");

    assert_eq!(
        sandbox.denied_hosts().await.expect("reads the log"),
        [
            "github.com",
            "wikipedia.org",
            "1.1.1.1",
            "kubernetes.default.svc"
        ]
    );

    sandbox.destroy().await.expect("removed");
    assert!(
        gone(&context, RESTRICTED, &name),
        "left: {}",
        left(&context, RESTRICTED, &name)
    );
}

#[tokio::test]
async fn a_pod_that_cannot_start_is_reported_and_leaves_nothing_behind() {
    let Some(context) = context() else { return };
    let dir = TempDir::new().expect("temp dir");
    let mut spec = spec("it-bad-image");
    spec.image = "milyan-no-such-image:0".into();
    let name = sandbox_name(&spec);
    let started = Instant::now();
    let error = KubernetesDriver::new(dir.path(), cluster(&context, OPEN))
        .create(&spec)
        .await
        .err()
        .expect("an image that does not exist cannot start");
    let Error::Sandbox(message) = error else {
        panic!("a sandbox error is expected");
    };
    assert!(message.contains("milyan-no-such-image:0"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(120),
        "it does not wait out the limit"
    );
    assert!(
        gone(&context, OPEN, &name),
        "left: {}",
        left(&context, OPEN, &name)
    );

    // A namespace that is not there is named in the error.
    let mut nowhere = cluster(&context, OPEN);
    nowhere.namespace = "milyan-no-such-namespace".into();
    let error = KubernetesDriver::new(dir.path(), nowhere)
        .create(&self::spec("it-nowhere"))
        .await
        .err()
        .expect("a missing namespace cannot hold a pod");
    assert!(
        error.to_string().contains("milyan-no-such-namespace"),
        "{error}"
    );
}

#[tokio::test]
async fn the_image_layout_and_the_caps_reach_a_real_pod() {
    let Some(context) = context() else { return };
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("host-only.txt"), "x").expect("writes");
    let ca = dir.path().join("extra-ca.pem");
    std::fs::write(
        &ca,
        "-----BEGIN CERTIFICATE-----\nmilyan-test-authority\n-----END CERTIFICATE-----\n",
    )
    .expect("writes");

    let mut options = cluster(&context, OPEN);
    options.layout = Layout::Image;
    options.memory_mb = Some(96);
    options.cpus = Some(0.5);
    options.ca_cert = Some(ca);
    let mut spec = spec("it-image");
    // Its working directory is not the root, and it has a bundle of its own.
    spec.image = "python:3.12-alpine".into();
    let name = sandbox_name(&spec);
    let sandbox = KubernetesDriver::new(dir.path(), options)
        .create(&spec)
        .await
        .expect("starts");
    let sandbox = sandbox.as_ref();

    // The image's user, and nothing of the host's directory.
    assert_eq!(
        run(sandbox, "id -u && ls /workspace 2>&1 | wc -l").await.1,
        "0\n1\n"
    );
    // Any path may be written and read.
    sandbox
        .write_file(Path::new("/opt/made/a.txt"), b"anywhere\n")
        .await
        .expect("writes");
    assert_eq!(
        sandbox
            .read_file(Path::new("/opt/made/a.txt"))
            .await
            .expect("reads"),
        b"anywhere\n"
    );

    // The caps are the container's own limits.
    let (_, limits) = run(
        sandbox,
        "cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/cpu.max",
    )
    .await;
    assert_eq!(limits, format!("{}\n50000 100000\n", 96 * 1024 * 1024));

    // Programs are pointed at a bundle with the image's authorities and
    // the extra one; as root, the image's own bundle has it too.
    let (_, bundle) = run(
        sandbox,
        "echo $SSL_CERT_FILE; grep -c 'BEGIN CERTIFICATE' $SSL_CERT_FILE; \
         grep -c milyan-test-authority $SSL_CERT_FILE /etc/ssl/certs/ca-certificates.crt",
    )
    .await;
    let lines: Vec<&str> = bundle.lines().collect();
    assert_eq!(lines[0], "/milyan/ca-bundle.crt");
    assert!(lines[1].parse::<u32>().expect("a count") > 50, "{bundle}");
    assert_eq!(lines[2], "/milyan/ca-bundle.crt:1");
    assert_eq!(lines[3], "/etc/ssl/certs/ca-certificates.crt:1");

    sandbox.destroy().await.expect("removed");
    assert!(gone(&context, OPEN, &name));
    // Nothing came back: the image layout has no workspace.
    assert_eq!(std::fs::read_dir(dir.path()).expect("reads").count(), 2);
}
