//! Read receipts: the gateway reacts to a message with an emoji, so the sender sees that it was
//! read while C-lite is still busy with the one before, and later what became of it
//! (`display.read_receipts`, on unless set to `false`).
//!
//! One mark per message, replaced as it goes on: 👀 read and waiting in the queue, ✍ being worked
//! on, 👌 answered, 😢 the turn failed. A turn that was stopped loses its mark. The emoji are
//! from the set every Telegram chat allows (✅ and ⏳ are not in it).
//!
//! A mark is a courtesy: when the platform has no reactions or refuses one, nothing else changes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clite_core::Config;

use crate::event::MessageEvent;
use crate::runner::Runner;

/// How long one reaction may take before the gateway goes on without it.
const REACT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the last mark of a message is remembered, and how many are kept before old ones go.
const REMEMBER: Duration = Duration::from_secs(3600);
const REMEMBER_CAP: usize = 512;

/// What became of a message, as its sender sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Read, and waiting for the turn that runs.
    Seen,
    /// Its turn runs (or the running turn reads it).
    Working,
    /// Answered.
    Done,
    /// Its turn failed.
    Failed,
    /// Its turn was stopped: no mark.
    Cleared,
}

impl Mark {
    /// How far along a message is: a mark never goes back (a late 👀 does not replace ✍).
    fn rank(self) -> u8 {
        match self {
            Mark::Seen => 1,
            Mark::Working => 2,
            Mark::Done | Mark::Failed | Mark::Cleared => 3,
        }
    }

    pub fn emoji(self) -> Option<&'static str> {
        match self {
            Mark::Seen => Some("👀"),
            Mark::Working => Some("✍"),
            Mark::Done => Some("👌"),
            Mark::Failed => Some("😢"),
            Mark::Cleared => None,
        }
    }
}

/// Whether messages get marks (`display.read_receipts`).
pub fn enabled(config: &Config) -> bool {
    config.get_bool("display.read_receipts", true)
}

/// The marks the runner set. Reactions go out one at a time, so they land in the order they were
/// decided, and a mark that would go back is dropped.
#[derive(Default)]
pub(crate) struct Marks {
    last: Mutex<HashMap<String, (u8, Instant)>>,
    sending: tokio::sync::Mutex<()>,
}

impl Marks {
    /// Note `mark` for message `key`. False when the message is further along already.
    fn advance(&self, key: String, mark: Mark) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if last.get(&key).is_some_and(|(rank, _)| *rank > mark.rank()) {
            return false;
        }
        last.insert(key, (mark.rank(), Instant::now()));
        if last.len() > REMEMBER_CAP {
            last.retain(|_, (_, at)| at.elapsed() < REMEMBER);
        }
        true
    }
}

impl Runner {
    /// Mark every message of `events` that the platform knows by an id. They are done one after
    /// the other, so a later mark never lands before an earlier one.
    pub(crate) async fn mark(&self, events: &[MessageEvent], mark: Mark) {
        if events.is_empty() || !enabled(&self.config()) {
            return;
        }
        let _turn = self.marks.sending.lock().await;
        for event in events.iter().filter(|e| !e.message_id.is_empty()) {
            let source = &event.source;
            let key = format!("{}:{}:{}", source.platform, source.chat_id, event.message_id);
            if !self.marks.advance(key, mark) {
                continue;
            }
            let Some(adapter) = self.adapter(&source.platform) else { continue };
            let reacted = adapter.react(&source.chat_id, &event.message_id, mark.emoji());
            if tokio::time::timeout(REACT_TIMEOUT, reacted).await.is_err() {
                tracing::debug!("{} took too long to mark a message; going on", source.platform);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_its_own_emoji_and_the_setting_is_on_by_default() {
        let all = [Mark::Seen, Mark::Working, Mark::Done, Mark::Failed];
        let emoji: std::collections::HashSet<_> = all.iter().filter_map(|m| m.emoji()).collect();
        assert_eq!(emoji.len(), all.len());
        assert_eq!(Mark::Cleared.emoji(), None);
        assert!(enabled(&Config::default()));
        let off = Config::from_yaml("display:\n  read_receipts: false\n").unwrap();
        assert!(!enabled(&off));
    }

    #[test]
    fn a_mark_never_goes_back() {
        let marks = Marks::default();
        assert!(marks.advance("m".into(), Mark::Working));
        assert!(!marks.advance("m".into(), Mark::Seen), "a late 👀 does not undo ✍");
        assert!(marks.advance("m".into(), Mark::Working));
        assert!(marks.advance("m".into(), Mark::Done));
        assert!(!marks.advance("m".into(), Mark::Working));
        assert!(marks.advance("n".into(), Mark::Seen), "per message");
    }
}
