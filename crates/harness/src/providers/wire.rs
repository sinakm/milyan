//! What both dialect adapters share: the HTTP round trip and the framing of
//! a streamed reply. The dialects differ in the JSON they send and receive,
//! not in how it travels.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

use super::{Endpoint, ModelEvent, ModelStream};
use crate::engine::TenantId;
use crate::secrets::{OutboundRequest, SecretBroker};
use crate::{Error, Result};

/// Longest wait for the next piece of a streamed reply.
const READ_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How much of an error reply is kept in the error message.
const ERROR_BODY_CHARS: usize = 500;
/// How many times one request is sent before its failure is reported.
const MAX_ATTEMPTS: u32 = 6;
/// Longest wait before one retry, whatever the endpoint asks for.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

/// Whether sending the same request again can succeed: the endpoint is
/// rate-limiting, overloaded or briefly broken. 529 is the Claude dialect's
/// "overloaded".
fn worth_retrying(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// How long to wait before attempt `attempt + 1`: what the endpoint asked for
/// in `retry-after`, else 1 s, 2 s, 4 s and so on.
fn retry_wait(attempt: u32, retry_after: Option<&str>) -> Duration {
    let asked = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let doubled = Duration::from_secs(1 << (attempt - 1).min(6));
    asked.unwrap_or(doubled).min(MAX_RETRY_WAIT)
}

/// Turns the bytes of one dialect's streamed reply into `ModelEvent`s.
pub(crate) trait Assembler: Send + 'static {
    /// Takes the next bytes of the reply and returns the events they complete.
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<ModelEvent>>;
    /// Called when the reply has ended. Returns what is left; `Done` is last.
    fn finish(&mut self) -> Result<Vec<ModelEvent>>;
}

pub(crate) fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|error| Error::Model(format!("cannot build HTTP client: {error}")))
}

/// Sends `body` and streams the reply through `assembler`.
///
/// `outbound` names the URL and the headers, with the secret placeholder
/// where the API key belongs. The broker fills it in here, just before the
/// request leaves, so the key passes through no adapter.
pub(crate) async fn send(
    http: &reqwest::Client,
    broker: &Arc<dyn SecretBroker>,
    tenant: &TenantId,
    endpoint: &Endpoint,
    mut outbound: OutboundRequest,
    body: &Value,
    assembler: impl Assembler,
) -> Result<ModelStream> {
    broker
        .apply(tenant, &endpoint.api_key, &mut outbound)
        .await?;

    // A request is retried only before any of the reply has arrived. Once
    // the stream has started, part of the reply may already be with the
    // caller, so a break after that point is reported, not retried.
    let mut attempt = 1;
    let response = loop {
        let mut builder = http.post(&outbound.url).json(body);
        for (name, value) in &outbound.headers {
            builder = builder.header(name, value);
        }
        let failure = match builder.send().await {
            Ok(response) if response.status().is_success() => break response,
            Ok(response) => {
                let status = response.status();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let body = response.text().await.unwrap_or_default();
                let body: String = body.chars().take(ERROR_BODY_CHARS).collect();
                let error = Error::Model(format!("endpoint returned {status}: {body}"));
                if !worth_retrying(status.as_u16()) {
                    return Err(error);
                }
                (error, retry_after)
            }
            Err(error) => (Error::Model(format!("request failed: {error}")), None),
        };
        let (error, retry_after) = failure;
        if attempt >= MAX_ATTEMPTS {
            return Err(error);
        }
        tokio::time::sleep(retry_wait(attempt, retry_after.as_deref())).await;
        attempt += 1;
    };

    // State carried between polls: the byte stream, the assembler, events
    // decoded but not yet handed out, and whether the stream is over.
    let state = (
        Box::pin(response.bytes_stream()),
        assembler,
        VecDeque::new(),
        false,
    );
    let events = futures_util::stream::unfold(
        state,
        |(mut bytes, mut assembler, mut pending, mut over)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    return Some((Ok(event), (bytes, assembler, pending, over)));
                }
                if over {
                    return None;
                }
                let decoded = match bytes.next().await {
                    Some(Ok(chunk)) => assembler.push(&chunk),
                    Some(Err(error)) => Err(Error::Model(format!("stream broke: {error}"))),
                    None => {
                        over = true;
                        assembler.finish()
                    }
                };
                match decoded {
                    Ok(events) => pending.extend(events),
                    Err(error) => return Some((Err(error), (bytes, assembler, pending, true))),
                }
            }
        },
    );
    Ok(Box::pin(events))
}

/// Splits a streamed reply into its `data:` payloads.
///
/// Both dialects stream server-sent events: lines `data: {json}` with blank
/// lines between them. Bytes arrive in chunks that can end anywhere, so a
/// line is held until its newline arrives.
#[derive(Debug, Default)]
pub(crate) struct DataLines {
    /// Bytes of a line that has not ended yet.
    buffer: Vec<u8>,
}

impl DataLines {
    /// Takes the next bytes and returns the payloads of the lines they end.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Value>> {
        self.buffer.extend_from_slice(bytes);
        let mut payloads = Vec::new();
        while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            let line = std::str::from_utf8(&line)
                .map_err(|_| Error::Model("reply is not valid UTF-8".into()))?;
            // Other lines are blank separators, `event:` names (the payload
            // repeats the name) and keep-alives starting with `:`.
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            // The Chat Completions end marker.
            if data == "[DONE]" {
                continue;
            }
            payloads.push(
                serde_json::from_str(data)
                    .map_err(|_| Error::Model("a line of the reply is not valid JSON".into()))?,
            );
        }
        Ok(payloads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_passing_failures_are_retried() {
        for status in [408, 429, 500, 502, 503, 504, 529] {
            assert!(worth_retrying(status), "{status}");
        }
        // A wrong key or a bad request fails the same way every time.
        for status in [400, 401, 403, 404, 422] {
            assert!(!worth_retrying(status), "{status}");
        }
    }

    #[test]
    fn waits_double_unless_the_endpoint_names_one() {
        let secs = |attempt, asked| retry_wait(attempt, asked).as_secs();
        assert_eq!([secs(1, None), secs(2, None), secs(3, None)], [1, 2, 4]);
        assert_eq!(secs(1, Some("7")), 7);
        assert_eq!(secs(1, Some(" 3 ")), 3);
        // A date instead of a number of seconds falls back to doubling.
        assert_eq!(secs(2, Some("Wed, 30 Dec 2026 09:15:00 GMT")), 2);
        assert_eq!(secs(1, Some("9999")), 60);
        assert_eq!(secs(40, None), 60);
    }
}
