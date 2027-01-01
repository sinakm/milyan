//! `milyan sweep`: how what a harness left behind is told from what is in
//! use, and the real thing: a harness is killed, and its container or pod
//! is found and removed.
//!
//! The tests with a real engine or cluster follow the rules of
//! `tests/docker_sandbox.rs` and `tests/kubernetes_sandbox.rs`. They are one
//! test, not several: a sweep looks at the whole machine, so two at once
//! would remove what the other still counts. Every sweep here names a
//! tenant of its own and so leaves alone whatever else is on the machine.

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use milyan::sandbox::sweep::{
    Item, Kind, Owner, State, docker_containers, docker_networks, epoch_seconds, kubernetes_items,
    state,
};

fn item(owner: Option<(&str, u32)>) -> Item {
    Item {
        kind: Kind::Container,
        name: "milyan-s-1-77".into(),
        sandbox: String::new(),
        tenant: "local".into(),
        session: "s-1".into(),
        owner: owner.map(|(host, pid)| Owner {
            host: host.into(),
            pid,
        }),
        created: Some(10_000),
        ended: false,
        holds_work: false,
    }
}

#[test]
fn an_item_is_sorted_by_who_made_it_and_whether_that_process_runs() {
    let runs = |pid: u32| pid == 77;
    let hour = Some(Duration::from_secs(3600));
    let sort = |item: &Item, older_than, now| state(item, "laptop", &runs, older_than, now);

    // Made here: the process decides, whatever the age.
    assert_eq!(
        sort(&item(Some(("laptop", 77))), hour, 99_999),
        State::InUse
    );
    assert_eq!(
        sort(&item(Some(("laptop", 78))), None, 10_001),
        State::Orphan
    );

    // Made elsewhere, or with no record: nothing can be seen from here, so
    // it stays unless the person named an age and it is past that age.
    for owner in [Some(("ci-7", 77)), Some(("ci-7", 78)), None] {
        assert_eq!(sort(&item(owner), None, 99_999), State::Unknown);
        assert_eq!(sort(&item(owner), hour, 10_000 + 3599), State::Unknown);
        assert_eq!(sort(&item(owner), hour, 10_000 + 3600), State::Old);
    }
    // An item with no date is never old.
    let mut undated = item(None);
    undated.created = None;
    assert_eq!(sort(&undated, hour, 99_999), State::Unknown);

    // Stopped by itself: nothing can run in it, whoever made it.
    let mut ended = item(Some(("laptop", 77)));
    ended.ended = true;
    assert_eq!(sort(&ended, None, 10_001), State::Ended);

    assert!(State::Orphan.removed() && State::Ended.removed() && State::Old.removed());
    assert!(!State::InUse.removed() && !State::Unknown.removed());
}

#[test]
fn a_cluster_keeps_the_machine_name_in_fewer_characters() {
    // A label value cannot hold every character of a machine's name.
    let runs = |_| false;
    let made = item(Some(("Sina-s-MacBook", 5)));
    assert_eq!(
        state(&made, "Sina's MacBook", &runs, None, 0),
        State::Orphan
    );
    assert!(item(None).of_tenant("local"));
    let mut labelled = item(None);
    labelled.tenant = "team-a-b".into();
    assert!(labelled.of_tenant("team a/b") && !labelled.of_tenant("team-c"));
}

#[test]
fn this_process_runs_and_a_finished_one_does_not() {
    let here = Owner::here();
    assert!(!here.host.is_empty());
    assert_eq!(here.pid, std::process::id());
    assert!(here.runs());

    let mut child = Command::new("true").spawn().expect("starts");
    let pid = child.id();
    child.wait().expect("ends");
    let gone = Owner {
        host: here.host,
        pid,
    };
    assert!(!gone.runs());
}

