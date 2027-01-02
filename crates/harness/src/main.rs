//! `milyan` command-line entry point.
//!
//! `milyan run` runs one task. `milyan bench` runs the tasks of a benchmark,
//! several times each, and reports the numbers. `milyan sweep` lists and
//! removes the sandboxes a harness that died left behind.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use milyan::bench::adapters::{LocalTasks, TerminalBench};
use milyan::bench::report::{Summary, json_line, render, usd};
use milyan::bench::runner::{Launched, Launcher, Runner, RunnerConfig};
use milyan::bench::{BenchAdapter, Task, TaskResult};
use milyan::config::Config;
use milyan::context::compaction::{Compaction, Strategy};
use milyan::engine::session::{Approver, DEFAULT_MAX_STEPS, Observer, RunOutcome, Silent, Stop};
use milyan::engine::{ToolCall, ToolResult};
use milyan::guardrails::Verdict;
use milyan::sandbox::Sandbox;
use milyan::sandbox::kubernetes::Target;
use milyan::sandbox::sweep::{self, Item, Kind, Owner, State};
use milyan::telemetry::event_stream::{EventStream, Tee};
use milyan::tools::end::{EndTools, Ended, Means};
use milyan::wiring::Wiring;
use milyan::{Error, Result};

const USAGE: &str =
    "usage: milyan run --config <file> [--model <name>] [--workdir <dir>] [--max-steps <n>]
                  [--events <file>] [--system-prompt-file <file>] [--end-tools <file>]
                  (<task> | --task-file <file>)
       milyan bench --config <file> --tasks <dir> [--benchmark <local|terminal-bench>]
                    [--task <id>]... [--model <name>] [--repeats <n>] [--concurrency <n>]
                    [--limit <n>] [--max-steps <n>] [--out <dir>]
       milyan sweep [--config <file>] [--tenant <id>] [--remove] [--older-than <age>]
                    [--save <dir>] [--discard]
       milyan --version";

/// Exit codes: 0 the task completed (bench: the benchmark ran), 1 the harness
/// failed, 2 wrong arguments, 3 the session stopped before the task completed,
/// 4 the model ended the session with an end tool that means the task failed.
const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_STOPPED: u8 = 3;
const EXIT_TASK_FAILED: u8 = 4;
/// A signal ended the run: 128 and the number of the interrupt signal, as
/// shells report it.
const EXIT_INTERRUPTED: i32 = 130;

/// Longest tool input shown on one progress line.
const SHOWN_INPUT_CHARS: usize = 200;

/// The options of both commands. Each command reads the ones it knows and
/// refuses the rest.
#[derive(Debug, PartialEq, Eq)]
struct Args {
    config: PathBuf,
    /// Name of the entry under `models` in the config.
    model: String,
    max_steps: u32,
    /// `run`: where the tools work.
    workdir: PathBuf,
    /// `run`: the task.
    task: Option<String>,
    /// `run`: a file that gets one JSON line for each thing the session
    /// does, for a program that runs the harness.
    events: Option<PathBuf>,
    /// `run`: a file that holds the task, in place of the argument.
    task_file: Option<PathBuf>,
    /// `run`: a file whose text goes after the harness's own system prompt.
    /// A program that runs the harness says there who the agent is.
    system_prompt_file: Option<PathBuf>,
    /// `run`: a JSON file of end tools: see `tools::end`.
    end_tools: Option<PathBuf>,
    /// `bench`: directory of task files, or of task directories.
    tasks: Option<PathBuf>,
    /// `bench`: which benchmark the directory holds.
    benchmark: Benchmark,
    /// `bench`: run only these tasks. Empty runs all of them.
    only: Vec<String>,
    repeats: u32,
    concurrency: u32,
    limit: Option<usize>,
    /// `bench`: where results and workspaces go.
    out: Option<PathBuf>,
}

/// The benchmarks `milyan bench` can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Benchmark {
    /// One YAML file per task.
    #[default]
    Local,
    /// A Terminal-Bench 2 dataset: one directory per task.
    TerminalBench,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Run,
    Bench,
}

