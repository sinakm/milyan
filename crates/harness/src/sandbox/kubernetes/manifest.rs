//! The objects the Kubernetes driver asks a cluster for: one pod per
//! session, the network policies that close it in, and the egress proxy's
//! pod when the policy names hosts.
//!
//! Every function here only builds JSON. Nothing talks to a cluster, so the
//! tests can read exactly what a cluster would be asked for.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::sandbox::SandboxSpec;
use crate::sandbox::docker::{CA_BUNDLE_VARIABLES, Layout, Network, PROXY_MEMORY_MB, WORKSPACE};
use crate::sandbox::egress::{PROXY_PORT, START_SCRIPT, proxy_environment_at, squid_config};
use crate::sandbox::sweep::Owner;

/// The name of the session's container in its pod.
pub const CONTAINER: &str = "sandbox";

/// A directory in the pod that only the harness uses: the toolbox and the
/// certificate bundle go here. It is a volume of its own, so the pod's user
/// can write it whatever the image's file system allows.
pub const TOOLS_DIR: &str = "/milyan";

/// Where the toolbox is put in a pod.
pub const TOOLBOX_PATH: &str = "/milyan/toolbox";

/// The certificate bundle programs in a pod are pointed at when extra
/// certificate authorities are installed: the image's own bundle and the
/// extra ones.
pub const CA_BUNDLE: &str = "/milyan/ca-bundle.crt";

/// The user and group a pod runs as in the workspace layout. Not root, and
/// not a user of the node.
pub const POD_USER: u32 = 1000;

/// The user the egress proxy runs as: `proxy` in the default image.
pub const PROXY_USER: u32 = 13;

/// The label that every object of one sandbox carries, with the sandbox's
/// name as value. Removing a sandbox is removing what has this label.
pub const SANDBOX_LABEL: &str = "milyan.dev/sandbox";

/// The label that tells a session's pod from its proxy.
pub const ROLE_LABEL: &str = "milyan.dev/role";

/// The label, and its value, of everything this harness makes in a cluster.
pub const MANAGED_LABEL: &str = "app.kubernetes.io/managed-by";
pub const MANAGED_BY: &str = "milyan";

pub const TENANT_LABEL: &str = "milyan.dev/tenant";
pub const SESSION_LABEL: &str = "milyan.dev/session";
pub const OWNER_HOST_LABEL: &str = "milyan.dev/owner-host";
pub const OWNER_PID_LABEL: &str = "milyan.dev/owner-pid";

/// On a session's pod: `workspace` when it holds a copy of a host
/// directory that is not back on the host until the session ends.
pub const LAYOUT_LABEL: &str = "milyan.dev/layout";

/// How long a pod may live when the config does not say: a pod whose
/// harness died is ended by the cluster after this time.
pub const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(6 * 60 * 60);

/// What a pod is allowed and where it runs.
#[derive(Debug, Clone, PartialEq)]
pub struct KubernetesOptions {
    /// The kubeconfig context to use. Always named: the current context of
    /// the person running the harness may be any cluster.
    pub context: String,
    /// The namespace the pods go to. It must exist.
    pub namespace: String,
    pub network: Network,
    /// Memory limit in MiB. `None` leaves it to the namespace's defaults.
    pub memory_mb: Option<u64>,
    /// CPU limit in cores, for example 1.5.
    pub cpus: Option<f64>,
    pub layout: Layout,
    /// A file on the host with extra certificate authorities, in PEM form,
    /// that the pod must trust.
    pub ca_cert: Option<PathBuf>,
    /// A directory on the host with the toolbox binaries. `None`: every
    /// command and file is a `kubectl exec` of its own.
    pub toolbox_dir: Option<PathBuf>,
    /// A runtime class for the session's pod, for clusters that offer a
    /// stronger wall than the default runtime (gVisor, Kata Containers).
    pub runtime_class: Option<String>,
    /// Node labels the session's pod asks for.
    pub node_selector: BTreeMap<String, String>,
    /// Names of the secrets the cluster pulls private images with.
    pub image_pull_secrets: Vec<String>,
    /// The cluster ends the pod after this time, whatever the harness does.
    pub max_lifetime: Duration,
}

impl KubernetesOptions {
    /// Options for one cluster and namespace, with everything else at its
    /// most closed setting.
    pub fn new(context: impl Into<String>, namespace: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            namespace: namespace.into(),
            network: Network::None,
            memory_mb: None,
            cpus: None,
            layout: Layout::Workspace,
            ca_cert: None,
            toolbox_dir: None,
            runtime_class: None,
            node_selector: BTreeMap::new(),
            image_pull_secrets: Vec::new(),
            max_lifetime: DEFAULT_MAX_LIFETIME,
        }
    }
}

