//! Config loading and validation.

use std::path::{Path, PathBuf};

use milyan::Error;
use milyan::config::{Config, Dialect, McpMode};
use milyan::guardrails::policy::{Policy, SandboxDriverKind};
use milyan::mcp::client::{EnvValue, SecretHeader, Transport};
use milyan::secrets::SecretRef;

const EXAMPLE: &str = include_str!("../config.example.yaml");
const PRODUCTION: &str = include_str!("../policies/production.yaml");
const DEVELOPMENT: &str = include_str!("../policies/development.yaml");

fn config_error(yaml: &str) -> String {
    match Config::from_yaml(yaml) {
        Err(Error::Config(message)) => message,
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[test]
fn example_config_parses() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    assert_eq!(config.tenant_id().as_str(), "local");
    assert_eq!(config.policy, PathBuf::from("policies/development.yaml"));
    assert_eq!(config.models.len(), 2);
    assert_eq!(config.sandbox.driver, SandboxDriverKind::Docker);
    assert_eq!(config.mcp.mode, McpMode::Regular);
}

#[test]
fn model_entry_becomes_an_endpoint_holding_a_secret_name() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    let main = config.model("main").expect("main exists");
    assert_eq!(main.dialect, Dialect::Anthropic);
    assert_eq!(main.endpoint().api_key, SecretRef::new("MAIN_MODEL_KEY"));
    assert_eq!(main.limiter().max_in_flight, Some(4));

    let judge = config.model("judge").expect("judge exists");
    assert_eq!(judge.dialect, Dialect::Openai);
    assert_eq!(judge.limiter().requests_per_minute, None);
}

#[test]
fn upstream_entries_become_stdio_or_http_transports() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    let upstreams: Vec<_> = config
        .mcp
        .upstreams
        .iter()
        .map(|entry| entry.upstream().expect("valid"))
        .collect();
    assert_eq!(
        upstreams[0].transport,
        Transport::Stdio {
            command: "github-mcp-server".into(),
            args: vec!["stdio".into()],
            env: vec![
                (
                    "GITHUB_TOOLSETS".into(),
                    EnvValue::Plain("issues,pull_requests".into())
                ),
                (
                    "GITHUB_PERSONAL_ACCESS_TOKEN".into(),
                    EnvValue::Secret(SecretRef::new("GITHUB_TOKEN"))
                ),
            ],
        }
    );
    assert_eq!(upstreams[0].call_timeout, None);
    assert_eq!(
        upstreams[1].call_timeout,
        Some(std::time::Duration::from_secs(300))
    );
    assert_eq!(
        upstreams[1].transport,
        Transport::Http {
            url: "https://mcp.example/docs".into(),
            headers: vec![SecretHeader {
                name: "authorization".into(),
                template: "Bearer {secret}".into(),
                secret: SecretRef::new("DOCS_TOKEN"),
            }],
        }
    );
}

#[test]
fn a_wrong_upstream_entry_is_refused_with_what_is_wrong() {
    let wrong = [
        (
            "name: docs",
            "name: my__docs",
            "mcp upstream my__docs: its name may hold letters, digits, - and single _ only",
        ),
        (
            "          value: issues,pull_requests",
            "          value: issues\n          secretRef: X",
            "mcp upstream github: env GITHUB_TOOLSETS must set exactly one of value and secretRef",
        ),
        (
            "          value: Bearer {secret}",
            "          value: Bearer token",
            "mcp upstream docs: header authorization: value must hold {secret}",
        ),
        (
            "      url: https://mcp.example/docs",
            "      url: mcp.example/docs",
            "mcp upstream docs: url must start with http:// or https://",
        ),
        (
            "      url: https://mcp.example/docs",
            "      url: https://mcp.example/docs\n      args: [x]",
            "mcp upstream docs: args and env go with command, not with url",
        ),
        (
            "      args: [stdio]",
            "      args: [stdio]\n      headers: [{name: a, secretRef: B}]",
            "mcp upstream github: headers go with url, not with command",
        ),
        (
            "      args: [stdio]",
            "      args: [stdio]\n      callTimeoutSeconds: 0",
            "mcp upstream github: callTimeoutSeconds must be above 0",
        ),
        (
            "  mode: regular",
            "  mode: flowcortex",
            "mcp mode flowcortex takes one upstream, the gateway; the gateway connects to the other servers itself",
        ),
    ];
    for (from, to, message) in wrong {
        assert!(EXAMPLE.contains(from), "{from}");
        let yaml = EXAMPLE.replacen(from, to, 1);
        assert_eq!(config_error(&yaml), format!("config: {message}"));
    }
}

#[test]
fn a2a_entry_becomes_an_agent() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    let agent = config.a2a[0].agent().expect("is right");
    assert_eq!(agent.name, "reviewer");
    // `secretRef` is the bearer key.
    assert_eq!(agent.headers.len(), 1);
    assert_eq!(agent.headers[0].name, "authorization");
    assert_eq!(agent.headers[0].template, "Bearer {secret}");
    assert_eq!(agent.headers[0].secret, SecretRef::new("REVIEWER_KEY"));
    assert_eq!(agent.protocol, None);
    assert_eq!(agent.timeout, std::time::Duration::from_secs(300));
}