/// Parses what follows `milyan run` or `milyan bench`. The error is a
/// message for the user.
fn parse_args(command: Command, args: &[String]) -> std::result::Result<Args, String> {
    let mut parsed = Args {
        config: PathBuf::new(),
        model: "main".to_string(),
        max_steps: DEFAULT_MAX_STEPS,
        workdir: PathBuf::from("."),
        task: None,
        events: None,
        task_file: None,
        system_prompt_file: None,
        end_tools: None,
        tasks: None,
        benchmark: Benchmark::Local,
        only: Vec::new(),
        repeats: 1,
        concurrency: 1,
        limit: None,
        out: None,
    };
    let mut config = None;
    let bench = command == Command::Bench;

    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .ok_or_else(|| format!("{arg} needs a value"))
                .cloned()
        };
        // A whole number above 0.
        let count = |text: String| {
            text.parse::<u32>()
                .ok()
                .filter(|count| *count > 0)
                .ok_or_else(|| format!("{arg} needs a whole number above 0"))
        };
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(value()?)),
            "--model" => parsed.model = value()?,
            "--max-steps" => parsed.max_steps = count(value()?)?,
            "--workdir" if !bench => parsed.workdir = PathBuf::from(value()?),
            "--events" if !bench => parsed.events = Some(PathBuf::from(value()?)),
            "--task-file" if !bench => parsed.task_file = Some(PathBuf::from(value()?)),
            "--system-prompt-file" if !bench => {
                parsed.system_prompt_file = Some(PathBuf::from(value()?));
            }
            "--end-tools" if !bench => parsed.end_tools = Some(PathBuf::from(value()?)),
            "--tasks" if bench => parsed.tasks = Some(PathBuf::from(value()?)),
            "--benchmark" if bench => {
                parsed.benchmark = match value()?.as_str() {
                    LocalTasks::NAME => Benchmark::Local,
                    TerminalBench::NAME => Benchmark::TerminalBench,
                    other => return Err(format!("unknown benchmark: {other}")),
                }
            }
            "--task" if bench => parsed.only.push(value()?),
            "--repeats" if bench => parsed.repeats = count(value()?)?,
            "--concurrency" if bench => parsed.concurrency = count(value()?)?,
            "--limit" if bench => parsed.limit = Some(count(value()?)? as usize),
            "--out" if bench => parsed.out = Some(PathBuf::from(value()?)),
            flag if flag.starts_with("--") => return Err(format!("unknown option: {flag}")),
            _ if bench => return Err(format!("unexpected argument: {arg}")),
            _ if parsed.task.is_some() => {
                return Err("give the task as one quoted argument".into());
            }
            _ => parsed.task = Some(arg.clone()),
        }
    }
    parsed.config = config.ok_or("--config is required")?;
    match command {
        Command::Run if parsed.task.is_some() && parsed.task_file.is_some() => {
            Err("give the task as an argument or with --task-file, not both".into())
        }
        Command::Run if parsed.task.is_none() && parsed.task_file.is_none() => {
            Err("no task given".into())
        }
        Command::Bench if parsed.tasks.is_none() => Err("--tasks is required".into()),
        _ => Ok(parsed),
    }
}

/// The options of `milyan sweep`.
#[derive(Debug, PartialEq, Eq, Default)]
struct SweepArgs {
    /// Names the cluster and namespace to look at. Without it only Docker
    /// is swept.
    config: Option<PathBuf>,
    /// Remove what is found. Without it the command only lists.
    remove: bool,
    /// Also remove what another machine made, once it is this old.
    older_than: Option<Duration>,
    /// Copy the workspace out of a pod, into this directory, before the
    /// pod is removed.
    save: Option<PathBuf>,
    /// Remove pods that hold a workspace without copying it out.
    discard: bool,
    /// Look only at what the sessions of this tenant made.
    tenant: Option<String>,
}

/// Reads an age such as `90m`, `6h` or `2d`.
fn parse_age(text: &str) -> Option<Duration> {
    let (number, unit) = text.split_at(text.len().checked_sub(1)?);
    let seconds = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    let number: u64 = number.parse().ok().filter(|number| *number > 0)?;
    Some(Duration::from_secs(number.checked_mul(seconds)?))
}

/// Parses what follows `milyan sweep`. The error is a message for the user.
fn parse_sweep(args: &[String]) -> std::result::Result<SweepArgs, String> {
    let mut parsed = SweepArgs::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .ok_or_else(|| format!("{arg} needs a value"))
                .cloned()
        };
        match arg.as_str() {
            "--config" => parsed.config = Some(PathBuf::from(value()?)),
            "--remove" => parsed.remove = true,
            "--discard" => parsed.discard = true,
            "--save" => parsed.save = Some(PathBuf::from(value()?)),
            "--tenant" => parsed.tenant = Some(value()?),
            "--older-than" => {
                let age = parse_age(&value()?)
                    .ok_or("--older-than needs an age such as 90m, 6h or 2d")?;
                parsed.older_than = Some(age);
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }
    if parsed.save.is_some() && parsed.discard {
        return Err("--save and --discard cannot both be given".into());
    }
    Ok(parsed)
}

