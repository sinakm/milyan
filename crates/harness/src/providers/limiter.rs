//! Rate limiting for one model endpoint, shared by every agent that uses it.
//!
//! This is not a guardrail: it delays a call, it never refuses one.
//!
//! Three limits, each optional:
//!
//! - `max_in_flight`: calls running at the same time.
//! - `requests_per_minute`: calls started in any 60 seconds.
//! - `tokens_per_minute`: tokens used in any 60 seconds, input (cached
//!   included) plus output.
//!
//! The two per-minute limits use a sliding window: the limiter remembers
//! when each call of the last 60 seconds started, and lets a new one start
//! only if the limit still holds with it. That is stricter than a bucket
//! that refills: no burst can put more than the limit into any 60 seconds.
//!
//! Tokens are not known before a call. The caller passes an estimate, the
//! limiter books it, and the caller corrects it with [`Permit::settle`] when
//! the endpoint has reported the real count.
//!
//! Callers are served in the order they arrive.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The length of "a minute" for the per-minute limits.
pub const WINDOW: Duration = Duration::from_secs(60);

/// Limits for one endpoint. `None` means no limit of that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LimiterConfig {
    pub max_in_flight: Option<u32>,
    pub requests_per_minute: Option<u32>,
    pub tokens_per_minute: Option<u64>,
}

/// One call of the last window.
#[derive(Debug)]
struct Entry {
    id: u64,
    started: Instant,
    tokens: u64,
}

/// The calls started in the last window, oldest first.
#[derive(Debug, Default)]
struct Recent {
    next_id: u64,
    entries: VecDeque<Entry>,
    /// Sum of `tokens` over `entries`.
    tokens: u64,
}

impl Recent {
    /// Forgets the calls that started a full window ago or earlier.
    fn forget_old(&mut self, now: Instant, window: Duration) {
        while let Some(oldest) = self.entries.front() {
            if oldest.started + window > now {
                break;
            }
            self.tokens -= oldest.tokens;
            self.entries.pop_front();
        }
    }

    /// When a call of `tokens` tokens may start: `None` for now, else the
    /// moment enough old calls will have left the window.
    fn room_at(&self, config: &LimiterConfig, tokens: u64, window: Duration) -> Option<Instant> {
        let mut at = None;
        if let Some(limit) = config.requests_per_minute {
            let limit = limit.max(1) as usize;
            if self.entries.len() >= limit {
                // The call fits once this many of the oldest have left.
                let must_leave = self.entries.len() - limit + 1;
                at = Some(self.entries[must_leave - 1].started + window);
            }
        }
        if let Some(limit) = config.tokens_per_minute {
            let mut booked = self.tokens;
            for entry in &self.entries {
                if booked.saturating_add(tokens) <= limit {
                    break;
                }
                booked -= entry.tokens;
                at = at.max(Some(entry.started + window));
            }
        }
        at
    }

    fn book(&mut self, now: Instant, tokens: u64) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tokens += tokens;
        self.entries.push_back(Entry {
            id,
            started: now,
            tokens,
        });
        id
    }
}

#[derive(Debug)]
struct Inner {
    config: LimiterConfig,
    window: Duration,
    in_flight: Option<Arc<Semaphore>>,
    /// Held by the one caller that is next for the per-minute limits; the
    /// others queue on it in arrival order.
    turn: tokio::sync::Mutex<()>,
    recent: Mutex<Recent>,
    /// Signalled when a booking shrinks, so the caller at the front looks
    /// again without waiting for its timer.
    shrunk: Notify,
}

impl Inner {
    fn recent(&self) -> MutexGuard<'_, Recent> {
        self.recent.lock().unwrap_or_else(|lock| lock.into_inner())
    }
}

/// Held for as long as one model call is in flight.
#[derive(Debug)]
pub struct Permit {
    inner: Arc<Inner>,
    /// The booking in the window, when a per-minute limit is set.
    booking: Option<u64>,
    waited: Duration,
    _slot: Option<OwnedSemaphorePermit>,
}

impl Permit {
    /// How long the caller waited for this permit.
    pub fn waited(&self) -> Duration {
        self.waited
    }

    /// Replaces the estimate booked for this call with the tokens it really
    /// used. Without it the estimate stands, which is the safe side for a
    /// call that failed halfway.
    pub fn settle(&self, tokens: u64) {
        let Some(id) = self.booking else { return };
        let mut recent = self.inner.recent();
        // Gone already if the call outlived the window.
        let Some(entry) = recent.entries.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        let before = std::mem::replace(&mut entry.tokens, tokens);
        recent.tokens = recent.tokens - before + tokens;
        drop(recent);
        if tokens < before {
            self.inner.shrunk.notify_one();
        }
    }
}

/// Makes callers wait until the endpoint's limits allow another call.
/// Clones share the same limits and the same history.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    inner: Arc<Inner>,
}

impl RateLimiter {
    pub fn new(config: LimiterConfig) -> Self {
        Self::with_window(config, WINDOW)
    }

    /// A limiter whose "minute" is `window` long. For tests, which cannot
    /// wait real minutes.
    pub fn with_window(config: LimiterConfig, window: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                window,
                in_flight: config
                    .max_in_flight
                    .map(|limit| Arc::new(Semaphore::new(limit.max(1) as usize))),
                turn: tokio::sync::Mutex::new(()),
                recent: Mutex::new(Recent::default()),
                shrunk: Notify::new(),
            }),
        }
    }

    pub fn config(&self) -> LimiterConfig {
        self.inner.config
    }

    /// Waits for room, then returns a permit. Hold the permit until the
    /// reply is complete.
    ///
    /// `estimated_tokens` is what the call is expected to use. An estimate
    /// above the whole per-minute limit is booked as the limit: the call
    /// then waits for an empty window and is not stuck for ever.
    pub async fn acquire(&self, estimated_tokens: u64) -> Permit {
        let inner = &self.inner;
        let arrived = Instant::now();

        // First a free slot, then the per-minute limits: a call is counted
        // in the window from the moment it can really start. The other way
        // round, calls booked early and sent late could bunch up.
        let slot = match &inner.in_flight {
            // The semaphore is never closed, so this is always `Ok`.
            Some(slots) => slots.clone().acquire_owned().await.ok(),
            None => None,
        };

        let config = &inner.config;
        let mut booking = None;
        if config.requests_per_minute.is_some() || config.tokens_per_minute.is_some() {
            let tokens = estimated_tokens.min(config.tokens_per_minute.unwrap_or(u64::MAX));
            let _turn = inner.turn.lock().await;
            booking = Some(loop {
                let room_at = {
                    let mut recent = inner.recent();
                    let now = Instant::now();
                    recent.forget_old(now, inner.window);
                    match recent.room_at(config, tokens, inner.window) {
                        None => break recent.book(now, tokens),
                        Some(at) => at,
                    }
                };
                tokio::select! {
                    () = tokio::time::sleep_until(room_at) => {}
                    () = inner.shrunk.notified() => {}
                }
            });
        }

        Permit {
            inner: inner.clone(),
            booking,
            waited: arrived.elapsed(),
            _slot: slot,
        }
    }
}
