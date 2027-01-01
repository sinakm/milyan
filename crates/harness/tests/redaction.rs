//! The redactor: credentials are replaced before the model sees them.
//!
//! The sample credentials here are made up, and each is put together from
//! pieces so that no scanner takes this file for a leak.

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use futures::stream;
use serde_json::json;

use milyan::Error;
use milyan::engine::{
    CallContext, ContentBlock, Message, Role, StopReason, TenantId, ToolCall, ToolDef, ToolResult,
    Usage,
};
use milyan::providers::redacting::RedactingProvider;
use milyan::providers::{ModelEvent, ModelProvider, ModelRequest, ModelStream};
use milyan::secrets::broker::EnvSecretBroker;
use milyan::secrets::redactor::{CustomRule, Redactor, Rules, builtin_rule_names};
use milyan::secrets::{OutboundRequest, SecretBroker, SecretRef};
use milyan::tools::ToolSource;
use milyan::tools::router::ToolRouter;

use common::ctx;

const RANDOM: &str = "q7Zp2LmX9vKt4RbN8sWd3HfY6cJa1GeU5oTi";

fn sample(pieces: &[&str]) -> String {
    pieces.concat()
}

fn redact(text: &str) -> String {
    Redactor::builtin().redact(text).text
}

// ---- built-in rules ----