/// An age for people: `45s`, `12m`, `3h05m`, `2d04h`.
fn age_text(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d{:02}h", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

/// The table `milyan sweep` prints: one line per item.
fn sweep_table(found: &[(Item, State)], here: &str, now: u64) -> String {
    let mut rows = vec![[
        "KIND".to_string(),
        "NAME".to_string(),
        "SESSION".to_string(),
        "AGE".to_string(),
        "MADE BY".to_string(),
        "STATE".to_string(),
    ]];
    for (item, state) in found {
        let owner = match &item.owner {
            Some(owner) if owner.host == here => format!("this machine, process {}", owner.pid),
            Some(owner) => format!("{}, process {}", owner.host, owner.pid),
            None => "not recorded".to_string(),
        };
        rows.push([
            item.kind.name().to_string(),
            item.name.clone(),
            item.session.clone(),
            item.created
                .map(|created| age_text(now.saturating_sub(created)))
                .unwrap_or_else(|| "?".to_string()),
            owner,
            state.name().to_string(),
        ]);
    }
    let mut widths = [0; 6];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut table = String::new();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        table.push_str(line.join("  ").trim_end());
        table.push('\n');
    }
    table
}

/// Lists what harnesses left behind and, when asked, removes it. Returns
/// whether everything that was to be removed is gone.
async fn sweep(args: &SweepArgs) -> Result<bool> {
    let target = match &args.config {
        Some(path) => Config::load(path)?
            .sandbox
            .kubernetes
            .map(|cluster| Target {
                context: cluster.context,
                namespace: cluster.namespace,
            }),
        None => None,
    };
    let mut items = Vec::new();
    match sweep::find_in_docker().await? {
        Some(found) => items.extend(found),
        None => eprintln!("[sweep] no Docker engine answers: Docker is not looked at"),
    }
    match &target {
        Some(target) => items.extend(sweep::find_in_kubernetes(target).await?),
        None => eprintln!(
            "[sweep] no cluster is named: only Docker is looked at. \
             Give --config with sandbox.kubernetes to look at pods"
        ),
    }

    if let Some(tenant) = &args.tenant {
        items.retain(|item| item.of_tenant(tenant));
    }

    let here = Owner::here().host;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let runs = |pid: u32| {
        Owner {
            host: here.clone(),
            pid,
        }
        .runs()
    };
    let mut found: Vec<(Item, State)> = items
        .into_iter()
        .map(|item| {
            let state = sweep::state(&item, &here, &runs, args.older_than, now);
            (item, state)
        })
        .collect();
    // What runs goes before what it runs on: a network cannot be removed
    // while a container is on it.
    found.sort_by_key(|(item, _)| {
        let late = matches!(item.kind, Kind::Network | Kind::NetworkPolicy);
        (late, item.name.clone())
    });
    if found.is_empty() {
        eprintln!("[sweep] nothing of a harness is there");
        return Ok(true);
    }
    print!("{}", sweep_table(&found, &here, now));

    let leaving: Vec<&Item> = found
        .iter()
        .filter(|(_, state)| state.removed())
        .map(|(item, _)| item)
        .collect();
    let unknown = found
        .iter()
        .filter(|(_, state)| *state == State::Unknown)
        .count();
    if unknown > 0 && args.older_than.is_none() {
        eprintln!(
            "[sweep] {unknown} of unknown state stay: whether their harness runs cannot be \
             seen from this machine. --older-than <age> removes those older than the age"
        );
    }
    if !args.remove {
        eprintln!(
            "[sweep] {} to remove, nothing removed: give --remove to remove them",
            leaving.len()
        );
        return Ok(true);
    }

    let (mut removed, mut kept) = (0, 0);
    // Sandboxes whose pod stays. Their policies stay too: without its
    // policy a pod's network is open.
    let mut staying: Vec<&str> = Vec::new();
    for item in leaving {
        if item.kind == Kind::NetworkPolicy && staying.contains(&item.sandbox.as_str()) {
            kept += 1;
            continue;
        }
        if item.holds_work && !args.discard {
            let saved = match (&args.save, &target) {
                (Some(dir), Some(target)) => sweep::save(item, target, dir).await,
                _ => {
                    eprintln!(
                        "[sweep] pod {} stays: it holds a session's work that is not on any \
                         disk of yours. --save <dir> copies it out first; --discard removes \
                         the pod without",
                        item.name
                    );
                    staying.push(&item.sandbox);
                    kept += 1;
                    continue;
                }
            };
            match saved {
                Ok((into, count)) => eprintln!(
                    "[sweep] pod {}: {count} files and directories saved to {}",
                    item.name,
                    into.display()
                ),
                Err(error) => {
                    eprintln!("[sweep] pod {} stays: {error}", item.name);
                    staying.push(&item.sandbox);
                    kept += 1;
                    continue;
                }
            }
        }
        match sweep::remove(item, target.as_ref()).await {
            Ok(()) => removed += 1,
            Err(error) => {
                eprintln!("[sweep] {error}");
                if item.kind == Kind::Pod {
                    staying.push(&item.sandbox);
                }
                kept += 1;
            }
        }
    }
    eprintln!("[sweep] removed={removed} kept={kept}");
    Ok(kept == 0)
}

/// Prints progress: the model's text to stdout as it arrives, everything
/// else to stderr, so stdout holds only what the model said.
struct Printer;

impl Observer for Printer {
    fn text(&self, delta: &str) {
        print!("{delta}");
        // Without a flush the text appears a line at a time.
        let _ = std::io::stdout().flush();
    }