#[test]
fn a_wrong_a2a_entry_is_rejected_when_the_config_loads() {
    let start = EXAMPLE.find("\na2a:").expect("the section");
    let end = EXAMPLE[start + 1..]
        .find("\n\n")
        .map_or(EXAMPLE.len(), |at| start + 1 + at);
    let with = |entry: &str| format!("{}\na2a:\n{entry}{}", &EXAMPLE[..start], &EXAMPLE[end..]);
    for (entry, message) in [
        (
            "  - name: has space\n    url: https://a.example\n    description: x\n",
            "a2a agent has space: name may hold letters, digits, _ and - only",
        ),
        (
            "  - name: a\n    url: ftp://a.example\n    description: x\n",
            "a2a agent a: url must start with http:// or https://",
        ),
        (
            "  - name: a\n    url: https://a.example\n    description: x\n    protocolVersion: \"7\"\n",
            "a2a agent a: protocolVersion must be 1.0 or 0.3",
        ),
        (
            "  - name: a\n    url: https://a.example\n    description: x\n    timeoutSeconds: 0\n",
            "a2a agent a: timeoutSeconds must be above 0",
        ),
        (
            "  - name: a\n    url: https://a.example\n    description: x\n    headers:\n      - name: x-api-key\n        secretRef: K\n        value: plain\n",
            "a2a agent a: header x-api-key: value must hold {secret}",
        ),
    ] {
        assert_eq!(config_error(&with(entry)), format!("config: {message}"));
    }
    // No key at all is fine: some agents are open.
    let open = with(
        "  - name: a\n    url: http://a.example\n    description: x\n    protocolVersion: \"0.3\"\n",
    );
    let agent = Config::from_yaml(&open).expect("parses").a2a[0]
        .agent()
        .expect("is right");
    assert!(agent.headers.is_empty());
    assert_eq!(agent.protocol, Some(milyan::a2a::wire::Protocol::V03));
}

#[test]
fn every_mcp_mode_name_parses() {
    for (name, mode) in [
        ("regular", McpMode::Regular),
        ("code-mode", McpMode::CodeMode),
        ("deferred", McpMode::Deferred),
        ("flowcortex", McpMode::Flowcortex),
    ] {
        let mut yaml = EXAMPLE.replace("mode: regular", &format!("mode: {name}"));
        // The FlowCortex mode takes one upstream: drop the second.
        if mode == McpMode::Flowcortex {
            let start = yaml
                .find("    # A server over HTTP.")
                .expect("second upstream");
            let end = yaml.find("\na2a:").expect("next section");
            yaml.replace_range(start..end, "");
        }
        assert_eq!(Config::from_yaml(&yaml).expect("parses").mcp.mode, mode);
    }
}

#[test]
fn config_rejects_two_models_with_one_name() {
    let yaml = EXAMPLE.replace("name: judge", "name: main");
    assert_eq!(config_error(&yaml), "config: model name main is used twice");
}

#[test]
fn config_rejects_an_upstream_with_both_command_and_url() {
    let yaml = EXAMPLE.replace(
        "      url: https://mcp.example/docs",
        "      url: https://mcp.example/docs\n      command: docs-server",
    );
    assert_eq!(
        config_error(&yaml),
        "config: mcp upstream docs: must set exactly one of command and url"
    );
}

#[test]
fn config_rejects_an_unknown_key() {
    let yaml = EXAMPLE.replace("apiKeyRef: MAIN_MODEL_KEY", "apiKey: sk-not-a-real-key");
    let message = config_error(&yaml);
    assert!(message.contains("apiKey"), "{message}");
}

#[test]
fn a_limit_of_zero_is_refused() {
    for limit in [
        "maxInFlight: 4",
        "requestsPerMinute: 50",
        "tokensPerMinute: 400000",
    ] {
        assert!(EXAMPLE.contains(limit), "the example sets {limit}");
        let name = limit.split(':').next().expect("has a name");
        let yaml = EXAMPLE.replace(limit, &format!("{name}: 0"));
        assert_eq!(
            Config::from_yaml(&yaml).err(),
            Some(Error::Config(
                "config: model main: a limit must be above 0; leave it out for no limit".into()
            ))
        );
    }
}

