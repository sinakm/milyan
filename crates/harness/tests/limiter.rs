//! The rate limiter: three limits, a sliding window, first come first
//! served. Time is paused in these tests, so a wait of a minute takes none.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::time::{Instant, sleep};

use milyan::engine::{ContentBlock, Message, Role, ToolCall, ToolDef, ToolResult};
use milyan::providers::limiter::{LimiterConfig, Permit, RateLimiter, WINDOW};
use milyan::providers::{ASSUMED_OUTPUT_TOKENS, Estimate, ModelRequest};

const SECOND: Duration = Duration::from_secs(1);

fn limiter(
    max_in_flight: Option<u32>,
    requests_per_minute: Option<u32>,
    tokens_per_minute: Option<u64>,
) -> RateLimiter {
    RateLimiter::new(LimiterConfig {
        max_in_flight,
        requests_per_minute,
        tokens_per_minute,
    })
}

/// A paused clock fires timers a millisecond late at most.
fn about(waited: Duration, expected: Duration) -> bool {
    waited >= expected && waited <= expected + Duration::from_millis(5)
}

/// Starts an `acquire` that runs beside the test.
fn later(limiter: &RateLimiter, tokens: u64) -> tokio::task::JoinHandle<Permit> {
    let limiter = limiter.clone();
    tokio::spawn(async move { limiter.acquire(tokens).await })
}

#[tokio::test(start_paused = true)]
async fn without_limits_nobody_waits() {
    let limiter = limiter(None, None, None);
    let started = Instant::now();
    let permits: Vec<Permit> =
        futures::future::join_all((0..100).map(|_| limiter.acquire(1_000_000))).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(
        permits
            .iter()
            .all(|permit| permit.waited() == Duration::ZERO)
    );
    // Nothing to settle, and settling is harmless.
    permits[0].settle(5);
}

#[tokio::test(start_paused = true)]
async fn only_so_many_calls_run_at_once() {
    let limiter = limiter(Some(2), None, None);
    let first = limiter.acquire(0).await;
    let _second = limiter.acquire(0).await;

    let third = later(&limiter, 0);
    sleep(10 * SECOND).await;
    assert!(!third.is_finished(), "two calls are in flight");

    // A call that ends frees its slot.
    drop(first);
    let third = third.await.expect("joins");
    assert!(about(third.waited(), 10 * SECOND), "{:?}", third.waited());
}