    fn tool_started(&self, call: &ToolCall) {
        let input: String = call
            .input
            .to_string()
            .chars()
            .take(SHOWN_INPUT_CHARS)
            .collect();
        eprintln!("\n[tool] {} {input}", call.name);
    }

    fn tool_finished(&self, call: &ToolCall, result: &ToolResult) {
        let status = if result.is_error { "failed" } else { "ok" };
        eprintln!(
            "[tool] {} {status}, {} bytes",
            call.name,
            result.content.len()
        );
    }

    fn compacted(&self, compaction: &Compaction) {
        let what = match compaction.strategy {
            Strategy::DropOldToolResults => "old tool results cleared",
            Strategy::Summarise => "messages summarised",
        };
        eprintln!(
            "\n[context] {} {what}: about {} input tokens, then {}",
            compaction.changed, compaction.tokens_before, compaction.tokens_after
        );
    }

    fn subagent_started(&self, agent: &str, task: &str) {
        let task: String = task.chars().take(SHOWN_INPUT_CHARS).collect();
        eprintln!("\n[subagent] {agent} started: {task}");
    }

    fn subagent_finished(&self, agent: &str, stop: &Stop) {
        eprintln!("\n[subagent] {agent} ended: {}", stop.label());
    }

    fn guardrail(&self, check: &str, verdict: &Verdict) {
        // Not the rewritten text itself: that is the tool's result.
        match verdict {
            Verdict::Rewrite { reason, .. } => {
                eprintln!("\n[guardrail] {check}: Rewrite {{ reason: {reason:?} }}")
            }
            other => eprintln!("\n[guardrail] {check}: {other:?}"),
        }
    }
}

fn cost_text(cost_micro_usd: Option<u64>) -> String {
    cost_micro_usd.map(usd).unwrap_or_else(|| "unknown".into())
}

/// Says when the policy's money limit cannot be enforced, so nobody takes
/// it for a limit that holds.
fn budget_note(wiring: &Wiring) {
    if !wiring.has_price() {
        eprintln!(
            "\n[budget] the model has no price in the config, so the policy's maxUsd is not \
             enforced. maxTokens and timeoutMinutes are."
        );
    }
}

/// Whether a person's answer to "allow?" means yes. Anything else, an
/// empty line included, means no.
fn says_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Asks the person at the terminal, on stderr, and reads the answer from
/// stdin.
struct TerminalApprover;

#[async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, check: &str, prompt: &str) -> bool {
        eprint!("\n[approval] {check} asks: may the agent {prompt}?\n[approval] allow? [y/N] ");
        let answer = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        })
        .await;
        match answer {
            Ok(Ok(line)) => says_yes(&line),
            _ => false,
        }
    }
}

/// Sends the last spans before the process ends, and says so when some were
/// lost.
async fn telemetry_report(wiring: &Wiring) {
    if let Some((exported, dropped)) = wiring.flush_telemetry().await {
        eprintln!("[telemetry] spans exported={exported} dropped={dropped}");
    }
}

/// The signals that ask a program to stop: Ctrl-C at a terminal, and
/// `kill` without a number.
///
/// From the moment this exists, neither signal ends the process by itself.
/// One that arrives early is kept until someone waits for it, so a signal
/// during the start of a sandbox does not leave half of one behind.
struct StopSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl StopSignals {
    /// `None` when the system does not let the signals be waited for: the
    /// run then goes on as before, and a signal ends it at once.
    fn listen() -> Option<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Some(Self {
            interrupt: signal(SignalKind::interrupt()).ok()?,
            terminate: signal(SignalKind::terminate()).ok()?,
        })
    }

    /// Waits for the next of the two. Returns which it was.
    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "interrupt signal",
            _ = self.terminate.recv() => "terminate signal",
        }
    }
}

/// Waits for the next stop signal, for ever when none can be waited for.
async fn stop_signal(signals: &mut Option<StopSignals>) -> &'static str {
    match signals {
        Some(signals) => signals.next().await,
        None => std::future::pending().await,
    }
}

/// The text of a file an option names.
fn read_option(option: &str, path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .map_err(|error| Error::Config(format!("{option} {}: {error}", path.display())))
}

/// What `run` did: how the session stopped, and the end tool the model
/// called, if it called one.
struct Ran {
    outcome: RunOutcome,
    ended: Option<Ended>,
}

