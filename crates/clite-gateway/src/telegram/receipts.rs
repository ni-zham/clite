//! Update ids already handled, so a redelivered Telegram update is not answered twice (port of
//! `telegram_updates.py`). Kept in memory (bounded, 24 hours at most, the longest the Bot API
//! keeps an unconfirmed update) and in `<home>/telegram_update_receipts_<bot id>.json`, so a
//! gateway that restarts mid-poll still recognises a redelivery.
//!
//! The file is written after the update was handled, so a crash in between replays it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const SEEN_CAP: usize = 4096;
pub const RECEIPT_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

pub fn receipt_path(home: &Path, bot_id: &str) -> PathBuf {
    home.join(format!("telegram_update_receipts_{bot_id}.json"))
}

pub struct UpdateReceipts {
    home: PathBuf,
    cap: usize,
    ttl: f64,
    seen: HashMap<String, f64>,
    loaded: HashSet<String>,
    dirty: HashSet<String>,
}

impl UpdateReceipts {
    pub fn new(home: &Path) -> Self {
        UpdateReceipts {
            home: home.to_path_buf(),
            cap: SEEN_CAP,
            ttl: RECEIPT_TTL_SECONDS,
            seen: HashMap::new(),
            loaded: HashSet::new(),
            dirty: HashSet::new(),
        }
    }

    fn key(bot_id: &str, update_id: i64) -> String {
        format!("{bot_id}:{update_id}")
    }

    /// Read a bot's receipt file once. A malformed file is ignored, not fatal: refusing to poll
    /// over it would take the bot down, which is worse than one replay.
    pub fn load(&mut self, bot_id: &str) {
        if !self.loaded.insert(bot_id.to_string()) || bot_id.is_empty() {
            return;
        }
        let path = receipt_path(&self.home, bot_id);
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let Some(stored) =
            serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get("update_ids").cloned())
        else {
            tracing::warn!("ignoring malformed Telegram update receipts at {}", path.display());
            return;
        };
        let cutoff = now() - self.ttl;
        if let Some(map) = stored.as_object() {
            for (id, stamp) in map {
                if let (Ok(id), Some(stamp)) = (id.parse::<i64>(), stamp.as_f64())
                    && stamp > cutoff
                {
                    self.seen.entry(Self::key(bot_id, id)).or_insert(stamp);
                }
            }
        }
        self.trim();
    }

    /// Take an update to handle it. False when that was done before, or is being done.
    pub fn claim(&mut self, bot_id: &str, update_id: i64) -> bool {
        self.load(bot_id);
        let now = now();
        if self.seen.insert(Self::key(bot_id, update_id), now).is_some() {
            return false;
        }
        self.seen.retain(|_, stamp| *stamp > now - self.ttl);
        self.trim();
        self.dirty.insert(bot_id.to_string());
        true
    }

    /// It was not handled after all: the next copy counts.
    pub fn release(&mut self, bot_id: &str, update_id: i64) {
        self.seen.remove(&Self::key(bot_id, update_id));
    }

    fn trim(&mut self) {
        if self.seen.len() <= self.cap {
            return;
        }
        let mut entries: Vec<(String, f64)> = self.seen.drain().collect();
        entries.sort_by(|a, b| b.1.total_cmp(&a.1));
        entries.truncate(self.cap);
        self.seen = entries.into_iter().collect();
    }

    /// Write every bot whose receipts changed. A failed write is reported and retried later.
    pub fn flush(&mut self) {
        for bot_id in std::mem::take(&mut self.dirty) {
            if bot_id.is_empty() {
                continue;
            }
            let prefix = format!("{bot_id}:");
            let ids: serde_json::Map<String, Value> = self
                .seen
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|id| (id.to_string(), json!(v))))
                .collect();
            let path = receipt_path(&self.home, &bot_id);
            let written = std::fs::create_dir_all(&self.home).and_then(|_| {
                clite_core::io::atomic_write(&path, json!({"update_ids": ids}).to_string().as_bytes())
            });
            if let Err(e) = written {
                tracing::warn!("could not save Telegram update receipts to {}: {e}", path.display());
                self.dirty.insert(bot_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_survive_a_restart_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let mut receipts = UpdateReceipts::new(dir.path());
        assert!(receipts.claim("7", 100));
        assert!(!receipts.claim("7", 100));
        assert!(receipts.claim("7", 101));
        receipts.release("7", 101);
        receipts.flush();
        let mut again = UpdateReceipts::new(dir.path());
        assert!(!again.claim("7", 100));
        assert!(again.claim("7", 101), "it was never handled");
        assert!(again.claim("8", 100), "receipts are per bot");

        let old = now() - RECEIPT_TTL_SECONDS - 10.0;
        std::fs::write(receipt_path(dir.path(), "9"), json!({"update_ids": {"5": old}}).to_string()).unwrap();
        assert!(UpdateReceipts::new(dir.path()).claim("9", 5));
        std::fs::write(receipt_path(dir.path(), "10"), "not json").unwrap();
        assert!(UpdateReceipts::new(dir.path()).claim("10", 5));
    }

    #[test]
    fn the_set_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let mut receipts = UpdateReceipts::new(dir.path());
        receipts.cap = 3;
        for id in 0..5 {
            receipts.claim("", id);
        }
        assert_eq!(receipts.seen.len(), 3);
    }
}
