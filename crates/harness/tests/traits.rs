//! Proves each trait can be implemented and used as `Box<dyn Trait>`.
//!
//! The fakes below are the smallest possible implementations. They exist only
//! in tests; real stubs arrive in the next build step.

use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use futures::stream;
use serde_json::json;

use milyan::Result;
use milyan::context::{ContextStore, TokenBudget};
use milyan::engine::{
    AgentId, CallContext, Message, Role, SessionId, StopReason, TenantId, ToolCall, ToolDef,
    ToolResult, Usage,
};
use milyan::guardrails::{GuardEvent, Guardrail, HookPoint, Verdict};
use milyan::providers::{ModelEvent, ModelProvider, ModelRequest, ModelStream};
use milyan::sandbox::{
    ExecOutput, ExecRequest, ResourceStats, Sandbox, SandboxDriver, SandboxSpec,
};
use milyan::secrets::{OutboundRequest, SecretBroker, SecretRef};
use milyan::telemetry::{AttrValue, SpanId, SpanKind, Telemetry};
use milyan::tools::ToolSource;

fn ctx() -> CallContext {
    CallContext {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        agent: AgentId::new("main"),
        depth: 0,
    }
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![],
        max_output_tokens: None,
    }
}

struct FakeProvider;

#[async_trait]
impl ModelProvider for FakeProvider {
    fn name(&self) -> &str {
        "fake"
    }

    async fn stream(&self, _request: ModelRequest) -> Result<ModelStream> {
        let events = vec![
            Ok(ModelEvent::TextDelta("hel".into())),
            Ok(ModelEvent::TextDelta("lo".into())),
            Ok(ModelEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 3,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 2,
                },
            }),
        ];
        Ok(stream::iter(events).boxed())
    }
}

#[test]
fn model_provider_streams_through_dyn() {
    let provider: Box<dyn ModelProvider> = Box::new(FakeProvider);
    let events: Vec<_> = block_on(async {
        let stream = provider.stream(request()).await.expect("stream opens");
        stream.collect().await
    });
    let mut text = String::new();
    for event in &events {
        if let Ok(ModelEvent::TextDelta(piece)) = event {
            text.push_str(piece);
        }
    }
    assert_eq!(text, "hello");
    assert!(matches!(
        events.last(),
        Some(Ok(ModelEvent::Done {
            stop_reason: StopReason::EndTurn,
            ..
        }))
    ));
}

struct EchoTools;

#[async_trait]
impl ToolSource for EchoTools {
    fn name(&self) -> &str {
        "echo"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> Result<Vec<ToolDef>> {
        Ok(vec![ToolDef {
            name: "echo".into(),
            description: "Returns its input.".into(),
            input_schema: json!({"type": "object"}),
        }])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> Result<ToolResult> {
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: call.input.to_string(),
            is_error: false,
        })
    }
}

#[test]
fn tool_source_lists_and_calls_through_dyn() {
    let source: Box<dyn ToolSource> = Box::new(EchoTools);
    let call = ToolCall {
        id: "call-1".into(),
        name: "echo".into(),
        input: json!({"path": "a.rs"}),
    };
    let (tools, result) = block_on(async {
        (
            source.visible_tools(&ctx()).await.expect("lists"),
            source.call(&call, &ctx()).await.expect("calls"),
        )
    });
    assert_eq!(tools.len(), 1);
    assert_eq!(result.call_id, "call-1");
    assert_eq!(result.content, r#"{"path":"a.rs"}"#);
}

struct FakeSandbox;

#[async_trait]
impl Sandbox for FakeSandbox {
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        Ok(ExecOutput {
            exit_code: 0,
            stdout: request.argv.join(" "),
            stderr: String::new(),
        })
    }

    async fn read_file(&self, _path: &Path) -> Result<Vec<u8>> {
        Ok(b"contents".to_vec())
    }

    async fn write_file(&self, _path: &Path, _contents: &[u8]) -> Result<()> {
        Ok(())
    }

    async fn stop_commands(&self) -> Result<()> {
        Ok(())
    }

    async fn stats(&self) -> Result<ResourceStats> {
        Ok(ResourceStats::default())
    }

    async fn destroy(&self) -> Result<()> {
        Ok(())
    }
}