/// Text as a label value: letters, digits, `-`, `_` and `.`, at most 63
/// characters, with a letter or digit at both ends.
pub fn label_value(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    clean
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string()
}

/// A pod name for a session: unique in the namespace while this process
/// lives, and made only of what Kubernetes accepts in a name.
pub fn sandbox_name(spec: &SandboxSpec) -> String {
    let clean: String = spec
        .session
        .as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let clean = clean.trim_matches('-');
    format!("milyan-{clean}-{}", std::process::id())
}

/// The name of the proxy pod of a session whose pod is `name`.
pub fn proxy_name(name: &str) -> String {
    format!("{name}-proxy")
}

fn labels(name: &str, spec: &SandboxSpec, role: &str) -> Value {
    let owner = Owner::here();
    json!({
        MANAGED_LABEL: MANAGED_BY,
        SANDBOX_LABEL: name,
        ROLE_LABEL: role,
        TENANT_LABEL: label_value(spec.tenant.as_str()),
        SESSION_LABEL: label_value(spec.session.as_str()),
        // Which process on which machine made it, so that `milyan sweep`
        // can tell what a dead harness left behind.
        OWNER_HOST_LABEL: label_value(&owner.host),
        OWNER_PID_LABEL: owner.pid.to_string(),
    })
}

fn selector(name: &str, role: &str) -> Value {
    json!({ "matchLabels": { SANDBOX_LABEL: name, ROLE_LABEL: role } })
}

fn variable(name: &str, value: &str) -> Value {
    json!({ "name": name, "value": value })
}

/// What Kubernetes calls the "restricted" profile, for one container.
fn locked_container() -> Value {
    json!({
        "allowPrivilegeEscalation": false,
        "capabilities": { "drop": ["ALL"] },
    })
}

fn locked_pod(user: u32) -> Value {
    json!({
        "runAsNonRoot": true,
        "runAsUser": user,
        "runAsGroup": user,
        "fsGroup": user,
        "seccompProfile": { "type": "RuntimeDefault" },
    })
}

/// The pod of one session.
///
/// In the workspace layout the pod runs as [`POD_USER`] with every Linux
/// capability dropped, and `/workspace` is an empty volume the driver fills
/// from the host. In the image layout the pod keeps the image's user and
/// working directory. In both, the pod has no token for the cluster's API,
/// and its main process only sleeps: the work arrives through `kubectl
/// exec`.
///
/// `proxy_address` is where the session's proxy listens, when it has one.
pub fn sandbox_pod(
    name: &str,
    spec: &SandboxSpec,
    options: &KubernetesOptions,
    proxy_address: Option<&str>,
) -> Value {
    let mut env = Vec::new();
    let mut mounts = vec![json!({ "name": "milyan", "mountPath": TOOLS_DIR })];
    let mut volumes = vec![json!({ "name": "milyan", "emptyDir": {} })];
    let mut container = Map::new();
    container.insert("name".into(), json!(CONTAINER));
    container.insert("image".into(), json!(spec.image));
    container.insert("command".into(), json!(["sleep", "2147483647"]));

    let mut pod = Map::new();
    pod.insert("restartPolicy".into(), json!("Never"));
    pod.insert("automountServiceAccountToken".into(), json!(false));
    pod.insert("enableServiceLinks".into(), json!(false));
    pod.insert("terminationGracePeriodSeconds".into(), json!(1));
    // The pod's first process then collects the children nobody waits for.
    pod.insert("shareProcessNamespace".into(), json!(true));
    pod.insert(
        "activeDeadlineSeconds".into(),
        json!(options.max_lifetime.as_secs().max(60)),
    );

    if options.layout == Layout::Workspace {
        pod.insert("securityContext".into(), locked_pod(POD_USER));
        container.insert("securityContext".into(), locked_container());
        container.insert("workingDir".into(), json!(WORKSPACE));
        // Whoever the user is in the pod, it has a home it can write.
        env.push(variable("HOME", "/tmp"));
        mounts.push(json!({ "name": "workspace", "mountPath": WORKSPACE }));
        volumes.push(json!({ "name": "workspace", "emptyDir": {} }));
    }
    if let Some(address) = proxy_address {
        for (name, value) in proxy_environment_at(address) {
            env.push(variable(name, &value));
        }
    }
    if options.ca_cert.is_some() {
        for name in CA_BUNDLE_VARIABLES {
            env.push(variable(name, CA_BUNDLE));
        }
    }

    let mut limits = Map::new();
    if let Some(memory_mb) = options.memory_mb {
        limits.insert("memory".into(), json!(format!("{memory_mb}Mi")));
    }
    if let Some(cpus) = options.cpus {
        let millis = (cpus * 1000.0).round().max(1.0) as u64;
        limits.insert("cpu".into(), json!(format!("{millis}m")));
    }
    if !limits.is_empty() {
        container.insert("resources".into(), json!({ "limits": limits }));
    }
    if let Some(class) = &options.runtime_class {
        pod.insert("runtimeClassName".into(), json!(class));
    }
    if !options.node_selector.is_empty() {
        pod.insert("nodeSelector".into(), json!(options.node_selector));
    }
    if !options.image_pull_secrets.is_empty() {
        let secrets: Vec<Value> = options
            .image_pull_secrets
            .iter()
            .map(|secret| json!({ "name": secret }))
            .collect();
        pod.insert("imagePullSecrets".into(), json!(secrets));
    }

    container.insert("env".into(), json!(env));
    container.insert("volumeMounts".into(), json!(mounts));
    pod.insert("containers".into(), json!([container]));
    pod.insert("volumes".into(), json!(volumes));
    let mut labels = labels(name, spec, "sandbox");
    labels[LAYOUT_LABEL] = json!(match options.layout {
        Layout::Workspace => "workspace",
        Layout::Image => "image",
    });
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": name, "labels": labels },
        "spec": pod,
    })
}

