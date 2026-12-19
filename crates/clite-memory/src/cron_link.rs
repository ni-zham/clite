//! The vault behind the autonomous loop (`clite_cron::memory::CronMemory`): lessons, open
//! loops and facts for tasks, ideas, the morning brief and initiative.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_cron::memory::{CronMemory, MemoryItem, MemoryOpener, NewMemory, SharedMemory};

use crate::corrections::label;
use crate::vault::{Item, MemoryVault, Redactor, SearchOptions};

fn item(found: Item, now: f64) -> MemoryItem {
    MemoryItem {
        label: label(&found, Some(now)),
        id: found.id,
        kind: found.kind,
        text: found.text,
        source: found.source,
        confidence: found.confidence,
        created_at: found.created_at,
        updated_at: found.updated_at,
        use_count: found.use_count,
    }
}

impl CronMemory for MemoryVault {
    fn search(&self, query: &str, kinds: &[&str], limit: usize, now: f64) -> Vec<MemoryItem> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let options = SearchOptions::new(limit).kinds(kinds);
        MemoryVault::search(self, query, &options).into_iter().map(|i| item(i, now)).collect()
    }

    fn items(&self, kinds: &[&str], limit: usize, now: f64) -> Vec<MemoryItem> {
        MemoryVault::items(self, kinds, "active", limit).into_iter().map(|i| item(i, now)).collect()
    }

    fn stale_facts(&self, min_uses: i64, older_than_days: f64, limit: usize, now: f64) -> Vec<MemoryItem> {
        MemoryVault::stale_facts(self, min_uses, older_than_days, limit, Some(now))
            .into_iter()
            .map(|i| item(i, now))
            .collect()
    }

    fn changed_facts(&self, since: f64, limit: usize, now: f64) -> Vec<(MemoryItem, MemoryItem)> {
        MemoryVault::items(self, &["fact"], "superseded", 200)
            .into_iter()
            .filter(|old| old.valid_to.unwrap_or(old.updated_at) >= since)
            .filter_map(|old| {
                let new = self.get(old.superseded_by?)?;
                // Rewritten in the same conversation is a refinement; another conversation
                // saying otherwise, or a change to what the user said, is worth asking about.
                (new.status == "active" && (old.said_by_user() || old.source != new.source))
                    .then(|| (item(old, now), item(new, now)))
            })
            .take(limit)
            .collect()
    }

    fn add(&self, new: NewMemory) -> Option<i64> {
        let tags: Vec<&str> = new.tags.iter().map(String::as_str).collect();
        let stored = MemoryVault::add(
            self,
            crate::vault::NewItem::new(&new.kind, &new.text)
                .tags(&tags)
                .source(&new.source)
                .origin(&new.origin)
                .confidence(new.confidence)
                .at(new.at),
        );
        match stored {
            Ok((id, _)) => Some(id),
            Err(e) => {
                tracing::debug!("storing a {} in the vault failed: {e}", new.kind);
                None
            }
        }
    }

    fn adjust_confidence(&self, ids: &[i64], delta: f64) {
        if let Err(e) = MemoryVault::adjust_confidence(self, ids, delta) {
            tracing::debug!("adjusting confidence failed: {e}");
        }
    }
}

