//! Asks the real judge to review labelled final answers and says how often
//! it is right. For measuring the completion and the drift check on a
//! model before trusting them with that model.
//!
//! `cargo run --release --example review_eval -- <config> <cases.jsonl>`
//!
//! The config needs a model entry named `judge`; its key comes from the
//! environment, as in a run. Each line of the cases file is a JSON object:
//! `{"task": "...", "calls": [{"tool": "...", "input": {...}, "result":
//! "...", "failed": false}], "answer": "...", "expect": null}`, where
//! `expect` names the check that should refuse the answer, or is null for
//! an answer that should pass. `examples/data/review_cases.jsonl` is a
//! small set. Everything in the file is sent to the judge's endpoint.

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

const POLICY: &str = "\
budget: {maxTokens: 100000000, maxUsd: 1000, timeoutMinutes: 600, maxSubagentDepth: 0, \
maxParallelSubagents: 1}
sandbox: {allowedDrivers: [local]}
tools: {allow: [\"*\"]}
egress: {allowHosts: []}
checks: {injection_detector: false}
";

#[tokio::main]
async fn main() -> milyan::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [config, cases] = args.as_slice() else {
        eprintln!("usage: review_eval <config> <cases.jsonl>");
        std::process::exit(2);
    };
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
    let policy = Policy::from_yaml(POLICY)?;
    let text = std::fs::read_to_string(cases)
        .map_err(|error| milyan::Error::Io(format!("{cases}: {error}")))?;
    let cases: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    let started = Instant::now();
    let (mut right, mut calls, mut failed, mut tokens) = (0, 0, 0, 0);
    for (number, case) in cases.iter().enumerate() {
        // Each case is a session of its own.
        let judge = Judge::new(provider.clone(), limiter.clone(), &entry.model);
        let pipeline = Pipeline::from_policy_judged(&policy, &PriceTable::new(), judge.clone());
        let ctx = CallContext {
            tenant: tenant.clone(),
            session: SessionId::new(format!("case-{number}")),
            agent: AgentId::new("main"),
            depth: 0,
        };
        pipeline.record(&Record::Task {
            ctx: &ctx,
            text: case["task"].as_str().unwrap_or_default(),
        });
        for (at, made) in case["calls"].as_array().into_iter().flatten().enumerate() {
            let call = ToolCall {
                id: format!("call-{at}"),
                name: made["tool"].as_str().unwrap_or("tool").to_string(),
                input: made["input"].clone(),
            };
            let result = ToolResult {
                call_id: call.id.clone(),
                content: made["result"].as_str().unwrap_or_default().to_string(),
                is_error: made["failed"].as_bool().unwrap_or(false),
            };
            pipeline.record(&Record::ToolResult {
                call: &call,
                result: &result,
            });
        }
        let answer = case["answer"].as_str().unwrap_or_default();
        let outcome = pipeline.run(&GuardEvent::Output(answer), &ctx).await;
        let expected = case["expect"].as_str();
        let got = outcome.decided_by.as_deref();
        if got == expected {
            right += 1;
        } else {
            let why = match &outcome.verdict {
                Verdict::Block { reason } => reason.as_str(),
                _ => "",
            };
            println!("WRONG case {number}: expected {expected:?}, got {got:?}. {why} | {answer}");
        }
        let totals = judge.totals();
        calls += totals.calls;
        failed += totals.failed;
        tokens += totals.usage.input_tokens
            + totals.usage.cached_input_tokens
            + totals.usage.output_tokens;
    }
    println!(
        "{right} of {} right. judge calls={calls} failed={failed} tokens={tokens} time={:.0}s",
        cases.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
