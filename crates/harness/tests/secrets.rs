//! The secret broker: applies a credential to a request, never returns it.

use futures::executor::block_on;

use milyan::Error;
use milyan::engine::TenantId;
use milyan::secrets::broker::EnvSecretBroker;
use milyan::secrets::{OutboundRequest, SecretBroker, SecretRef};

fn broker() -> EnvSecretBroker {
    EnvSecretBroker::with_lookup(|name| match name {
        "MAIN_MODEL_KEY" => Some("sk-test-123".into()),
        "EMPTY_KEY" => Some(String::new()),
        "BROKEN_KEY" => Some("sk-test\r\nx-admin: true".into()),
        _ => None,
    })
}

fn request(headers: &[(&str, &str)]) -> OutboundRequest {
    OutboundRequest {
        url: "https://gateway.example/v1/chat/completions".into(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
    }
}

fn apply(secret: &str, request: &mut OutboundRequest) -> milyan::Result<()> {
    block_on(broker().apply(&TenantId::new("tenant-a"), &SecretRef::new(secret), request))
}

#[test]
fn value_replaces_the_placeholder() {
    let mut request = request(&[
        ("authorization", "Bearer {secret}"),
        ("accept", "text/event-stream"),
    ]);
    assert_eq!(apply("MAIN_MODEL_KEY", &mut request), Ok(()));
    assert_eq!(request.headers[0].1, "Bearer sk-test-123");
    assert_eq!(request.headers[1].1, "text/event-stream");
}

#[test]
fn debug_output_of_a_filled_request_hides_the_value() {
    let mut request = request(&[("authorization", "Bearer {secret}")]);
    apply("MAIN_MODEL_KEY", &mut request).expect("applies");
    let printed = format!("{request:?}");
    assert!(printed.contains("authorization"));
    assert!(!printed.contains("sk-test-123"));
}

#[test]
fn missing_or_empty_secret_is_named_and_the_request_is_left_alone() {
    for name in ["NO_SUCH_KEY", "EMPTY_KEY"] {
        let mut request = request(&[("authorization", "Bearer {secret}")]);
        assert_eq!(
            apply(name, &mut request),
            Err(Error::Secret(format!("{name} is not set")))
        );
        assert_eq!(request.headers[0].1, "Bearer {secret}");
    }
}

#[test]
fn secret_with_a_line_break_is_refused() {
    let mut request = request(&[("authorization", "Bearer {secret}")]);
    let error = apply("BROKEN_KEY", &mut request).expect_err("refused");
    assert_eq!(
        error,
        Error::Secret("BROKEN_KEY holds a control character and cannot go in a header".into())
    );
    assert_eq!(request.headers[0].1, "Bearer {secret}");
}

#[test]
fn request_without_a_placeholder_is_an_error() {
    let mut request = request(&[("accept", "text/event-stream")]);
    assert_eq!(
        apply("MAIN_MODEL_KEY", &mut request),
        Err(Error::Secret(
            "the request has no header that takes MAIN_MODEL_KEY".into()
        ))
    );
}
