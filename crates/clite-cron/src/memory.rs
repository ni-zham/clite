//! The memory vault as the autonomous loop sees it (`get_vault()` in the Python build).
//!
//! The vault lives in `clite-memory`, which depends on this crate, so the loop reaches it
//! through [`CronMemory`]. The binary installs an opener once at start ([`install_memory`]);
//! [`open_memory`] then gives each home its vault, and [`crate::Autonomy::for_home`] keeps it
//! in [`crate::Autonomy::memory`]. Without an opener (or with `memory.vault_enabled` off) the
//! loop runs without memory: no lessons, open loops or facts, as in the Python build when the
//! vault is unavailable.
//!
//! Lessons used to live in `<cron>/autonomy/lessons.json` before the vault was ported; the
//! first open of a home moves them into the vault once ([`import_legacy_lessons`]) and keeps
//! the file as `lessons.json.imported`.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use clite_core::{Config, Paths};
use serde_json::Value;

/// One vault item, as the loop reads it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MemoryItem {
    pub id: i64,
    /// `fact`, `episode`, `lesson` or `open_loop`.
    pub kind: String,
    pub text: String,
    /// Where it was learned (`task:<id>`, a session id, ...).
    pub source: String,
    pub confidence: f64,
    pub created_at: f64,
    pub updated_at: f64,
    pub use_count: i64,
    /// How sure to be about it, as a suffix for its line in a prompt (`corrections.label`).
    pub label: String,
}

impl MemoryItem {
    /// When it last changed (`updated_at`, else `created_at`).
    pub fn changed_at(&self) -> f64 {
        if self.updated_at > 0.0 { self.updated_at } else { self.created_at }
    }
}

/// What to store with [`CronMemory::add`].
#[derive(Debug, Clone, PartialEq)]
pub struct NewMemory {
    pub kind: String,
    pub text: String,
    pub tags: Vec<String>,
    pub source: String,
    pub origin: String,
    pub confidence: f64,
    pub at: f64,
}

/// The vault operations the loop uses.
pub trait CronMemory: Send + Sync + std::fmt::Debug {
    /// Active items close to `query`, closest first.
    fn search(&self, query: &str, kinds: &[&str], limit: usize, now: f64) -> Vec<MemoryItem>;
    /// Active items of `kinds`, most recently changed first.
    fn items(&self, kinds: &[&str], limit: usize, now: f64) -> Vec<MemoryItem>;
    /// Facts relied on at least `min_uses` times that nobody confirmed for `older_than_days`.
    fn stale_facts(&self, min_uses: i64, older_than_days: f64, limit: usize, now: f64) -> Vec<MemoryItem>;
    /// Facts replaced since `since` where the old and the new one came from different
    /// conversations (or the old one was the user's own words): `(old, new)`, newest first.
    fn changed_facts(&self, since: f64, limit: usize, now: f64) -> Vec<(MemoryItem, MemoryItem)> {
        let _ = (since, limit, now);
        Vec::new()
    }
    /// Store an item; its id, or `None` when the vault refused it.
    fn add(&self, item: NewMemory) -> Option<i64>;
    /// Raise or lower how sure to be about items (kept within 0.05..1.0).
    fn adjust_confidence(&self, ids: &[i64], delta: f64);
}

pub type SharedMemory = Arc<dyn CronMemory>;
/// Opens the vault of a home (`None`: it cannot be opened).
pub type MemoryOpener = Arc<dyn Fn(&Paths, &Config) -> Option<SharedMemory> + Send + Sync>;

static OPENER: OnceLock<MemoryOpener> = OnceLock::new();

/// Install how homes open their vault (once per process; a second call is ignored).
pub fn install_memory(opener: MemoryOpener) {
    let _ = OPENER.set(opener);
}

