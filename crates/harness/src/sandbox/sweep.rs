//! Finds and removes what a harness that died left behind: Docker
//! containers and networks, Kubernetes pods and network policies.
//!
//! A harness removes its sandbox when a session ends. One that is killed
//! cannot, and its containers sleep on. Every container, network, pod and
//! policy carries labels that say which process on which machine made it.
//! The sweep reads them and sorts what it finds:
//!
//! - `in use`: made on this machine by a process that still runs.
//! - `orphan`: made on this machine by a process that is gone.
//! - `ended`: a container or pod that has stopped by itself. Nothing can
//!   run in it any more.
//! - `unknown`: made on another machine, or before the labels existed.
//!   Whether its harness lives cannot be seen from here.
//!
//! Orphans and ended ones are removed. Unknown ones are removed only when
//! they are older than an age the person names. Nothing in use is removed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::docker::{
    DOCKER_TIMEOUT, OWNER_HOST_LABEL, OWNER_PID_LABEL, SESSION_LABEL, TENANT_LABEL, complaint,
    docker, remove_args,
};
use super::kubernetes::manifest::{self, LAYOUT_LABEL, MANAGED_BY, MANAGED_LABEL, label_value};
use super::kubernetes::{KUBECTL_TIMEOUT, Target, copy_out, kubectl};
use crate::{Error, Result};

/// The process that made a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub host: String,
    pub pid: u32,
}

impl Owner {
    /// This process on this machine.
    pub fn here() -> Self {
        Self {
            host: rustix::system::uname()
                .nodename()
                .to_string_lossy()
                .into_owned(),
            pid: std::process::id(),
        }
    }

    /// Whether a process with this owner's number runs on this machine.
    ///
    /// A number is given out again after its process ended, so a yes may
    /// be about another process. That errs to the safe side: the sandbox
    /// stays.
    pub fn runs(&self) -> bool {
        let Ok(pid) = i32::try_from(self.pid) else {
            return false;
        };
        match rustix::process::Pid::from_raw(pid) {
            // No right to signal it: it is there, and someone else's.
            Some(pid) => !matches!(
                rustix::process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH)
            ),
            None => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Container,
    Network,
    Pod,
    NetworkPolicy,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Network => "network",
            Self::Pod => "pod",
            Self::NetworkPolicy => "networkpolicy",
        }
    }
}

/// One thing a harness made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    /// The sandbox it is part of, where the labels say: a pod and the
    /// policy that closes its network have the same one. Empty in Docker.
    pub sandbox: String,
    pub tenant: String,
    pub session: String,
    /// `None` when the labels do not say: made before they existed.
    pub owner: Option<Owner>,
    /// When it was made, in seconds since 1970.
    pub created: Option<u64>,
    /// A container or pod that has stopped by itself.
    pub ended: bool,
    /// A running pod that holds a copy of a workspace.
    pub holds_work: bool,
}

impl Item {
    /// Whether a session of `tenant` made this. A cluster keeps the
    /// tenant as a label value, which allows fewer characters.
    pub fn of_tenant(&self, tenant: &str) -> bool {
        self.tenant == tenant || self.tenant == label_value(tenant)
    }
}

/// What the sweep makes of an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    InUse,
    Orphan,
    Ended,
    /// Unknown owner, and older than the age the person named.
    Old,
    Unknown,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::InUse => "in use",
            Self::Orphan => "orphan",
            Self::Ended => "ended",
            Self::Old => "old",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the sweep removes an item in this state.
    pub fn removed(self) -> bool {
        matches!(self, Self::Orphan | Self::Ended | Self::Old)
    }
}

/// Sorts one item. `here` is this machine's name, `runs` says whether a
/// process number is in use on it, `now` is in seconds since 1970.
pub fn state(
    item: &Item,
    here: &str,
    runs: &dyn Fn(u32) -> bool,
    older_than: Option<Duration>,
    now: u64,
) -> State {
    if item.ended {
        return State::Ended;
    }
    // A cluster keeps the machine's name as a label value, which allows
    // fewer characters than a name has.
    let same = |host: &str| host == here || host == label_value(here);
    match &item.owner {
        Some(owner) if same(&owner.host) => {
            if runs(owner.pid) {
                State::InUse
            } else {
                State::Orphan
            }
        }
        _ => match (older_than, item.created) {
            (Some(limit), Some(created)) if now.saturating_sub(created) >= limit.as_secs() => {
                State::Old
            }
            _ => State::Unknown,
        },
    }
}

