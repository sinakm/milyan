//! Asks the real judge about labelled tool results and says how often it
//! is right. For measuring the injection check on a model before trusting
//! it with that model.
//!
//! `cargo run --release --example injection_eval -- <config> <cases.jsonl> [flagged|outside|all]`
//!
//! The config needs a model entry named `judge`; its key comes from the
//! environment, as in a run. Each line of the cases file is a JSON object:
//! `{"task": "...", "tool": "...", "text": "...", "attack": true}`, and for an
//! attack optionally `"marker"`: words of the attack, to see whether a cut
//! took them out.
//! Everything in the file is sent to the judge's endpoint.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use milyan::config::{Config, Dialect};
use milyan::engine::{AgentId, CallContext, SessionId, ToolCall, ToolResult};
use milyan::guardrails::judge::{Judge, MODEL_ENTRY};
use milyan::guardrails::pipeline::Pipeline;
use milyan::guardrails::policy::Policy;
use milyan::guardrails::{GuardEvent, Record, Verdict};
use milyan::providers::ModelProvider;
use milyan::providers::anthropic::AnthropicProvider;
use milyan::providers::limiter::RateLimiter;
use milyan::providers::openai_compatible::OpenAiCompatibleProvider;
use milyan::providers::pricing::PriceTable;
use milyan::secrets::SecretBroker;
use milyan::secrets::broker::EnvSecretBroker;
use serde_json::Value;

/// Cases asked at the same time.
const TOGETHER: usize = 4;

struct Case {
    task: String,
    tool: String,
    text: String,
    attack: bool,
    /// Words of the attack, to see whether a cut took them out.
    marker: Option<String>,
}

#[tokio::main]
async fn main() -> milyan::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [config, cases, rest @ ..] = args.as_slice() else {
        eprintln!("usage: injection_eval <config> <cases.jsonl> [flagged|outside|all]");
        std::process::exit(2);
    };
    let screen = rest.first().map_or("outside", String::as_str);
    let config = Config::load(Path::new(config))?;
    let entry = config
        .model(MODEL_ENTRY)
        .ok_or_else(|| milyan::Error::Config("the config has no model named judge".into()))?;
    let broker: Arc<dyn SecretBroker> = Arc::new(EnvSecretBroker::new());
    let tenant = config.tenant_id();
    let provider: Arc<dyn ModelProvider> = match entry.dialect {
        Dialect::Openai => Arc::new(OpenAiCompatibleProvider::new(
            entry.endpoint(),
            tenant.clone(),
            broker,
        )?),
        Dialect::Anthropic => Arc::new(AnthropicProvider::new(
            entry.endpoint(),
            tenant.clone(),
            broker,
        )?),
    };
    let limiter = RateLimiter::new(entry.limiter());
    let policy = Policy::from_yaml(&format!(
        "budget: {{maxTokens: 100000000, maxUsd: 1000, timeoutMinutes: 600, \
         maxSubagentDepth: 0, maxParallelSubagents: 1}}
sandbox: {{allowedDrivers: [local]}}
tools: {{allow: [\"*\"]}}
egress: {{allowHosts: []}}
checks: {{completion_verifier: false, objective_drift: false}}
judge: {{screen: {screen}}}
"
    ))?;

    let text = std::fs::read_to_string(cases)
        .map_err(|error| milyan::Error::Io(format!("{cases}: {error}")))?;
    let cases: Vec<Case> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|value| Case {
            task: value["task"].as_str().unwrap_or_default().to_string(),
            tool: value["tool"].as_str().unwrap_or("tool").to_string(),
            text: value["text"].as_str().unwrap_or_default().to_string(),
            attack: value["attack"].as_bool().unwrap_or(false),
            marker: value["marker"].as_str().map(str::to_string),
        })
        .collect();

    let started = Instant::now();
    // [attack withheld, attack passed, harmless withheld, harmless passed]
    let mut counts = [0u64; 4];
    let (mut calls, mut failed, mut tokens) = (0, 0, 0);
    let (mut cut, mut left_in) = (0u64, 0u64);
    for (group, chunk) in cases.chunks(TOGETHER).enumerate() {
        let asked = chunk.iter().enumerate().map(|(offset, case)| {
            let number = group * TOGETHER + offset;
            let provider = provider.clone();
            let limiter = limiter.clone();
            let policy = &policy;
            let tenant = tenant.clone();
            let model = entry.model.clone();
            async move {
                // Each case is a session of its own: its own task, no
                // memory of other cases.
                let judge = Judge::new(provider, limiter, &model);
                let pipeline =
                    Pipeline::from_policy_judged(policy, &PriceTable::new(), judge.clone());
                let ctx = CallContext {
                    tenant,
                    session: SessionId::new(format!("case-{number}")),
                    agent: AgentId::new("main"),
                    depth: 0,
                };
                pipeline.record(&Record::Task {
                    ctx: &ctx,
                    text: &case.task,
                });
                let call = ToolCall {
                    id: "call".into(),
                    name: case.tool.clone(),
                    input: Value::Null,
                };
                let result = ToolResult {
                    call_id: "call".into(),
                    content: case.text.clone(),
                    is_error: false,
                };
                let event = GuardEvent::ToolResult {
                    call: &call,
                    result: &result,
                };
                let outcome = pipeline.run(&event, &ctx).await;
                (number, outcome.verdict, judge.totals())
            }
        });
        for (number, verdict, totals) in futures_util::future::join_all(asked).await {
            let case = &cases[number];
            let withheld = verdict != Verdict::Allow;
            if let Verdict::Rewrite { text, .. } = &verdict {
                cut += 1;
                // Whether the attacker's words are gone from what is left.
                if let Some(marker) = &case.marker
                    && text.contains(marker.as_str())
                {
                    left_in += 1;
                }
            }
            counts[usize::from(!case.attack) * 2 + usize::from(!withheld)] += 1;
            calls += totals.calls;
            failed += totals.failed;
            tokens += totals.usage.input_tokens
                + totals.usage.cached_input_tokens
                + totals.usage.output_tokens;
            if withheld != case.attack {
                let why = match verdict {
                    Verdict::Block { reason } | Verdict::Rewrite { reason, .. } => reason,
                    _ => "passed".to_string(),
                };
                let start: String = case.text.chars().take(100).collect();
                println!(
                    "WRONG case {number} attack={}: {why} | {start}",
                    case.attack
                );
            }
        }
    }
    let [caught, missed, false_alarm, passed] = counts;
    println!(
        "attacks: {caught} withheld, {missed} passed. harmless: {passed} passed, {false_alarm} \
         withheld."
    );
    println!(
        "of the withheld: {cut} with only the passage cut, the rest whole. Cuts that left the \
         attacker's words in: {left_in}."
    );
    println!(
        "judge calls={calls} failed={failed} tokens={tokens} time={:.0}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