/// The vault of a home, with any old `lessons.json` imported; `None` when the vault is off,
/// no opener is installed, or it cannot be opened.
pub fn open_memory(paths: &Paths, config: &Config) -> Option<SharedMemory> {
    if !config.get_bool("memory.vault_enabled", true) {
        return None;
    }
    let memory = OPENER.get()?(paths, config)?;
    import_legacy_lessons(&crate::cron_dir(paths).join("autonomy"), memory.as_ref());
    Some(memory)
}

/// The file lessons were kept in before the vault was ported.
pub const LEGACY_LESSONS: &str = "lessons.json";

/// Move the lessons of `<directory>/lessons.json` into `memory`, once: the file is renamed to
/// `lessons.json.imported` when every lesson was stored. Returns how many were stored.
pub fn import_legacy_lessons(directory: &Path, memory: &dyn CronMemory) -> usize {
    let path = directory.join(LEGACY_LESSONS);
    if !path.exists() {
        return 0;
    }
    let Ok(_lock) = clite_state::FileLock::acquire(&directory.join(".lessons.lock")) else { return 0 };
    let Ok(raw) = std::fs::read_to_string(&path) else { return 0 }; // moved meanwhile
    let items: Vec<Value> = match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let field = |item: &Value, key: &str| item.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let now = crate::now();
    let mut stored = 0;
    let mut refused = 0;
    for item in &items {
        let text = field(item, "text");
        if text.trim().is_empty() {
            continue;
        }
        let tags = item
            .get("tags")
            .and_then(Value::as_array)
            .map(|t| t.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let origin = match field(item, "origin") {
            o if o.is_empty() => "observed".to_string(),
            o => o,
        };
        let new = NewMemory {
            kind: "lesson".into(),
            text,
            tags,
            source: field(item, "source"),
            origin,
            confidence: item.get("confidence").and_then(Value::as_f64).unwrap_or(0.7),
            at: item.get("created_at").and_then(Value::as_f64).filter(|t| *t > 0.0).unwrap_or(now),
        };
        match memory.add(new) {
            Some(_) => stored += 1,
            None => refused += 1,
        }
    }
    if refused == 0 {
        let _ = std::fs::rename(&path, directory.join(format!("{LEGACY_LESSONS}.imported")));
        tracing::info!("moved {stored} lesson(s) from {} into the memory vault", path.display());
    } else {
        tracing::warn!("{refused} lesson(s) in {} were not stored; the file is kept", path.display());
    }
    stored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeMemory;

    #[test]
    fn old_lessons_move_into_the_vault_once() {
        let dir = tempfile::tempdir().unwrap();
        let lessons = serde_json::json!([
            {"id": 1, "kind": "lesson", "text": "Check the DNS token first", "tags": ["certificate"],
             "source": "task:a", "origin": "observed", "confidence": 0.4, "created_at": 100.0},
            {"id": 2, "text": "  "},
            {"id": 3, "text": "Backups finish after 03:00", "created_at": 200.0},
        ]);
        std::fs::write(dir.path().join("lessons.json"), lessons.to_string()).unwrap();
        let memory = FakeMemory::default();
        assert_eq!(import_legacy_lessons(dir.path(), &memory), 2);
        let stored = memory.added.lock().unwrap().clone();
        assert_eq!(stored[0].text, "Check the DNS token first");
        assert_eq!((stored[0].confidence, stored[0].at), (0.4, 100.0));
        assert_eq!(stored[0].tags, vec!["certificate".to_string()]);
        assert_eq!((stored[1].origin.as_str(), stored[1].confidence), ("observed", 0.7));
        assert!(!dir.path().join("lessons.json").exists());
        assert!(dir.path().join("lessons.json.imported").exists());
        assert_eq!(import_legacy_lessons(dir.path(), &memory), 0);
        assert_eq!(memory.added.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_refused_lesson_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lessons.json"), r#"[{"text": "x"}]"#).unwrap();
        let memory = FakeMemory { refuse: true, ..FakeMemory::default() };
        assert_eq!(import_legacy_lessons(dir.path(), &memory), 0);
        assert!(dir.path().join("lessons.json").exists());
    }
}