#[test]
fn times_are_read_with_fractions_and_offsets() {
    assert_eq!(epoch_seconds("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(epoch_seconds("2000-03-01T00:00:00Z"), Some(951_868_800));
    assert_eq!(epoch_seconds("2026-12-31T22:14:42Z"), Some(1_798_755_282));
    // As Docker writes them: a fraction, and for networks the local offset.
    assert_eq!(
        epoch_seconds("2026-12-31T22:14:42.245821806Z"),
        Some(1_798_755_282)
    );
    assert_eq!(
        epoch_seconds("2026-12-31T17:14:42.2-05:00"),
        Some(1_798_755_282)
    );
    assert_eq!(
        epoch_seconds("2027-01-01T03:44:42+05:30"),
        Some(1_798_755_282)
    );
    for wrong in ["", "yesterday", "2026-13-01T00:00:00Z", "2026-12-31"] {
        assert_eq!(epoch_seconds(wrong), None, "{wrong:?}");
    }
}

#[test]
fn what_docker_and_a_cluster_list_is_read() {
    let containers = docker_containers(&json!([
        {
            "Name": "/milyan-s-1-77",
            "Created": "2026-12-31T22:14:42.2Z",
            "State": { "Status": "running" },
            "Config": { "Labels": {
                "milyan.tenant": "local", "milyan.session": "s-1",
                "milyan.owner-host": "laptop", "milyan.owner-pid": "77",
            } },
        },
        {
            // Made by a version that did not record who made it.
            "Name": "/milyan-old",
            "Created": "2026-12-31T22:14:42Z",
            "State": { "Status": "exited" },
            "Config": { "Labels": { "milyan.session": "s-0" } },
        },
    ]));
    assert_eq!(containers.len(), 2);
    assert_eq!(containers[0].name, "milyan-s-1-77");
    assert_eq!(
        containers[0].owner,
        Some(Owner {
            host: "laptop".into(),
            pid: 77
        })
    );
    assert_eq!(containers[0].created, Some(1_798_755_282));
    assert!(!containers[0].ended);
    assert!(containers[1].owner.is_none() && containers[1].ended);

    let networks = docker_networks(&json!([{
        "Name": "milyan-s-1-77-net",
        "Created": "2026-12-31T17:14:42.2-05:00",
        "Labels": { "milyan.session": "s-1", "milyan.owner-host": "laptop", "milyan.owner-pid": "77" },
    }]));
    assert_eq!(networks[0].kind, Kind::Network);
    assert_eq!(networks[0].created, containers[0].created);

    let labels = |role: &str, layout: &str| {
        json!({
            "milyan.dev/tenant": "local", "milyan.dev/session": "s-2",
            "milyan.dev/owner-host": "laptop", "milyan.dev/owner-pid": "88",
            "milyan.dev/role": role, "milyan.dev/layout": layout,
            "milyan.dev/sandbox": "milyan-s-2-88",
        })
    };
    let listed = kubernetes_items(&json!({ "items": [
        { "kind": "Pod", "status": { "phase": "Running" },
          "metadata": { "name": "milyan-s-2-88", "labels": labels("sandbox", "workspace"),
                        "creationTimestamp": "2026-12-31T22:14:42Z" } },
        { "kind": "Pod", "status": { "phase": "Running" },
          "metadata": { "name": "milyan-s-2-88-proxy", "labels": labels("proxy", "") } },
        { "kind": "Pod", "status": { "phase": "Running" },
          "metadata": { "name": "milyan-s-3-88", "labels": labels("sandbox", "image") } },
        { "kind": "Pod", "status": { "phase": "Failed", "reason": "DeadlineExceeded" },
          "metadata": { "name": "milyan-s-4-88", "labels": labels("sandbox", "workspace") } },
        { "kind": "NetworkPolicy",
          "metadata": { "name": "milyan-s-2-88", "labels": labels("sandbox", "") } },
        { "kind": "ConfigMap", "metadata": { "name": "not-ours" } },
    ] }));
    let names: Vec<&str> = listed.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "milyan-s-2-88",
            "milyan-s-2-88-proxy",
            "milyan-s-3-88",
            "milyan-s-4-88",
            "milyan-s-2-88"
        ]
    );
    // Only a running pod with a copied workspace holds work that is
    // nowhere else. One that ended has lost it already.
    let holds: Vec<bool> = listed.iter().map(|item| item.holds_work).collect();
    assert_eq!(holds, [true, false, false, false, false]);
    let ended: Vec<bool> = listed.iter().map(|item| item.ended).collect();
    assert_eq!(ended, [false, false, false, true, false]);
    assert_eq!(listed[4].kind, Kind::NetworkPolicy);
    assert_eq!(listed[4].sandbox, listed[0].sandbox);
    assert_eq!(listed[0].owner.as_ref().map(|owner| owner.pid), Some(88));
}

// ---------------------------------------------------------------------
// From here on: a real engine, and a real cluster when one is named.
// ---------------------------------------------------------------------

const KEY_NAME: &str = "MILYAN_SWEEP_TEST_KEY";

/// A model endpoint that takes every request and never answers, so a
/// session waits in the middle of its first step for as long as the test
/// needs. Returns its base URL.
fn silent_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let url = format!("http://{}/v1", listener.local_addr().expect("has address"));
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    url
}