/// The pod of a session's egress proxy. It runs as a user that is not root,
/// with every capability dropped, and has no token for the cluster's API.
pub fn proxy_pod(
    name: &str,
    spec: &SandboxSpec,
    hosts: &[String],
    image: &str,
    options: &KubernetesOptions,
) -> Value {
    let mut pod = json!({
        "restartPolicy": "Never",
        "automountServiceAccountToken": false,
        "enableServiceLinks": false,
        "terminationGracePeriodSeconds": 1,
        "activeDeadlineSeconds": options.max_lifetime.as_secs().max(60),
        "securityContext": locked_pod(PROXY_USER),
        "containers": [{
            "name": "proxy",
            "image": image,
            "command": ["sh", "-c", START_SCRIPT],
            "env": [variable("SQUID_CONF", &squid_config(hosts))],
            "securityContext": locked_container(),
            "resources": { "limits": { "memory": format!("{PROXY_MEMORY_MB}Mi") } },
        }],
    });
    if !options.image_pull_secrets.is_empty() {
        let secrets: Vec<Value> = options
            .image_pull_secrets
            .iter()
            .map(|secret| json!({ "name": secret }))
            .collect();
        pod["imagePullSecrets"] = json!(secrets);
    }
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": proxy_name(name),
            "labels": labels(name, spec, "proxy"),
        },
        "spec": pod,
    })
}

fn policy(name: &str, spec: &SandboxSpec, role: &str, rules: Value) -> Value {
    let mut body = json!({
        "podSelector": selector(name, role),
        "policyTypes": ["Ingress", "Egress"],
    });
    if let (Some(body), Some(rules)) = (body.as_object_mut(), rules.as_object()) {
        body.extend(rules.clone());
    }
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {
            "name": if role == "proxy" { proxy_name(name) } else { name.to_string() },
            "labels": labels(name, spec, role),
        },
        "spec": body,
    })
}

/// The network policies of one session. None for an open network.
///
/// The session's pod takes no connection from anywhere. Without a host
/// list it also opens none. With one, it reaches the session's proxy and
/// nothing else: not the cluster's name service, not another pod, not the
/// cluster's API. The proxy takes connections from the session's pod only.
pub fn policies(name: &str, spec: &SandboxSpec, network: &Network) -> Vec<Value> {
    let port = json!([{ "protocol": "TCP", "port": PROXY_PORT }]);
    match network {
        Network::Open => Vec::new(),
        // Both lists are missing: nothing in, nothing out.
        Network::None => vec![policy(name, spec, "sandbox", json!({}))],
        Network::Hosts { .. } => vec![
            policy(
                name,
                spec,
                "sandbox",
                json!({
                    "egress": [{
                        "to": [{ "podSelector": selector(name, "proxy") }],
                        "ports": port,
                    }],
                }),
            ),
            policy(
                name,
                spec,
                "proxy",
                json!({
                    "ingress": [{
                        "from": [{ "podSelector": selector(name, "sandbox") }],
                        "ports": port,
                    }],
                    // The proxy decides by host name what goes out.
                    "egress": [{}],
                }),
            ),
        ],
    }
}