async fn run(args: &Args) -> Result<Ran> {
    // Before anything is made that a signal could leave behind.
    let mut signals = StopSignals::listen();
    let wiring = Wiring::load(&args.config, &args.model)?;
    // Opened before the sandbox is made, so that a start that fails is in
    // the file too.
    let events = match &args.events {
        Some(path) => Some(Arc::new(EventStream::create(
            path,
            &args.model,
            wiring.redact_fn(),
        )?)),
        None => None,
    };
    let observer: Arc<dyn Observer> = match &events {
        Some(events) => Arc::new(Tee(Arc::new(Printer), events.clone())),
        None => Arc::new(Printer),
    };
    // Read before the sandbox is made: a file that is wrong leaves nothing
    // behind.
    let inputs = (|| {
        let task = match &args.task_file {
            Some(path) => read_option("--task-file", path)?,
            None => args.task.clone().unwrap_or_default(),
        };
        let system = match &args.system_prompt_file {
            Some(path) => Some(read_option("--system-prompt-file", path)?),
            None => None,
        };
        let end_tools = match &args.end_tools {
            Some(path) => Some(Arc::new(EndTools::read(path)?)),
            None => None,
        };
        Ok((task, system, end_tools))
    })();
    let launched = match inputs {
        Ok(inputs) => wiring
            .session(&args.workdir, observer, args.max_steps)
            .await
            .map(|launched| (launched, inputs)),
        Err(error) => Err(error),
    };
    if let (Err(error), Some(events)) = (&launched, &events) {
        events.failed(&error.to_string());
    }
    let (
        Launched {
            mut session,
            sandbox,
            notes,
        },
        (task, system, end_tools),
    ) = launched?;
    if let Some(more) = system
        .as_deref()
        .map(str::trim)
        .filter(|more| !more.is_empty())
    {
        // What a ticket or an agent definition says can hold a credential.
        let more = wiring.redact(more);
        session.system = Some(match session.system.take() {
            Some(own) => format!("{own}\n\n{more}"),
            None => more,
        });
    }
    if let Some(end_tools) = &end_tools {
        session.tools = session.tools.clone().with_source(end_tools.clone());
        session.end_tools = Some(end_tools.clone());
    }
    for note in &notes {
        eprintln!("[mcp] {note}");
    }
    judge_note(&wiring);
    // Only a person at a terminal can be asked. Otherwise a call that
    // needs approval is refused.
    if std::io::stdin().is_terminal() {
        session.approver = Arc::new(TerminalApprover);
    }
    // A task pasted from a ticket or a log can hold a credential.
    let task = wiring.redact(&task);
    let outcome = tokio::select! {
        outcome = session.run(&task) => Some(outcome),
        signal = stop_signal(&mut signals) => {
            eprintln!(
                "\n[interrupted] {signal}: the session stops and its sandbox is removed. \
                 Again to leave at once, with the sandbox left behind"
            );
            if let Some(events) = &events {
                events.interrupted(signal);
            }
            None
        }
    };
    let Some(outcome) = outcome else {
        // The same end as any other, so that no container or pod stays and
        // a pod's workspace comes back. A second signal gives up on that.
        let tidy = async {
            telemetry_report(&wiring).await;
            stop_commands(sandbox.as_ref()).await;
            if let Err(error) = sandbox.destroy().await {
                eprintln!("error: {error}");
            }
        };
        tokio::select! {
            () = tidy => {}
            _ = stop_signal(&mut signals) => {
                eprintln!("[interrupted] left at once: milyan sweep finds what stays");
            }
        }
        std::process::exit(EXIT_INTERRUPTED);
    };
    let ended = end_tools.as_ref().and_then(|tools| tools.ended());
    if let Some(events) = &events {
        match &outcome {
            Ok(outcome) => events.done(outcome, ended.as_ref()),
            Err(error) => events.failed(&error.to_string()),
        }
    }
    if outcome.is_ok() {
        budget_note(&wiring);
    }
    telemetry_report(&wiring).await;
    redaction_report(&wiring);
    // Said out loud: a command that failed for this reason is hard to tell
    // from one that failed for another.
    if let Ok(denied) = sandbox.denied_hosts().await
        && !denied.is_empty()
    {
        eprintln!(
            "\n[egress] not allowed by the policy: {}",
            denied.join(", ")
        );
    }
    stop_commands(sandbox.as_ref()).await;
    sandbox.destroy().await?;
    Ok(Ran {
        outcome: outcome?,
        ended,
    })
}

/// Ends what the session left running, so that the workspace holds still
/// while it is brought back. The sandbox goes either way.
async fn stop_commands(sandbox: &dyn Sandbox) {
    if let Err(error) = sandbox.stop_commands().await {
        eprintln!("error: {error}");
    }
}

/// Says which credentials were kept from the model, by name, never by
/// value.
fn redaction_report(wiring: &Wiring) {
    let hits = wiring.redactions();
    if hits.is_empty() {
        return;
    }
    let total: u64 = hits.iter().map(|(_, count)| count).sum();
    let names: Vec<String> = hits
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect();
    eprintln!(
        "\n[redacted] {total} credentials kept from the model: {}",
        names.join(" ")
    );
}

/// Says which checks the policy asks for and this run does not have.
fn judge_note(wiring: &Wiring) {
    let idle = wiring.checks_without_judge();
    if !idle.is_empty() {
        eprintln!(
            "[judge] the policy switches on {} and the config has no model named judge: \
             these checks do nothing in this run",
            idle.join(", ")
        );
    }
}