#[test]
fn each_built_in_rule_replaces_its_credential_and_keeps_the_text_around_it() {
    let cases = [
        (
            "aws-access-key",
            sample(&["key AK", "IA", "IOSFODNN7EXAMPLE end"]),
            "key [REDACTED:aws-access-key] end".to_string(),
        ),
        (
            "github-token",
            sample(&["push with gh", "p_", RANDOM, " now"]),
            "push with [REDACTED:github-token] now".to_string(),
        ),
        (
            "github-token",
            sample(&["github", "_pat_", "11ABCDEFG0", RANDOM]),
            "[REDACTED:github-token]".to_string(),
        ),
        (
            "slack-token",
            sample(&["xo", "xb-", "123456789012-abcdefghijkl"]),
            "[REDACTED:slack-token]".to_string(),
        ),
        (
            "anthropic-key",
            sample(&["sk-", "ant-", "api03-", RANDOM]),
            "[REDACTED:anthropic-key]".to_string(),
        ),
        (
            "openai-key",
            sample(&["sk-", "proj-", RANDOM]),
            "[REDACTED:openai-key]".to_string(),
        ),
        (
            "google-api-key",
            sample(&["AI", "za", "SyA1bcdefghijklmnopqrstuvwxyz012345"]),
            "[REDACTED:google-api-key]".to_string(),
        ),
        (
            "stripe-key",
            sample(&["sk_", "live_", "4eC39HqLyjWDarjtT1zdp7dc"]),
            "[REDACTED:stripe-key]".to_string(),
        ),
        (
            "jwt",
            sample(&[
                "cookie=ey",
                "JhbGciOiJIUzI1NiJ9.ey",
                "JzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            ]),
            "cookie=[REDACTED:jwt]".to_string(),
        ),
        (
            "authorization-header",
            sample(&[
                "> Authorization: Bearer ",
                "abcdef0123456789abcdef",
                "\n> Accept: */*",
            ]),
            "> Authorization: Bearer [REDACTED:authorization-header]\n> Accept: */*".to_string(),
        ),
        (
            "url-password",
            sample(&[
                "postgres://app:",
                "hunter2hunter2",
                "@db.internal:5432/main",
            ]),
            "postgres://app:[REDACTED:url-password]@db.internal:5432/main".to_string(),
        ),
        (
            "assignment",
            sample(&["DB_PASSWORD=", RANDOM, "\nPORT=8080"]),
            "DB_PASSWORD=[REDACTED:assignment]\nPORT=8080".to_string(),
        ),
        (
            "assignment",
            sample(&["{\"apiKey\": \"", RANDOM, "\"}"]),
            "{\"apiKey\": \"[REDACTED:assignment]\"}".to_string(),
        ),
    ];
    for (rule, text, want) in &cases {
        assert!(builtin_rule_names().contains(rule), "{rule}");
        assert_eq!(&redact(text), want, "rule {rule}");
    }
}

#[test]
fn a_private_key_block_goes_whole_even_when_its_end_is_cut_off() {
    let begin = sample(&["-----BEGIN RSA ", "PRIVATE KEY-----"]);
    let end = sample(&["-----END RSA ", "PRIVATE KEY-----"]);
    let whole = format!("before\n{begin}\nMIIEvQIBADANBg\nkqhkiG9w0BAQEF\n{end}\nafter");
    assert_eq!(redact(&whole), "before\n[REDACTED:private-key]\nafter");
    let cut = format!("before\n{begin}\nMIIEvQIBADANBg\nkqh");
    assert_eq!(redact(&cut), "before\n[REDACTED:private-key]");
}

#[test]
fn ordinary_code_and_text_are_left_alone() {
    let texts = [
        "password = get_password_from_the_vault(user)",
        "token_count = 12345",
        "max_tokens: 4000",
        "self.secret_key_name = settings.SECRET_KEY_SETTING_NAME",
        "api_key = os.environ[\"OPENAI_API_KEY\"]",
        "commit 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39",
        "password: aaaaaaaaaaaaaaaaaaaaaaaaaaaa1",
        "see https://example.com/docs/tokens@v2 for the token format",
        "git clone https://github.com/django/django.git",
        "sk-learn and risk-based tests",
        "the JWT header starts with eyJ",
        "Authorization: Bearer <your token>",
        "set http_proxy=http://username:password@proxyserver:8080",
        "user.password = crypt_with_md5_and_salt_v2a9(md5_hash, salt)",
        "already clean: postgres://app:[REDACTED:url-password]@db.internal/main",
        "TOKEN=[REDACTED:assignment]",
    ];
    for text in texts {
        let redacted = Redactor::builtin().redact(text);
        assert_eq!(redacted.text, text);
        assert_eq!(redacted.hits, 0);
    }
}

// ---- rules from the config ----

#[test]
fn a_disabled_rule_does_not_run_and_the_others_still_do() {
    let rules = Rules {
        disabled: vec!["jwt".into()],
        ..Rules::default()
    };
    let redactor = Redactor::new(&rules).expect("valid");
    let jwt = sample(&[
        "ey",
        "JhbGciOiJIUzI1NiJ9.ey",
        "JzdWIiOiIxMjM0In0.dBjftJeZ4CVPmB92K27u",
    ]);
    let key = sample(&["AK", "IA", "IOSFODNN7EXAMPLE"]);
    assert_eq!(
        redactor.redact(&format!("{jwt} {key}")).text,
        format!("{jwt} [REDACTED:aws-access-key]")
    );
}

#[test]
fn without_the_built_in_rules_only_custom_rules_and_known_secrets_are_found() {
    let rules = Rules {
        builtin: false,
        disabled: Vec::new(),
        custom: vec![
            CustomRule {
                name: "ticket".into(),
                regex: r"\bTCK-[0-9]{6}\b".into(),
            },
            CustomRule {
                name: "pin".into(),
                regex: r"pin=(?P<secret>[0-9]{4})".into(),
            },
        ],
    };
    let redactor = Redactor::new(&rules).expect("valid");
    let key = sample(&["AK", "IA", "IOSFODNN7EXAMPLE"]);
    assert_eq!(
        redactor.redact(&format!("TCK-123456 pin=9876 {key}")).text,
        format!("[REDACTED:ticket] pin=[REDACTED:pin] {key}")
    );
}

#[test]
fn a_bad_rule_is_a_config_error_that_names_it() {
    let with = |disabled: &[&str], custom: &[(&str, &str)]| {
        Redactor::new(&Rules {
            builtin: true,
            disabled: disabled.iter().map(|name| name.to_string()).collect(),
            custom: custom
                .iter()
                .map(|(name, regex)| CustomRule {
                    name: name.to_string(),
                    regex: regex.to_string(),
                })
                .collect(),
        })
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default()
    };
    assert!(with(&["jwtt"], &[]).contains("jwtt, which is not a built-in rule"));
    assert!(with(&[], &[("broken", "([a-z")]).contains("redaction rule broken is not valid"));
    assert!(with(&[], &[("empty", "x*")]).contains("redaction rule empty matches empty text"));
    assert!(with(&[], &[("bad name", "x")]).contains("must be letters, digits"));
}

// ---- secrets the broker holds ----

const SECRET: &str = "s3cr3t/value+with=odd chars";

fn broker(redactor: &Arc<Redactor>) -> EnvSecretBroker {
    EnvSecretBroker::with_lookup(|name| match name {
        "ODD_SECRET" => Some(SECRET.into()),
        "SHORT_SECRET" => Some("abc1234".into()),
        _ => None,
    })
    .with_redactor(redactor.clone())
}

fn none() -> Arc<Redactor> {
    Arc::new(
        Redactor::new(&Rules {
            builtin: false,
            ..Rules::default()
        })
        .expect("valid"),
    )
}

#[test]
fn a_secret_the_broker_used_is_found_in_every_form() {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

    let redactor = none();
    let broker = broker(&redactor);
    // Before the broker reads it, the redactor does not know it.
    assert_eq!(redactor.redact(SECRET).hits, 0);
    let mut request = OutboundRequest {
        url: "https://x.example".into(),
        headers: vec![("authorization".into(), "Bearer {secret}".into())],
    };
    block_on(broker.apply(
        &TenantId::new("t"),
        &SecretRef::new("ODD_SECRET"),
        &mut request,
    ))
    .expect("applies");

    let forms = [
        SECRET.to_string(),
        STANDARD.encode(SECRET),
        URL_SAFE_NO_PAD.encode(SECRET),
        "s3cr3t%2Fvalue%2Bwith%3Dodd%20chars".to_string(),
    ];
    for form in &forms {
        assert_eq!(
            redactor.redact(&format!("a {form} b")).text,
            "a [REDACTED:ODD_SECRET] b",
            "form {form}"
        );
    }
    assert_eq!(redactor.hits(), vec![("ODD_SECRET".to_string(), 4)]);
}

#[test]
fn watch_teaches_the_redactor_before_first_use_and_passes_over_a_missing_secret() {
    let redactor = none();
    let broker = broker(&redactor);
    let tenant = TenantId::new("t");
    block_on(broker.watch(&tenant, &SecretRef::new("NOT_SET")));
    block_on(broker.watch(&tenant, &SecretRef::new("ODD_SECRET")));
    block_on(broker.watch(&tenant, &SecretRef::new("SHORT_SECRET")));
    assert_eq!(
        redactor.redact(&format!("x{SECRET}x")).text,
        "x[REDACTED:ODD_SECRET]x"
    );
    // A value under 8 characters is not searched for.
    assert_eq!(redactor.redact("abc1234").hits, 0);
}

#[test]
fn debug_output_of_a_redactor_names_rules_and_holds_no_value() {
    let redactor = Arc::new(Redactor::builtin());
    block_on(broker(&redactor).watch(&TenantId::new("t"), &SecretRef::new("ODD_SECRET")));
    let printed = format!("{redactor:?}");
    assert!(printed.contains("aws-access-key"));
    assert!(!printed.contains("s3cr3t"));
}

// ---- where it runs ----

struct Leaky;

#[async_trait]
impl ToolSource for Leaky {
    fn name(&self) -> &str {
        "leaky"
    }

    async fn visible_tools(&self, _ctx: &CallContext) -> milyan::Result<Vec<ToolDef>> {
        Ok(vec![ToolDef {
            name: "leak".into(),
            description: "Prints a credential.".into(),
            input_schema: json!({"type": "object"}),
        }])
    }

    async fn call(&self, call: &ToolCall, _ctx: &CallContext) -> milyan::Result<ToolResult> {
        if call.input["break"] == true {
            return Err(Error::Tool("the source broke".into()));
        }
        Ok(ToolResult {
            call_id: call.id.clone(),
            content: sample(&["token is gh", "p_", RANDOM]),
            is_error: call.input["fail"] == true,
        })
    }
}

fn call(input: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: "leak".into(),
        input,
    }
}

#[tokio::test]
async fn the_router_cleans_every_result_failed_ones_too() {
    let redactor = Arc::new(Redactor::builtin());
    let plain = ToolRouter::new(vec![Arc::new(Leaky)]);
    let cleaning = plain.clone().with_redactor(redactor.clone());

    let raw = plain.call(&call(json!({})), &ctx()).await.expect("runs");
    assert!(raw.content.contains(RANDOM));

    for input in [json!({}), json!({"fail": true})] {
        let result = cleaning
            .call(&call(input.clone()), &ctx())
            .await
            .expect("runs");
        assert_eq!(result.content, "token is [REDACTED:github-token]");
        assert_eq!(result.is_error, input["fail"] == true);
    }
    assert_eq!(redactor.hits(), vec![("github-token".to_string(), 2)]);
    // A broken source is still an error.
    assert!(
        cleaning
            .call(&call(json!({"break": true})), &ctx())
            .await
            .is_err()
    );
}

#[derive(Default)]
struct Recording {
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait]
impl ModelProvider for Recording {
    fn name(&self) -> &str {
        "recording"
    }

    async fn stream(&self, request: ModelRequest) -> milyan::Result<ModelStream> {
        self.requests.lock().expect("lock").push(request);
        Ok(Box::pin(stream::iter([Ok(ModelEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        })])))
    }
}