struct FakeDriver;

#[async_trait]
impl SandboxDriver for FakeDriver {
    async fn create(&self, _spec: &SandboxSpec) -> Result<Box<dyn Sandbox>> {
        Ok(Box::new(FakeSandbox))
    }
}

#[test]
fn sandbox_driver_creates_a_usable_sandbox() {
    let driver: Box<dyn SandboxDriver> = Box::new(FakeDriver);
    let spec = SandboxSpec {
        tenant: TenantId::new("tenant-a"),
        session: SessionId::new("session-1"),
        image: "scratch".into(),
    };
    let output = block_on(async {
        let sandbox = driver.create(&spec).await.expect("creates");
        let output = sandbox
            .exec(ExecRequest {
                argv: vec!["echo".into(), "hi".into()],
                cwd: None,
                env: vec![],
                timeout: None,
            })
            .await
            .expect("runs");
        sandbox.destroy().await.expect("destroys");
        output
    });
    assert_eq!(output.exit_code, 0);
    assert_eq!(output.stdout, "echo hi");
}

/// Blocks any tool call named `rm`.
struct NoRm;

#[async_trait]
impl Guardrail for NoRm {
    fn name(&self) -> &str {
        "no_rm"
    }

    fn hook(&self) -> HookPoint {
        HookPoint::ToolCall
    }

    async fn check(&self, event: &GuardEvent<'_>, _ctx: &CallContext) -> Verdict {
        match event {
            GuardEvent::ToolCall(call) if call.name == "rm" => Verdict::Block {
                reason: "rm is not allowed".into(),
            },
            _ => Verdict::Allow,
        }
    }
}

#[test]
fn guardrail_blocks_and_allows_through_dyn() {
    let checks: Vec<Box<dyn Guardrail>> = vec![Box::new(NoRm)];
    let rm = ToolCall {
        id: "1".into(),
        name: "rm".into(),
        input: json!({}),
    };
    let ls = ToolCall {
        id: "2".into(),
        name: "ls".into(),
        input: json!({}),
    };
    let (blocked, allowed) = block_on(async {
        (
            checks[0].check(&GuardEvent::ToolCall(&rm), &ctx()).await,
            checks[0].check(&GuardEvent::ToolCall(&ls), &ctx()).await,
        )
    });
    assert_eq!(
        blocked,
        Verdict::Block {
            reason: "rm is not allowed".into()
        }
    );
    assert_eq!(allowed, Verdict::Allow);
}

#[test]
fn guard_event_reports_its_hook_point() {
    let request = request();
    assert_eq!(GuardEvent::Input("x").hook(), HookPoint::Input);
    assert_eq!(GuardEvent::ModelCall(&request).hook(), HookPoint::ModelCall);
    assert_eq!(GuardEvent::Output("x").hook(), HookPoint::Output);
}

#[derive(Default)]
struct MemoryContext {
    messages: Mutex<Vec<Message>>,
}

#[async_trait]
impl ContextStore for MemoryContext {
    async fn append(&self, _agent: &AgentId, message: Message) -> Result<()> {
        self.messages.lock().expect("lock").push(message);
        Ok(())
    }

    async fn build(&self, _agent: &AgentId, _budget: TokenBudget) -> Result<Vec<Message>> {
        Ok(self.messages.lock().expect("lock").clone())
    }

    async fn replace(&self, _agent: &AgentId, messages: Vec<Message>) -> Result<()> {
        *self.messages.lock().expect("lock") = messages;
        Ok(())
    }
}