fn report(outcome: &RunOutcome) {
    let metrics = &outcome.metrics;
    let stop = match &outcome.stop {
        Stop::Completed => "completed".to_string(),
        Stop::StepLimit => "stopped: step limit reached".to_string(),
        Stop::TimeLimit => "stopped: time limit reached".to_string(),
        Stop::MaxTokens => "stopped: the model's reply was cut off".to_string(),
        Stop::Refused => "stopped: the model declined to answer".to_string(),
        Stop::ModelStopped { reason } => format!("stopped: the model ended with {reason}"),
        Stop::Guardrail { check, reason } => format!("stopped by check {check}: {reason}"),
    };
    eprintln!(
        "\n[done] {stop}\n[done] steps={} tool_calls={} tool_errors={} input_tokens={} cached_input_tokens={} cache_write_input_tokens={} output_tokens={} cost_usd={} model_time={:.1}s tool_time={:.1}s rate_limit_wait={:.1}s model_calls={} subagents={}",
        outcome.steps,
        metrics.tool_calls,
        metrics.tool_errors,
        metrics.usage.input_tokens,
        metrics.usage.cached_input_tokens,
        metrics.usage.cache_write_input_tokens,
        metrics.usage.output_tokens,
        cost_text(metrics.cost()),
        metrics.model_time.as_secs_f64(),
        metrics.tool_time.as_secs_f64(),
        metrics.rate_limit_wait.as_secs_f64(),
        metrics.model_calls,
        metrics.subagents,
    );
    if metrics.judge_calls > 0 {
        eprintln!(
            "[judge] calls={} failed={} tokens={} (counted in the totals above)",
            metrics.judge_calls, metrics.judge_failed, metrics.judge_tokens
        );
    }
}

/// Gives every run of every task its own empty directory under `out`.
struct FreshWorkdirs<'a> {
    wiring: &'a Wiring,
    out: &'a Path,
    max_steps: u32,
}

#[async_trait]
impl Launcher for FreshWorkdirs<'_> {
    async fn launch(&self, task: &Task, run: u32) -> Result<Launched> {
        let workdir = self.out.join(&task.id).join(format!("run-{run}"));
        std::fs::create_dir_all(&workdir)
            .map_err(|error| Error::Io(format!("{}: {error}", workdir.display())))?;
        let mut launched = self
            .wiring
            .task_session(task, &workdir, Arc::new(Silent), self.max_steps)
            .await?;
        // So the trace of a run can be found by its task.
        launched.session.labels = vec![
            ("milyan.bench.task", task.id.clone()),
            ("milyan.bench.run", run.to_string()),
        ];
        Ok(launched)
    }
}

/// One line per finished run, on stderr.
fn progress(result: &TaskResult) {
    let verdict = match (result.solved, &result.error) {
        (Some(true), _) => "solved".to_string(),
        (Some(false), _) => "not solved".to_string(),
        (None, error) => format!("error: {}", error.as_deref().unwrap_or("unknown")),
    };
    let ended = result.stop.as_ref().map_or("-", |stop| stop.label());
    eprintln!(
        "[run] {} #{}: {verdict} ({ended}, steps={}, time={:.0}s, cost_usd={})",
        result.task_id,
        result.run,
        result.steps,
        result.wall_time.as_secs_f64(),
        cost_text(result.cost_micro_usd),
    );
}

