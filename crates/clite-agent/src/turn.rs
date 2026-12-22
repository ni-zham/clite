//! What a running turn listens to while it works: the stop signal, and what the user adds.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// One turn's ears. The runtime makes it the moment the turn is taken, so nothing said to the
/// turn is lost, however early it comes.
#[derive(Default)]
pub struct TurnControl {
    cancel: CancellationToken,
    /// What the user added meanwhile, in their own words.
    steers: Mutex<Vec<String>>,
}

impl TurnControl {
    pub fn new() -> Arc<TurnControl> {
        Arc::default()
    }

    /// For work that already has a stop signal (a subagent stops with its parent's turn).
    pub fn stopped_by(cancel: CancellationToken) -> Arc<TurnControl> {
        Arc::new(TurnControl { cancel, steers: Mutex::default() })
    }

    /// Cancelled when the turn is to stop.
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Add something from the user; the model reads it before its next call.
    pub fn steer(&self, text: &str) {
        self.steers().push(text.trim().to_string());
    }

    /// Whether something the user added waits to be read.
    pub fn steered(&self) -> bool {
        !self.steers().is_empty()
    }

    pub(crate) fn take_steers(&self) -> Vec<String> {
        std::mem::take(&mut self.steers())
    }

    fn steers(&self) -> MutexGuard<'_, Vec<String>> {
        self.steers.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Wait until `over`, at most `limit`. False when it still is not.
pub(crate) async fn wait_until(limit: Duration, over: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while !over() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}