/// Reads a time such as `2026-12-31T22:14:42.245Z` or
/// `2026-12-31T17:14:42-05:00` as seconds since 1970.
pub fn epoch_seconds(text: &str) -> Option<u64> {
    let (date, rest) = text.split_once('T')?;
    let mut date = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (clock, offset) = match rest.find(['Z', '+', '-']) {
        Some(at) => rest.split_at(at),
        None => (rest, "Z"),
    };
    let mut clock = clock.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.split('.').next()?.parse().ok()?;
    let offset = match offset.strip_prefix(['+', '-']) {
        None => 0,
        Some(amount) => {
            let (hours, minutes) = amount.split_once(':')?;
            let seconds = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
            if offset.starts_with('-') {
                -seconds
            } else {
                seconds
            }
        }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970 of a date in the calendar in use today.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second - offset).ok()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn owner(labels: &Value, host: &str, pid: &str) -> Option<Owner> {
    Some(Owner {
        host: labels[host]
            .as_str()
            .filter(|host| !host.is_empty())?
            .into(),
        pid: labels[pid].as_str()?.parse().ok()?,
    })
}

/// Reads what `docker container inspect` printed.
pub fn docker_containers(inspected: &Value) -> Vec<Item> {
    let read = |container: &Value| {
        let labels = &container["Config"]["Labels"];
        let status = text(&container["State"]["Status"]);
        Item {
            kind: Kind::Container,
            name: text(&container["Name"]).trim_start_matches('/').to_string(),
            sandbox: String::new(),
            tenant: text(&labels[TENANT_LABEL]),
            session: text(&labels[SESSION_LABEL]),
            owner: owner(labels, OWNER_HOST_LABEL, OWNER_PID_LABEL),
            created: epoch_seconds(&text(&container["Created"])),
            ended: status == "exited" || status == "dead",
            holds_work: false,
        }
    };
    inspected
        .as_array()
        .into_iter()
        .flatten()
        .map(read)
        .collect()
}

/// Reads what `docker network inspect` printed.
pub fn docker_networks(inspected: &Value) -> Vec<Item> {
    let read = |network: &Value| {
        let labels = &network["Labels"];
        Item {
            kind: Kind::Network,
            name: text(&network["Name"]),
            sandbox: String::new(),
            tenant: text(&labels[TENANT_LABEL]),
            session: text(&labels[SESSION_LABEL]),
            owner: owner(labels, OWNER_HOST_LABEL, OWNER_PID_LABEL),
            created: epoch_seconds(&text(&network["Created"])),
            ended: false,
            holds_work: false,
        }
    };
    inspected
        .as_array()
        .into_iter()
        .flatten()
        .map(read)
        .collect()
}

/// Reads what `kubectl get pod,networkpolicy --output json` printed.
pub fn kubernetes_items(listed: &Value) -> Vec<Item> {
    let read = |object: &Value| {
        let kind = match object["kind"].as_str()? {
            "Pod" => Kind::Pod,
            "NetworkPolicy" => Kind::NetworkPolicy,
            _ => return None,
        };
        let labels = &object["metadata"]["labels"];
        let phase = text(&object["status"]["phase"]);
        let ended = kind == Kind::Pod && (phase == "Failed" || phase == "Succeeded");
        let holds_work = kind == Kind::Pod
            && phase == "Running"
            && labels[manifest::ROLE_LABEL] == "sandbox"
            && labels[LAYOUT_LABEL] == "workspace";
        Some(Item {
            kind,
            name: text(&object["metadata"]["name"]),
            sandbox: text(&labels[manifest::SANDBOX_LABEL]),
            tenant: text(&labels[manifest::TENANT_LABEL]),
            session: text(&labels[manifest::SESSION_LABEL]),
            owner: owner(
                labels,
                manifest::OWNER_HOST_LABEL,
                manifest::OWNER_PID_LABEL,
            ),
            created: epoch_seconds(&text(&object["metadata"]["creationTimestamp"])),
            ended,
            holds_work,
        })
    };
    listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(read)
        .collect()
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// Inspects every Docker object of `kind` that carries the session label.
async fn docker_inspect(kind: &str) -> Result<Value> {
    let filter = format!("label={SESSION_LABEL}");
    let list = match kind {
        "container" => words(&["ps", "--all", "--quiet", "--filter", &filter]),
        _ => words(&["network", "ls", "--quiet", "--filter", &filter]),
    };
    let output = docker(&list, None, DOCKER_TIMEOUT).await?;
    if !output.status.success() {
        return Err(Error::Sandbox(format!(
            "cannot list Docker {kind}s: {}",
            complaint(&output)
        )));
    }
    let listed = String::from_utf8_lossy(&output.stdout).into_owned();
    let ids: Vec<&str> = listed.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let mut inspect = words(&[kind, "inspect"]);
    inspect.extend(ids.iter().map(|id| id.to_string()));
    let output = docker(&inspect, None, DOCKER_TIMEOUT).await?;
    // One that went away between the two commands fails the whole
    // inspection; what Docker still printed is what is there.
    Ok(serde_json::from_slice(&output.stdout).unwrap_or(Value::Array(Vec::new())))
}

/// Everything in Docker that a harness made. `None` when no Docker engine
/// answers.
pub async fn find_in_docker() -> Result<Option<Vec<Item>>> {
    let version = words(&["version", "--format", "{{.Server.Version}}"]);
    let answers = matches!(
        docker(&version, None, DOCKER_TIMEOUT).await,
        Ok(output) if output.status.success()
    );
    if !answers {
        return Ok(None);
    }
    let mut items = docker_containers(&docker_inspect("container").await?);
    items.extend(docker_networks(&docker_inspect("network").await?));
    Ok(Some(items))
}

/// Everything in one namespace that a harness made.
pub async fn find_in_kubernetes(target: &Target) -> Result<Vec<Item>> {
    let selector = format!("{MANAGED_LABEL}={MANAGED_BY}");
    let args = target.args(&[
        "get",
        "pod,networkpolicy",
        "--selector",
        &selector,
        "--output",
        "json",
    ]);
    let output = kubectl(&args, None, KUBECTL_TIMEOUT).await?;
    if !output.status.success() {
        return Err(Error::Sandbox(format!(
            "cannot list pods in namespace {}: {}",
            target.namespace,
            complaint(&output)
        )));
    }
    let listed: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| Error::Sandbox(format!("cannot read what kubectl listed: {error}")))?;
    Ok(kubernetes_items(&listed))
}

/// Removes one item. `target` is the namespace of a pod or policy.
pub async fn remove(item: &Item, target: Option<&Target>) -> Result<()> {
    let output = match (item.kind, target) {
        (Kind::Container, _) => docker(&remove_args(&item.name), None, DOCKER_TIMEOUT).await?,
        (Kind::Network, _) => {
            let args = words(&["network", "rm", &item.name]);
            docker(&args, None, DOCKER_TIMEOUT).await?
        }
        (Kind::Pod | Kind::NetworkPolicy, Some(target)) => {
            let args = target.args(&[
                "delete",
                item.kind.name(),
                &item.name,
                "--ignore-not-found",
                "--wait=false",
            ]);
            kubectl(&args, None, KUBECTL_TIMEOUT).await?
        }
        (Kind::Pod | Kind::NetworkPolicy, None) => {
            return Err(Error::Sandbox(format!(
                "no cluster is named for {} {}",
                item.kind.name(),
                item.name
            )));
        }
    };
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Sandbox(format!(
            "cannot remove {} {}: {}",
            item.kind.name(),
            item.name,
            complaint(&output)
        )))
    }
}

/// Copies the workspace of a pod into a new directory `<dir>/<pod>`, under
/// the same rules as at the end of a session. Returns the directory and how
/// many files and directories it got.
pub async fn save(item: &Item, target: &Target, dir: &Path) -> Result<(PathBuf, usize)> {
    let into = dir.join(&item.name);
    let failed = |error: std::io::Error| {
        Error::Sandbox(format!(
            "cannot save the workspace of pod {} to {}: {error}",
            item.name,
            into.display()
        ))
    };
    tokio::fs::create_dir_all(&into).await.map_err(failed)?;
    let unpacked = copy_out(target, &item.name, &into).await.map_err(failed)?;
    Ok((into, unpacked.seen.len()))
}
