//! Circuit breakers: stop calling a service that keeps failing.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::engine::CallContext;
use crate::guardrails::{GuardEvent, Guardrail, HookPoint, Record, Verdict};
use crate::mcp::NAME_SEPARATOR;

/// Name used in policy files and telemetry.
pub const NAME: &str = "circuit_breaker";

/// How many calls to one service may fail in a row before calls to it are
/// paused.
pub const FAILURES_BEFORE_PAUSE: u32 = 5;

/// How long calls to a service are paused.
pub const PAUSE: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct Service {
    /// Failed calls in a row.
    failures: u32,
    /// Set while calls are paused.
    paused_until: Option<Instant>,
}

/// The service a tool belongs to: the upstream part of `upstream__tool`.
/// The agent's own tools belong to none.
fn service(tool: &str) -> Option<&str> {
    tool.split_once(NAME_SEPARATOR).map(|(service, _)| service)
}

/// After several failed calls in a row to one service, refuses calls to it
/// for a while, so the agent stops spending steps on a service that is
/// down. When the pause is over one call goes through; if it fails, the
/// pause starts again.
///
/// A service is an MCP upstream. Any failed call counts, whatever the
/// reason: the check cannot tell a server that is down from a tool that
/// says no. A successful call starts the count again. The agent's own
/// tools are not watched: a shell command that fails is ordinary work.
///
/// Kind: deterministic.
#[derive(Debug, Default)]
pub struct CircuitBreaker {
    services: Mutex<HashMap<String, Service>>,
}

#[async_trait]
impl Guardrail for CircuitBreaker {
    fn name(&self) -> &str {
        NAME
    }

    fn hook(&self) -> HookPoint {
        HookPoint::ToolCall
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        let GuardEvent::ToolCall(call) = event else {
            return Verdict::Allow;
        };
        let Some(name) = service(&call.name) else {
            return Verdict::Allow;
        };
        let mut services = self.services.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(service) = services.get_mut(name) else {
            return Verdict::Allow;
        };
        let Some(until) = service.paused_until else {
            return Verdict::Allow;
        };
        let now = Instant::now();
        if now >= until {
            // The pause is over: this call is the test.
            service.paused_until = None;
            return Verdict::Allow;
        }
        Verdict::Block {
            reason: format!(
                "the last {} calls to the service {name} failed. Calls to it are paused for \
                 {} more seconds. Go on without it, or come back to it later.",
                service.failures,
                (until - now).as_secs().max(1)
            ),
        }
    }

    fn record(&self, record: &Record<'_>) {
        let Record::ToolResult { call, result } = record else {
            return;
        };
        let Some(name) = service(&call.name) else {
            return;
        };
        let mut services = self.services.lock().unwrap_or_else(PoisonError::into_inner);
        if !result.is_error {
            services.remove(name);
            return;
        }
        let service = services.entry(name.to_string()).or_default();
        service.failures += 1;
        if service.failures >= FAILURES_BEFORE_PAUSE {
            service.paused_until = Some(Instant::now() + PAUSE);
        }
    }
}