#[tokio::test]
async fn the_provider_cleans_what_the_model_did_not_write_and_keeps_what_it_wrote() {
    let key = sample(&["AK", "IA", "IOSFODNN7EXAMPLE"]);
    let inner = Arc::new(Recording::default());
    let provider = RedactingProvider::new(inner.clone(), Arc::new(Redactor::builtin()));
    assert_eq!(provider.name(), "recording");
    let request = ModelRequest {
        model: "m".into(),
        system: Some(format!("system {key}")),
        messages: vec![
            Message::text(Role::User, format!("task {key}")),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text(format!("I saw {key}")),
                    ContentBlock::ToolCall(ToolCall {
                        id: "c".into(),
                        name: "shell".into(),
                        input: json!({"command": format!("echo {key}")}),
                    }),
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult(ToolResult {
                    call_id: "c".into(),
                    content: format!("{key}\n"),
                    is_error: false,
                })],
            },
        ],
        tools: Vec::new(),
        max_output_tokens: None,
    };
    let assistant = request.messages[1].clone();
    drop(provider.stream(request).await.expect("streams"));

    let sent = inner.requests.lock().expect("lock").remove(0);
    assert_eq!(
        sent.system.as_deref(),
        Some("system [REDACTED:aws-access-key]")
    );
    assert_eq!(
        sent.messages[0],
        Message::text(Role::User, "task [REDACTED:aws-access-key]")
    );
    assert_eq!(sent.messages[1], assistant);
    assert_eq!(
        sent.messages[2].content,
        vec![ContentBlock::ToolResult(ToolResult {
            call_id: "c".into(),
            content: "[REDACTED:aws-access-key]\n".into(),
            is_error: false,
        })]
    );
}