/// Writes a config for `driver` and a policy that allows it. `extra` is
/// more lines for the `sandbox` section.
fn write_config(dir: &Path, tenant: &str, url: &str, driver: &str, extra: &str) -> PathBuf {
    let policy = include_str!("../policies/development.yaml")
        .replace(
            "allowedDrivers: [local, docker]",
            "allowedDrivers: [docker, kubernetes]",
        )
        .replace("allowHosts: [\"*\"]", "allowHosts: []");
    std::fs::write(dir.join("policy.yaml"), policy).expect("writes policy");
    let config = format!(
        "tenant: {tenant}
policy: policy.yaml
models:
  - name: main
    dialect: openai
    baseUrl: {url}
    apiKeyRef: {KEY_NAME}
    model: test-model
sandbox:
  driver: {driver}
  image: alpine:3.20
{extra}"
    );
    let path = dir.join("config.yaml");
    std::fs::write(&path, config).expect("writes config");
    path
}

/// Starts `milyan run` on a task the silent endpoint never answers.
fn start_run(config: &Path, workdir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_milyan"))
        .args(["run", "--config"])
        .arg(config)
        .arg("--workdir")
        .arg(workdir)
        .arg("wait")
        .env(KEY_NAME, "sk-test-not-a-key")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary runs")
}