async fn bench(args: &Args) -> Result<()> {
    let wiring = Wiring::load(&args.config, &args.model)?;
    budget_note(&wiring);
    judge_note(&wiring);
    let tasks_dir = args.tasks.as_deref().unwrap_or(Path::new("."));
    let adapter: Box<dyn BenchAdapter> = match args.benchmark {
        Benchmark::Local => Box::new(LocalTasks::load(tasks_dir)?),
        Benchmark::TerminalBench => Box::new(TerminalBench::load(tasks_dir)?),
    };
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let out = match &args.out {
        Some(out) => out.clone(),
        None => PathBuf::from(format!("bench-out/{started_at}")),
    };
    let io = |error: std::io::Error| Error::Io(format!("{}: {error}", out.display()));
    std::fs::create_dir_all(&out).map_err(io)?;
    // The local sandbox refuses paths outside its root, so the root must be
    // absolute before any run changes directory under it.
    let out = out.canonicalize().map_err(io)?;

    eprintln!(
        "[bench] benchmark={} model={} repeats={} concurrency={} out={}",
        adapter.name(),
        wiring.model().model,
        args.repeats,
        args.concurrency,
        out.display()
    );
    if !wiring.has_price() {
        eprintln!("[bench] the model has no price in the config: cost will be unknown");
    }
    let runner = Runner::new(RunnerConfig {
        concurrency: args.concurrency,
        limit: args.limit,
        repeats: args.repeats,
        only: args.only.clone(),
    });
    let launcher = FreshWorkdirs {
        wiring: &wiring,
        out: &out,
        max_steps: args.max_steps,
    };
    let results = runner.run(adapter.as_ref(), &launcher, &progress).await;
    telemetry_report(&wiring).await;
    let results = results?;

    let lines: String = results
        .iter()
        .map(|result| format!("{}\n", json_line(result)))
        .collect();
    std::fs::write(out.join("results.jsonl"), lines).map_err(io)?;
    let mut about = wiring.conditions();
    about["benchmark"] = adapter.name().into();
    about["repeats"] = args.repeats.into();
    about["concurrency"] = args.concurrency.into();
    about["maxSteps"] = args.max_steps.into();
    // Only some of the tasks ran, which a score must not hide.
    about["selected"] = (args.limit.is_some() || !args.only.is_empty()).into();
    about["startedAt"] = started_at.into();
    about["version"] = milyan::VERSION.into();
    std::fs::write(out.join("run.json"), format!("{about:#}\n")).map_err(io)?;
    let table = render(&results);
    std::fs::write(out.join("report.md"), &table).map_err(io)?;

    let summary = Summary::from_results(&results);
    println!("{table}");
    eprintln!(
        "[bench] solved {}/{} runs, {} harness errors, total cost_usd={}, results in {}",
        summary.solved,
        summary.tasks,
        summary.errored,
        cost_text(summary.cost()),
        out.display()
    );
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("milyan {}", milyan::VERSION);
            return ExitCode::SUCCESS;
        }
        // Not for people: the harness starts itself like this to run one
        // script of code mode, away from its own memory and environment.
        Some(milyan::mcp::script::RUNNER_COMMAND) => {
            let ran = std::thread::spawn(|| {
                milyan::mcp::script::run_as_child(std::io::stdin().lock(), std::io::stdout().lock())
            })
            .join();
            return match ran {
                Ok(Ok(())) => ExitCode::SUCCESS,
                _ => ExitCode::from(EXIT_FAILED),
            };
        }
        Some("run") => Command::Run,
        Some("bench") => Command::Bench,
        Some("sweep") => {
            let parsed = match parse_sweep(&args[1..]) {
                Ok(parsed) => parsed,
                Err(message) => {
                    eprintln!("error: {message}\n{USAGE}");
                    return ExitCode::from(EXIT_USAGE);
                }
            };
            return match sweep(&parsed).await {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(EXIT_FAILED),
                Err(error) => {
                    eprintln!("error: {error}");
                    ExitCode::from(EXIT_FAILED)
                }
            };
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let parsed = match parse_args(command, &args[1..]) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("error: {message}\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let ended = match command {
        Command::Run => run(&parsed).await.map(|ran| {
            report(&ran.outcome);
            match ran.ended {
                _ if ran.outcome.stop != Stop::Completed => EXIT_STOPPED,
                Some(ended) if ended.means == Means::Failed => {
                    eprintln!(
                        "[ended] the agent reported that the task failed: {}",
                        ended.tool
                    );
                    EXIT_TASK_FAILED
                }
                _ => 0,
            }
        }),
        Command::Bench => bench(&parsed).await.map(|()| 0),
    };
    match ended {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn run_defaults_fill_what_is_not_given() {
        let parsed =
            parse_args(Command::Run, &args(&["--config", "c.yaml", "fix the bug"])).expect("ok");
        assert_eq!(parsed.config, PathBuf::from("c.yaml"));
        assert_eq!(parsed.model, "main");
        assert_eq!(parsed.workdir, PathBuf::from("."));
        assert_eq!(parsed.max_steps, DEFAULT_MAX_STEPS);
        assert_eq!(parsed.task.as_deref(), Some("fix the bug"));
    }

    #[test]
    fn every_run_option_is_read() {
        let parsed = parse_args(
            Command::Run,
            &args(&[
                "task",
                "--max-steps",
                "3",
                "--workdir",
                "/w",
                "--model",
                "judge",
                "--config",
                "c.yaml",
            ]),
        )
        .expect("parses");
        assert_eq!(parsed.max_steps, 3);
        assert_eq!(parsed.workdir, PathBuf::from("/w"));
        assert_eq!(parsed.model, "judge");
    }

    #[test]
    fn bad_run_arguments_are_named() {
        let error = |words: &[&str]| parse_args(Command::Run, &args(words)).expect_err("refused");
        assert_eq!(error(&["task"]), "--config is required");
        assert_eq!(error(&["--config", "c.yaml"]), "no task given");
        assert_eq!(error(&["--config"]), "--config needs a value");
        assert_eq!(
            error(&["--config", "c.yaml", "--fast", "task"]),
            "unknown option: --fast"
        );
        assert_eq!(
            error(&["--config", "c.yaml", "--max-steps", "0", "task"]),
            "--max-steps needs a whole number above 0"
        );
        assert_eq!(
            error(&["--config", "c.yaml", "fix", "it"]),
            "give the task as one quoted argument"
        );
        // A bench option is not a run option.
        assert_eq!(
            error(&["--config", "c.yaml", "--repeats", "3", "task"]),
            "unknown option: --repeats"
        );
    }

    #[test]
    fn sweep_options_are_read_and_checked() {
        let parsed = parse_sweep(&args(&[
            "--config",
            "c.yaml",
            "--tenant",
            "team-a",
            "--remove",
            "--older-than",
            "6h",
            "--save",
            "out",
        ]))
        .expect("ok");
        assert_eq!(parsed.config, Some(PathBuf::from("c.yaml")));
        assert_eq!(parsed.tenant.as_deref(), Some("team-a"));
        assert!(parsed.remove && !parsed.discard);
        assert_eq!(parsed.older_than, Some(Duration::from_secs(6 * 3600)));
        assert_eq!(parsed.save, Some(PathBuf::from("out")));
        // Without options it lists, and removes nothing.
        assert_eq!(parse_sweep(&[]).expect("ok"), SweepArgs::default());

        let error = |words: &[&str]| parse_sweep(&args(words)).expect_err("refused");
        assert_eq!(
            error(&["--older-than", "soon"]),
            "--older-than needs an age such as 90m, 6h or 2d"
        );
        assert_eq!(
            error(&["--save", "out", "--discard"]),
            "--save and --discard cannot both be given"
        );
        assert_eq!(error(&["--force"]), "unknown option: --force");
        assert_eq!(error(&["--save"]), "--save needs a value");
    }

    #[test]
    fn ages_are_read_and_written() {
        assert_eq!(parse_age("90m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_age("2d"), Some(Duration::from_secs(172_800)));
        for wrong in ["", "h", "0h", "6", "-1h", "1.5h", "6 h"] {
            assert_eq!(parse_age(wrong), None, "{wrong:?}");
        }
        assert_eq!(age_text(45), "45s");
        assert_eq!(age_text(12 * 60 + 5), "12m");
        assert_eq!(age_text(3 * 3600 + 5 * 60), "3h05m");
        assert_eq!(age_text(2 * 86_400 + 4 * 3600), "2d04h");
    }

    #[test]
    fn the_sweep_table_has_one_aligned_line_per_item() {
        let item = |kind, name: &str, owner: Option<(&str, u32)>| Item {
            kind,
            name: name.into(),
            sandbox: String::new(),
            tenant: "local".into(),
            session: "s-1".into(),
            owner: owner.map(|(host, pid)| Owner {
                host: host.into(),
                pid,
            }),
            created: Some(1000),
            ended: false,
            holds_work: false,
        };
        let found = vec![
            (
                item(Kind::Container, "milyan-s-1-77", Some(("laptop", 77))),
                State::Orphan,
            ),
            (
                item(Kind::Pod, "milyan-s-1-9", Some(("ci-7", 9))),
                State::Unknown,
            ),
            (item(Kind::Network, "old-net", None), State::Unknown),
        ];
        assert_eq!(
            sweep_table(&found, "laptop", 1000 + 3 * 3600),
            "KIND       NAME           SESSION  AGE    MADE BY                   STATE\n\
             container  milyan-s-1-77  s-1      3h00m  this machine, process 77  orphan\n\
             pod        milyan-s-1-9   s-1      3h00m  ci-7, process 9           unknown\n\
             network    old-net        s-1      3h00m  not recorded              unknown\n"
        );
    }

    #[test]
    fn only_a_clear_yes_approves() {
        for yes in ["y", "Y", "yes", " YES \n"] {
            assert!(says_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "yep", "ok", "y es"] {
            assert!(!says_yes(no), "{no:?}");
        }
    }

    #[test]
    fn bench_options_are_read_and_checked() {
        let parsed = parse_args(
            Command::Bench,
            &args(&[
                "--config",
                "c.yaml",
                "--tasks",
                "t",
                "--repeats",
                "3",
                "--concurrency",
                "2",
                "--limit",
                "5",
                "--out",
                "o",
            ]),
        )
        .expect("parses");
        assert_eq!(parsed.tasks, Some(PathBuf::from("t")));
        assert_eq!(
            (parsed.repeats, parsed.concurrency, parsed.limit),
            (3, 2, Some(5))
        );
        assert_eq!(parsed.out, Some(PathBuf::from("o")));

        let error = |words: &[&str]| parse_args(Command::Bench, &args(words)).expect_err("refused");
        assert_eq!(error(&["--config", "c.yaml"]), "--tasks is required");
        assert_eq!(
            error(&["--config", "c.yaml", "--tasks", "t", "extra"]),
            "unexpected argument: extra"
        );
        assert_eq!(
            error(&["--config", "c.yaml", "--tasks", "t", "--workdir", "w"]),
            "unknown option: --workdir"
        );
    }
}
