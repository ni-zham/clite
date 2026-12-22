//! Limits that keep a reachable server from being an easy target (port of `server/limits.py`).
//!
//! [`TokenThrottle`] counts wrong tokens per client address and slows that address down. The
//! count is kept in memory on purpose: a restart forgets it, which is the honest trade for
//! never writing failed attempts, and the addresses behind them, to disk.

use std::collections::HashMap;
use std::sync::Mutex;

use clite_core::Config;

pub const DEFAULT_MAX_FAILURES: u32 = 10;
pub const DEFAULT_WINDOW_SECONDS: f64 = 60.0;
pub const DEFAULT_DELAY_SECONDS: f64 = 5.0;
pub const MAX_DELAY_SECONDS: f64 = 60.0;
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 1_000_000;
/// From this many addresses on, those whose failures no longer count are forgotten.
const PRUNE_AT: usize = 1024;

#[derive(Debug, Default, Clone)]
struct Attempts {
    failures: u32,
    window_started: f64,
    blocked_until: f64,
}

/// Wrong-token accounting, per client address.
#[derive(Debug)]
pub struct TokenThrottle {
    pub max_failures: u32,
    pub window_seconds: f64,
    pub delay_seconds: f64,
    attempts: Mutex<HashMap<String, Attempts>>,
}

impl Default for TokenThrottle {
    fn default() -> Self {
        TokenThrottle::new(DEFAULT_MAX_FAILURES, DEFAULT_WINDOW_SECONDS, DEFAULT_DELAY_SECONDS)
    }
}

impl TokenThrottle {
    pub fn new(max_failures: u32, window_seconds: f64, delay_seconds: f64) -> Self {
        TokenThrottle {
            max_failures: max_failures.max(1),
            window_seconds: if window_seconds.is_finite() {
                window_seconds.max(1.0)
            } else {
                DEFAULT_WINDOW_SECONDS
            },
            delay_seconds: if delay_seconds.is_finite() {
                delay_seconds.max(0.0)
            } else {
                DEFAULT_DELAY_SECONDS
            },
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// `server.rate_limit.max_failures`, `.window_seconds` and `.delay_seconds`.
    pub fn from_config(config: &Config) -> Self {
        let positive = |key: &str, default: f64| config.get_f64(key).filter(|v| *v > 0.0).unwrap_or(default);
        TokenThrottle::new(
            positive("server.rate_limit.max_failures", DEFAULT_MAX_FAILURES as f64) as u32,
            positive("server.rate_limit.window_seconds", DEFAULT_WINDOW_SECONDS),
            positive("server.rate_limit.delay_seconds", DEFAULT_DELAY_SECONDS),
        )
    }

    /// Seconds this address must wait before its next attempt; 0 when it may try now.
    pub fn blocked_for(&self, address: &str, now: f64) -> f64 {
        let attempts = self.attempts.lock().unwrap();
        attempts.get(address).map(|s| (s.blocked_until - now).max(0.0)).unwrap_or(0.0)
    }

    /// Count one wrong token and return how long this address is now held off for.
    pub fn record_failure(&self, address: &str, now: f64) -> f64 {
        let mut attempts = self.attempts.lock().unwrap();
        if attempts.len() >= PRUNE_AT {
            // Whoever has many addresses does not fill the memory with them.
            attempts.retain(|_, s| now - s.window_started <= self.window_seconds || s.blocked_until > now);
        }
        let state = attempts.entry(address.to_string()).or_default();
        if state.failures == 0 || now - state.window_started > self.window_seconds {
            *state = Attempts { failures: 0, window_started: now, blocked_until: 0.0 };
        }
        state.failures = state.failures.saturating_add(1);
        if state.failures < self.max_failures {
            return 0.0;
        }
        // Each failure past the threshold doubles the wait, up to a minute.
        let mut over = state.failures - self.max_failures;
        let mut delay = self.delay_seconds.min(MAX_DELAY_SECONDS);
        while over > 0 && delay > 0.0 && delay < MAX_DELAY_SECONDS {
            delay = (delay * 2.0).min(MAX_DELAY_SECONDS);
            over -= 1;
        }
        state.blocked_until = now + delay;
        delay
    }

    pub fn record_success(&self, address: &str) {
        self.attempts.lock().unwrap().remove(address);
    }

    pub fn reset(&self) {
        self.attempts.lock().unwrap().clear();
    }
}

/// True when a received message is over `limit` bytes; a zero limit means no cap.
pub fn too_large(raw: &str, limit: usize) -> bool {
    limit > 0 && raw.len() > limit
}

/// `server.max_message_bytes`: the cap on one incoming message (an RPC line, a request body).
/// Unless it is set, the largest attachment fits: a client sends one as base64 in a message.
pub fn max_message_bytes(config: &Config) -> usize {
    if let Some(set) = config.get_u64("server.max_message_bytes") {
        return set as usize;
    }
    let limits = config.attachment_limits();
    let largest = limits.bytes.max(limits.pdf_bytes) as usize;
    DEFAULT_MAX_MESSAGE_BYTES.saturating_add(largest.saturating_mul(4) / 3)
}