#[test]
fn sandbox_options_are_read_and_not_required() {
    let plain = Config::from_yaml(EXAMPLE).expect("parses");
    assert_eq!(plain.sandbox.memory_mb, None);
    assert_eq!(plain.sandbox.cpus, None);
    assert_eq!(plain.sandbox.ca_cert_file, None);

    let yaml = EXAMPLE.replace(
        "  image: ubuntu:24.04",
        "  image: ubuntu:24.04\n  memoryMb: 2048\n  cpus: 1.5\n  caCertFile: certs/corporate-root.pem\n  toolboxDir: target/toolbox-dist",
    );
    let sandbox = Config::from_yaml(&yaml).expect("parses").sandbox;
    assert_eq!(sandbox.memory_mb, Some(2048));
    assert_eq!(sandbox.cpus, Some(1.5));
    assert_eq!(
        sandbox.ca_cert_file.as_deref(),
        Some(std::path::Path::new("certs/corporate-root.pem"))
    );
    assert_eq!(
        sandbox.toolbox_dir.as_deref(),
        Some(std::path::Path::new("target/toolbox-dist"))
    );
}

#[test]
fn config_rejects_an_unknown_dialect() {
    let yaml = EXAMPLE.replace("dialect: anthropic", "dialect: gemini");
    assert!(config_error(&yaml).starts_with("config: "));
}

#[test]
fn docker_config_is_allowed_by_production_policy() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    let policy = Policy::from_yaml(PRODUCTION).expect("parses");
    assert_eq!(config.check_against(&policy), Ok(()));
}

#[test]
fn local_sandbox_is_refused_by_production_and_allowed_by_development() {
    let yaml = EXAMPLE.replace("driver: docker", "driver: local");
    let config = Config::from_yaml(&yaml).expect("parses");
    let production = Policy::from_yaml(PRODUCTION).expect("parses");
    let development = Policy::from_yaml(DEVELOPMENT).expect("parses");
    assert_eq!(
        config.check_against(&production),
        Err(Error::Config(
            "config: sandbox driver Local is not allowed by the policy".into()
        ))
    );
    assert_eq!(config.check_against(&development), Ok(()));
}

#[test]
fn config_load_reads_the_example_file_from_disk() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.yaml");
    let config = Config::load(&path).expect("loads");
    assert_eq!(config.models[0].name, "main");
}

#[test]
fn the_code_index_is_off_unless_set() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    assert!(!config.code_index);

    let bare = EXAMPLE.replace("codeIndex: false\n", "");
    assert_ne!(bare, EXAMPLE);
    assert!(!Config::from_yaml(&bare).expect("parses").code_index);

    let on = EXAMPLE.replace("codeIndex: false", "codeIndex: true");
    assert!(Config::from_yaml(&on).expect("parses").code_index);

    let wrong = EXAMPLE.replace("codeIndex: false", "codeIndex: maybe");
    assert!(Config::from_yaml(&wrong).is_err());
}

#[test]
fn context_settings_have_defaults_and_bounds() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    assert_eq!(
        config.model("main").expect("main").context_window,
        Some(200_000)
    );
    assert_eq!(config.model("judge").expect("judge").context_window, None);
    assert_eq!(config.context.compact_at_percent, 80);
    assert!(config.context.summarise);

    // The section may be left out, or give one key.
    let bare = EXAMPLE.replace("context:\n  compactAtPercent: 80\n  summarise: true\n", "");
    assert_ne!(bare, EXAMPLE);
    assert_eq!(
        Config::from_yaml(&bare).expect("parses").context,
        config.context
    );
    let one = EXAMPLE.replace(
        "  compactAtPercent: 80\n  summarise: true\n",
        "  summarise: false\n",
    );
    let one = Config::from_yaml(&one).expect("parses").context;
    assert_eq!((one.compact_at_percent, one.summarise), (80, false));

    assert_eq!(
        config_error(&EXAMPLE.replace("compactAtPercent: 80", "compactAtPercent: 100")),
        "config: context.compactAtPercent must be from 10 to 95"
    );
    assert_eq!(
        config_error(&EXAMPLE.replace("contextWindow: 200000", "contextWindow: 200")),
        "config: model main: contextWindow is in tokens and must be 1000 or more"
    );
}

#[test]
fn redaction_rules_are_read_and_the_secrets_of_the_config_are_listed() {
    let config = Config::from_yaml(EXAMPLE).expect("parses");
    assert!(config.redaction.builtin);
    assert!(config.redaction.disable.is_empty());
    assert_eq!(config.redaction.rules[0].name, "internal-token");

    // Left out, the built-in rules are on.
    let start = EXAMPLE.find("redaction:").expect("has the section");
    let end = EXAMPLE[start..].find("\n\n").expect("ends") + start;
    let bare = format!("{}{}", &EXAMPLE[..start], &EXAMPLE[end..]);
    let bare = Config::from_yaml(&bare).expect("parses").redaction;
    assert!(bare.builtin && bare.rules.is_empty());

    let names: Vec<String> = config
        .secret_refs()
        .iter()
        .map(|secret| secret.name().to_string())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(names, sorted);
    for name in ["GITHUB_TOKEN", "DOCS_TOKEN", "REVIEWER_KEY"] {
        assert!(names.contains(&name.to_string()), "{names:?}");
    }
    for model in &config.models {
        assert!(names.contains(&model.api_key_ref));
    }
}