#[tokio::test(start_paused = true)]
async fn the_request_limit_holds_in_every_window_of_a_minute() {
    let limiter = limiter(None, Some(3), None);
    let started = Instant::now();
    for _ in 0..3 {
        assert_eq!(limiter.acquire(0).await.waited(), Duration::ZERO);
    }

    // The window is full until the first call is a minute old. Permits are
    // dropped at once: a finished call still counts.
    sleep(20 * SECOND).await;
    let fourth = limiter.acquire(0).await;
    assert!(about(fourth.waited(), 40 * SECOND), "{:?}", fourth.waited());
    assert!(about(started.elapsed(), WINDOW));

    // Ten more callers at once: whatever the order, no four starts fall
    // within one minute.
    let starts = Arc::new(Mutex::new(vec![started, started, started, Instant::now()]));
    let callers: Vec<_> = (0..10)
        .map(|_| {
            let (limiter, starts) = (limiter.clone(), starts.clone());
            tokio::spawn(async move {
                let _permit = limiter.acquire(0).await;
                starts.lock().expect("lock").push(Instant::now());
            })
        })
        .collect();
    for caller in callers {
        caller.await.expect("joins");
    }
    let starts = starts.lock().expect("lock").clone();
    assert_eq!(starts.len(), 14);
    assert!(starts.is_sorted());
    for four in starts.windows(4) {
        assert!(four[3] - four[0] >= WINDOW, "four calls within a minute");
    }
    // 14 calls at 3 a minute: three at 0 s, three each minute after, the
    // last two at 240 s.
    assert!(
        about(started.elapsed(), 4 * WINDOW),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn callers_are_served_in_the_order_they_arrived() {
    let limiter = limiter(None, Some(1), None);
    let _first = limiter.acquire(0).await;

    let order = Arc::new(Mutex::new(Vec::new()));
    let mut callers = Vec::new();
    for caller in 0..5 {
        let (limiter, order) = (limiter.clone(), order.clone());
        callers.push(tokio::spawn(async move {
            let _permit = limiter.acquire(0).await;
            order.lock().expect("lock").push(caller);
        }));
        // Let this caller join the queue before the next one arrives.
        sleep(SECOND).await;
    }
    for caller in callers {
        caller.await.expect("joins");
    }
    assert_eq!(*order.lock().expect("lock"), [0, 1, 2, 3, 4]);
}

#[tokio::test(start_paused = true)]
async fn the_token_limit_counts_estimates_until_the_real_count_arrives() {
    let limiter = limiter(None, None, Some(1_000));
    let first = limiter.acquire(600).await;
    assert_eq!(first.waited(), Duration::ZERO);

    // 600 booked, 600 more do not fit.
    let second = later(&limiter, 600);
    sleep(5 * SECOND).await;
    assert!(!second.is_finished());

    // The first call really used 100: the second fits now, and is told at
    // once, not when its timer ends.
    first.settle(100);
    let second = second.await.expect("joins");
    assert!(about(second.waited(), 5 * SECOND), "{:?}", second.waited());

    // 100 + 600 booked. 900 more fit only when both have left the window:
    // the first at 60 s leaves 600, still too many; the second at 65 s.
    let asked = Instant::now();
    let third = limiter.acquire(900).await;
    assert!(about(third.waited(), WINDOW), "{:?}", third.waited());
    assert!(about(asked.elapsed(), WINDOW));
}

#[tokio::test(start_paused = true)]
async fn a_call_that_used_more_than_estimated_holds_the_next_one_back() {
    let limiter = limiter(None, None, Some(1_000));
    let first = limiter.acquire(10).await;
    first.settle(1_000);

    let second = limiter.acquire(1).await;
    assert!(about(second.waited(), WINDOW), "{:?}", second.waited());

    // Settling a call that has left the window changes nothing.
    sleep(2 * WINDOW).await;
    first.settle(999_999);
    second.settle(999_999);
    assert_eq!(limiter.acquire(1_000).await.waited(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_call_larger_than_the_whole_limit_waits_for_an_empty_window() {
    let limiter = limiter(None, None, Some(1_000));
    let _small = limiter.acquire(1).await;

    // Booked as the limit, so it can start at all.
    let huge = limiter.acquire(50_000).await;
    assert!(about(huge.waited(), WINDOW), "{:?}", huge.waited());
    let next = limiter.acquire(1).await;
    assert!(about(next.waited(), WINDOW), "{:?}", next.waited());
}

#[tokio::test(start_paused = true)]
async fn a_call_waiting_for_a_slot_is_not_yet_counted_in_the_window() {
    let limiter = limiter(Some(1), Some(2), None);
    let first = limiter.acquire(0).await;

    // Queued behind the first call for 50 s.
    let second = later(&limiter, 0);
    sleep(50 * SECOND).await;
    drop(first);
    let _second = second.await.expect("joins");

    // The window holds a call from 0 s and one from 50 s. A third must wait
    // for the first to leave at 60 s. Had the second been counted from 0 s,
    // the third would have to wait as long, but a fourth could then start
    // at 60 s too: three calls in ten seconds.
    drop(_second);
    let third = limiter.acquire(0).await;
    assert!(about(third.waited(), 10 * SECOND), "{:?}", third.waited());
    drop(third);
    let fourth = limiter.acquire(0).await;
    assert!(about(fourth.waited(), 50 * SECOND), "{:?}", fourth.waited());
}

#[tokio::test(start_paused = true)]
async fn clones_share_one_set_of_limits() {
    let limiter = limiter(None, Some(1), None);
    let clone = limiter.clone();
    assert_eq!(clone.config(), limiter.config());
    let _first = limiter.acquire(0).await;
    assert!(about(clone.acquire(0).await.waited(), WINDOW));
}

#[test]
fn a_request_is_estimated_from_its_size() {
    let text = |length: usize| "x".repeat(length);
    let request = ModelRequest {
        model: "m".into(),
        system: Some(text(400)),
        messages: vec![
            Message::text(Role::User, text(800)),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolCall(ToolCall {
                        id: "call-1".into(),
                        // 5 characters of name, 20 of input as JSON.
                        name: "shell".into(),
                        input: json!({"command": "123456"}),
                    }),
                    ContentBlock::ToolResult(ToolResult {
                        call_id: "call-1".into(),
                        content: text(175),
                        is_error: false,
                    }),
                ],
            },
        ],
        tools: vec![ToolDef {
            // 4 + 94 + 2 characters.
            name: "read".into(),
            description: text(94),
            input_schema: json!({}),
        }],
        max_output_tokens: Some(1_000),
    };
    // 1,500 characters in all, four to a token, and the reply allowed.
    assert_eq!(
        request.estimate(),
        Estimate {
            input_tokens: 1_500 / 4,
            output_tokens: 1_000,
        }
    );
    assert_eq!(request.estimate().total(), 1_375);

    let empty = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![],
        tools: vec![],
        max_output_tokens: None,
    };
    // A request without a limit is taken to get a long reply.
    assert_eq!(
        empty.estimate(),
        Estimate {
            input_tokens: 0,
            output_tokens: u64::from(ASSUMED_OUTPUT_TOKENS),
        }
    );
}