/// How the loop opens a home's vault: once per vault file, shared after that, with `redact`
/// run over everything it stores.
pub fn cron_memory_opener(redact: Option<Redactor>) -> MemoryOpener {
    let open: Mutex<HashMap<PathBuf, SharedMemory>> = Mutex::new(HashMap::new());
    Arc::new(move |paths, config| {
        let path = paths.memories_dir().join(crate::vault::VAULT_FILENAME);
        let mut open = open.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(vault) = open.get(&path) {
            return Some(vault.clone());
        }
        match crate::commands::open_home_vault(paths, config, redact.clone()) {
            Ok(vault) => {
                let vault: SharedMemory = Arc::new(vault);
                open.insert(path, vault.clone());
                Some(vault)
            }
            Err(e) => {
                tracing::warn!("the autonomous loop runs without the memory vault: {e}");
                None
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::{Config, Paths};

    #[test]
    fn facts_changed_by_another_conversation_are_reported_with_their_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemoryVault::open(&dir.path().join("v.db"), 256).unwrap();
        let (said, _) = vault
            .add(
                crate::vault::NewItem::new("fact", "The warehouse is in Cikarang")
                    .source("session:a")
                    .origin("user_said")
                    .at(100.0),
            )
            .unwrap();
        let (mine, _) = vault
            .add(crate::vault::NewItem::new("fact", "Prefers short replies").source("session:b").at(100.0))
            .unwrap();
        vault
            .supersede(said, "The warehouse moved to Karawang", "session:c", "user_said", None, Some(500.0))
            .unwrap();
        vault.supersede(mine, "Prefers short replies in chat", "session:b", "", None, Some(500.0)).unwrap();
        let changed = CronMemory::changed_facts(&vault, 400.0, 5, 600.0);
        assert_eq!(changed.len(), 1, "{changed:?}");
        assert_eq!(changed[0].0.text, "The warehouse is in Cikarang");
        assert_eq!(changed[0].1.text, "The warehouse moved to Karawang");
        assert!(CronMemory::changed_facts(&vault, 900.0, 5, 1000.0).is_empty());
    }

    #[test]
    fn the_loop_reads_and_writes_lessons_in_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config = Config::default();
        let opener =
            cron_memory_opener(Some(Arc::new(|t: &str| t.replace("fake-token-not-real", "[REDACTED]"))));
        let memory = opener(&paths, &config).unwrap();
        assert!(Arc::ptr_eq(&memory, &opener(&paths, &config).unwrap()));
        let id = memory
            .add(NewMemory {
                kind: "lesson".into(),
                text: "Renewing certificates needs the DNS token fake-token-not-real first".into(),
                tags: vec!["certificate".into()],
                source: "task:t1".into(),
                origin: "observed".into(),
                confidence: 0.4,
                at: 100.0,
            })
            .unwrap();
        let found = memory.search("renew the certificate", &["lesson"], 3, 200.0);
        assert_eq!(found[0].id, id);
        assert_eq!(found[0].text, "Renewing certificates needs the DNS token [REDACTED] first");
        assert_eq!(found[0].label, " (hypothesis: did not hold up in recent tasks)");
        assert!(memory.search("renew the certificate", &["fact"], 3, 200.0).is_empty());
        memory.adjust_confidence(&[id], 0.3);
        let listed = memory.items(&["lesson"], 10, 200.0);
        assert!((listed[0].confidence - 0.7).abs() < 1e-9);
        assert_eq!(listed[0].label, "");
    }

    #[test]
    fn an_old_lessons_file_is_imported_on_first_open() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let autonomy = dir.path().join("cron/autonomy");
        std::fs::create_dir_all(&autonomy).unwrap();
        std::fs::write(
            autonomy.join("lessons.json"),
            r#"[{"id": 1, "kind": "lesson", "text": "Backups on vm-db finish after 03:00",
                 "tags": ["backups"], "source": "task:b", "origin": "observed",
                 "confidence": 0.8, "created_at": 50.0}]"#,
        )
        .unwrap();
        let config = Config::default();
        let memory = cron_memory_opener(None)(&paths, &config).unwrap();
        clite_cron::memory::import_legacy_lessons(&autonomy, memory.as_ref());
        let lessons = memory.items(&["lesson"], 10, 100.0);
        assert_eq!(lessons.len(), 1);
        assert_eq!(
            (lessons[0].text.as_str(), lessons[0].source.as_str()),
            ("Backups on vm-db finish after 03:00", "task:b")
        );
        assert_eq!((lessons[0].confidence, lessons[0].created_at), (0.8, 50.0));
        assert!(autonomy.join("lessons.json.imported").exists());
    }
}