#[test]
fn context_store_returns_what_was_appended() {
    let store: Box<dyn ContextStore> = Box::new(MemoryContext::default());
    let agent = AgentId::new("main");
    let built = block_on(async {
        store
            .append(&agent, Message::text(Role::User, "fix the bug"))
            .await
            .expect("appends");
        store
            .build(
                &agent,
                TokenBudget {
                    max_input_tokens: 1000,
                },
            )
            .await
            .expect("builds")
    });
    assert_eq!(built, vec![Message::text(Role::User, "fix the bug")]);
}

struct FakeBroker;

#[async_trait]
impl SecretBroker for FakeBroker {
    async fn apply(
        &self,
        _tenant: &TenantId,
        secret: &SecretRef,
        request: &mut OutboundRequest,
    ) -> Result<()> {
        request.headers.push((
            "authorization".into(),
            format!("Bearer value-of-{}", secret.name()),
        ));
        Ok(())
    }

    async fn apply_env(
        &self,
        _tenant: &TenantId,
        secret: &SecretRef,
        variable: &str,
        process: &mut tokio::process::Command,
    ) -> Result<()> {
        process.env(variable, format!("value-of-{}", secret.name()));
        Ok(())
    }
}

#[test]
fn secret_broker_adds_a_header_and_debug_hides_its_value() {
    let broker: Box<dyn SecretBroker> = Box::new(FakeBroker);
    let mut request = OutboundRequest {
        url: "https://gateway.example/v1".into(),
        headers: vec![],
    };
    block_on(broker.apply(
        &TenantId::new("tenant-a"),
        &SecretRef::new("MAIN_MODEL_KEY"),
        &mut request,
    ))
    .expect("applies");
    assert_eq!(request.headers.len(), 1);

    let debug = format!("{request:?}");
    assert!(debug.contains("authorization"));
    assert!(!debug.contains("value-of-MAIN_MODEL_KEY"));
}

#[derive(Default)]
struct CountingTelemetry {
    open: Mutex<Vec<SpanId>>,
}

impl Telemetry for CountingTelemetry {
    fn start_span(&self, _kind: SpanKind, _name: &str, _parent: Option<SpanId>) -> SpanId {
        let mut open = self.open.lock().expect("lock");
        let id = SpanId(open.len() as u64 + 1);
        open.push(id);
        id
    }

    fn set_attribute(&self, _span: SpanId, _key: &'static str, _value: AttrValue) {}

    fn end_span(&self, span: SpanId) {
        self.open.lock().expect("lock").retain(|id| *id != span);
    }
}

#[test]
fn telemetry_opens_nested_spans_through_dyn() {
    let counting = CountingTelemetry::default();
    {
        let telemetry: &dyn Telemetry = &counting;
        let turn = telemetry.start_span(SpanKind::Turn, "turn", None);
        let call = telemetry.start_span(SpanKind::ModelCall, "model", Some(turn));
        telemetry.set_attribute(call, "input_tokens", AttrValue::Int(3));
        assert_ne!(turn, call);
        telemetry.end_span(call);
        telemetry.end_span(turn);
    }
    assert!(counting.open.lock().expect("lock").is_empty());
}

#[test]
fn ids_of_different_kinds_print_their_raw_value() {
    assert_eq!(SessionId::new("s-1").to_string(), "s-1");
    assert_eq!(TenantId::new("t-1").as_str(), "t-1");
}

#[test]
fn usage_adds_field_by_field() {
    let mut total = Usage {
        input_tokens: 10,
        cached_input_tokens: 5,
        cache_write_input_tokens: 0,
        output_tokens: 2,
    };
    total.add(Usage {
        input_tokens: 1,
        cached_input_tokens: 2,
        cache_write_input_tokens: 0,
        output_tokens: 3,
    });
    assert_eq!(
        total,
        Usage {
            input_tokens: 11,
            cached_input_tokens: 7,
            cache_write_input_tokens: 0,
            output_tokens: 5,
        }
    );
}