fn sweep(config: Option<&Path>, tenant: &str, more: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_milyan"));
    command.arg("sweep").args(["--tenant", tenant]).args(more);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    command.output().expect("binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The names of the Docker containers a process made for a tenant.
fn containers_of(tenant: &str, pid: u32) -> Vec<String> {
    let output = Command::new("docker")
        .args(["ps", "--all", "--format", "{{.Names}}"])
        .args(["--filter", &format!("label=milyan.tenant={tenant}")])
        .args(["--filter", &format!("label=milyan.owner-pid={pid}")])
        .output()
        .expect("docker ps runs");
    stdout(&output).lines().map(str::to_string).collect()
}

/// Waits until `look` finds something, for at most two minutes.
fn wait_for(what: &str, look: impl Fn() -> Vec<String>) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let found = look();
        if !found.is_empty() {
            return found;
        }
        assert!(Instant::now() < deadline, "{what} did not appear");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Waits until `look` finds nothing.
fn wait_gone(what: &str, look: impl Fn() -> Vec<String>) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !look().is_empty() {
        assert!(
            Instant::now() < deadline,
            "{what} is still there: {:?}",
            look()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn signal(child: &Child, name: &str) {
    let sent = Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(sent.success());
}

/// What a finished child printed on stderr.
fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(pipe) = child.stderr.as_mut() {
        let _ = pipe.read_to_string(&mut text);
    }
    text
}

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

fn in_docker(settings: &Path, workdir: &Path) {
    let tenant = format!("sweep-docker-{}", std::process::id());
    let config = write_config(settings, &tenant, &silent_endpoint(), "docker", "");

    // A harness that is killed leaves its container behind.
    let mut killed = start_run(&config, workdir);
    let left = wait_for("the container of the first run", || {
        containers_of(&tenant, killed.id())
    });
    signal(&killed, "KILL");
    killed.wait().expect("ends");
    assert_eq!(
        containers_of(&tenant, killed.id()),
        left,
        "nobody removed it"
    );

    // A second harness runs on.
    let mut running = start_run(&config, workdir);
    let used = wait_for("the container of the second run", || {
        containers_of(&tenant, running.id())
    });

    // Without --remove the sweep only says what it sees.
    let listed = sweep(None, &tenant, &[]);
    assert_eq!(listed.status.code(), Some(0), "{}", stderr(&listed));
    let table = stdout(&listed);
    let line = |name: &str| {
        table
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("{name} is not in:\n{table}"))
            .to_string()
    };
    assert!(line(&left[0]).ends_with("orphan"), "{table}");
    assert!(line(&used[0]).ends_with("in use"), "{table}");
    assert!(line(&left[0]).contains(&format!("this machine, process {}", killed.id())));
    assert!(stderr(&listed).contains("1 to remove, nothing removed"));
    assert_eq!(containers_of(&tenant, killed.id()), left);

    // With it, the orphan goes and the one in use stays.
    let swept = sweep(None, &tenant, &["--remove"]);
    assert_eq!(swept.status.code(), Some(0), "{}", stderr(&swept));
    assert!(
        stderr(&swept).contains("removed=1 kept=0"),
        "{}",
        stderr(&swept)
    );
    assert!(containers_of(&tenant, killed.id()).is_empty());
    assert_eq!(containers_of(&tenant, running.id()), used);

    // A harness that is asked to stop removes its container itself, and
    // says by its exit code that a signal ended it.
    signal(&running, "INT");
    let status = running.wait().expect("ends");
    let said = stderr_of(&mut running);
    assert_eq!(status.code(), Some(130), "{said}");
    assert!(said.contains("[interrupted] interrupt signal"), "{said}");
    assert!(containers_of(&tenant, running.id()).is_empty());

    let nothing = sweep(None, &tenant, &["--remove"]);
    assert!(stdout(&nothing).is_empty());
    assert!(stderr(&nothing).contains("nothing of a harness is there"));
}

/// The names of the pods and policies a process made for a tenant.
fn in_cluster_of(context: &str, namespace: &str, tenant: &str, pid: u32) -> Vec<String> {
    let selector = format!("milyan.dev/tenant={tenant},milyan.dev/owner-pid={pid}");
    let output = Command::new("kubectl")
        .args(["--context", context, "--namespace", namespace])
        .args(["get", "pod,networkpolicy", "--selector", &selector])
        .args(["--output", "name"])
        .output()
        .expect("kubectl runs");
    stdout(&output).lines().map(str::to_string).collect()
}

fn in_kubernetes(context: &str, settings: &Path, workdir: &Path) {
    let namespace = "milyan-test";
    let _ = Command::new("kubectl")
        .args(["--context", context, "create", "namespace", namespace])
        .output();
    let tenant = format!("sweep-kube-{}", std::process::id());
    let cluster = format!(
        "  kubernetes:\n    context: {context}\n    namespace: {namespace}\n    \
         maxLifetimeMinutes: 15\n"
    );
    let config = write_config(
        settings,
        &tenant,
        &silent_endpoint(),
        "kubernetes",
        &cluster,
    );
    std::fs::write(workdir.join("work.txt"), "a session's work\n").expect("writes");
    let of = |pid: u32| in_cluster_of(context, namespace, &tenant, pid);
    // The run says so once the workspace is in the pod.
    let copied_in = |child: &mut Child| {
        let mut seen = String::new();
        let mut byte = [0u8; 1];
        let pipe = child.stderr.as_mut().expect("stderr is piped");
        while !seen.contains("files copied in") {
            assert_eq!(pipe.read(&mut byte).expect("reads"), 1, "{seen}");
            seen.push(byte[0] as char);
        }
    };

    // Killed: the pod and its policy stay, with the workspace in the pod.
    let mut killed = start_run(&config, workdir);
    copied_in(&mut killed);
    signal(&killed, "KILL");
    killed.wait().expect("ends");
    let left = of(killed.id());
    assert_eq!(left.len(), 2, "a pod and a policy: {left:?}");

    // The sweep does not throw a session's work away unasked.
    let refused = sweep(Some(&config), &tenant, &["--remove"]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    let said = stderr(&refused);
    assert!(said.contains("it holds a session's work"), "{said}");
    // The policy stays with its pod: without it the pod's network is open.
    assert!(said.contains("removed=0 kept=2"), "{said}");
    assert_eq!(of(killed.id()), left);

    // Asked to save it, it copies the work out and then removes the pod.
    let saved_to = TempDir::new().expect("temp dir");
    let save = saved_to.path().to_string_lossy().into_owned();
    let swept = sweep(Some(&config), &tenant, &["--remove", "--save", &save]);
    assert_eq!(swept.status.code(), Some(0), "{}", stderr(&swept));
    let pod = left
        .iter()
        .find_map(|name| name.strip_prefix("pod/"))
        .expect("a pod was left");
    assert_eq!(
        std::fs::read_to_string(saved_to.path().join(pod).join("work.txt")).expect("was saved"),
        "a session's work\n"
    );
    wait_gone("the orphan pod", || of(killed.id()));

    // Asked to stop: the workspace comes back and the pod goes.
    let mut stopped = start_run(&config, workdir);
    copied_in(&mut stopped);
    signal(&stopped, "TERM");
    let status = stopped.wait().expect("ends");
    let said = stderr_of(&mut stopped);
    assert_eq!(status.code(), Some(130), "{said}");
    assert!(said.contains("[interrupted] terminate signal"), "{said}");
    assert!(said.contains("copied back"), "{said}");
    wait_gone("the pod of the stopped run", || of(stopped.id()));
}

#[test]
fn what_a_killed_harness_leaves_is_found_and_removed_and_what_runs_is_left_alone() {
    let settings = TempDir::new().expect("temp dir");
    let workdir = TempDir::new().expect("temp dir");
    if docker_is_there() {
        in_docker(settings.path(), workdir.path());
    }
    match std::env::var("MILYAN_KUBE_CONTEXT") {
        Ok(context) if !context.is_empty() => {
            in_kubernetes(&context, settings.path(), workdir.path());
        }
        _ => {
            assert!(
                std::env::var("MILYAN_REQUIRE_KUBERNETES").is_err(),
                "MILYAN_REQUIRE_KUBERNETES is set and MILYAN_KUBE_CONTEXT names no cluster"
            );
            eprintln!("skipped: MILYAN_KUBE_CONTEXT names no cluster");
        }
    }
}
