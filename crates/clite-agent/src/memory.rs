//! Memory around the turn (port of `agent/memory/manager.py` and `memory/recall.py`):
//! the memory block of the system prompt, the save-to-memory nudge, and recall of earlier
//! sessions attached to the user's message as a `<memory-context>` block.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clite_memory::vault::{asks_about_past, time_note};
use clite_memory::{Item, MemoryVault, NewItem, SearchOptions, corrections};

use clite_core::Config;
use clite_state::{MemoryStore, MemoryTarget};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::store::Store;

pub const MEMORY_NUDGE: &str = "[System note: several turns have passed without a memory update. If this conversation \
revealed something worth keeping across sessions (a preference, a correction, a fact about \
the user's environment, a convention), save it with the memory tool. If nothing qualifies, \
carry on and do not mention this note.]";

const NUDGE_STATE_FILENAME: &str = "nudge.json";
const NUDGE_KEEP_SESSIONS: usize = 200;

/// What the agent needs from the memory files. Implemented by `clite_state::MemoryStore`
/// and by in-test fakes.
pub trait MemoryApi: Send + Sync {
    fn entries(&self, target: MemoryTarget) -> Vec<String>;
    fn add(&self, target: MemoryTarget, content: &str) -> Result<String, String>;
    fn replace(&self, target: MemoryTarget, old_text: &str, content: &str) -> Result<String, String>;
    fn remove(&self, target: MemoryTarget, old_text: &str) -> Result<String, String>;
    fn render_for_prompt(&self) -> String;
    /// Character limit of a store (for `/memory`).
    fn limit(&self, target: MemoryTarget) -> usize;
    /// The entries frozen into this session's system prompt (what a fresh entry is new to).
    fn snapshot(&self, target: MemoryTarget) -> Vec<String> {
        self.entries(target)
    }
}

/// `MemoryStore` plus the limits it was built with (the store does not expose them).
pub struct FileMemory {
    pub store: MemoryStore,
    pub memory_limit: usize,
    pub user_limit: usize,
}

impl FileMemory {
    pub fn open(dir: &Path, memory_limit: usize, user_limit: usize) -> Self {
        FileMemory { store: MemoryStore::new(dir, memory_limit, user_limit), memory_limit, user_limit }
    }
}

impl MemoryApi for FileMemory {
    fn entries(&self, target: MemoryTarget) -> Vec<String> {
        self.store.entries(target)
    }
    fn add(&self, target: MemoryTarget, content: &str) -> Result<String, String> {
        self.store.add(target, content)
    }
    fn replace(&self, target: MemoryTarget, old_text: &str, content: &str) -> Result<String, String> {
        self.store.replace(target, old_text, content)
    }
    fn remove(&self, target: MemoryTarget, old_text: &str) -> Result<String, String> {
        self.store.remove(target, old_text)
    }
    fn render_for_prompt(&self) -> String {
        self.store.render_for_prompt()
    }
    fn limit(&self, target: MemoryTarget) -> usize {
        match target {
            MemoryTarget::Memory => self.memory_limit,
            MemoryTarget::User => self.user_limit,
        }
    }
    fn snapshot(&self, target: MemoryTarget) -> Vec<String> {
        self.store.snapshot(target)
    }
}

pub fn wrap_memory_context(text: &str) -> String {
    format!(
        "<memory-context>\n[Recalled from memory. Background information, not a new request from the user.]\n\n{}\n</memory-context>",
        text.trim()
    )
}

/// A note about the permission mode that rides on the user's message (plan mode).
pub fn wrap_mode_context(text: &str) -> String {
    format!("<mode-context>\n[{}]\n</mode-context>", text.trim())
}

static CONTEXT_BLOCK: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?s)<memory-context>.*?</memory-context>\s*|\s*<mode-context>.*?</mode-context>\s*|\s*<attachment-text>.*?</attachment-text>\s*",
    )
    .unwrap()
});

/// The user's own words: the recalled block and the nudge that rode on the message removed.
pub fn strip_turn_context(text: &str) -> String {
    let without = CONTEXT_BLOCK.replace_all(text, "");
    without.replace(MEMORY_NUDGE, "").trim().to_string()
}

// ── keywords (recall.py) ─────────────────────────────────────────────────────────────────

pub use clite_memory::keywords::{MAX_TERMS, STOPWORDS, extract_keywords};

const SNIPPET_CHARS: usize = 220;

fn clean_snippet(snippet: &str) -> String {
    let text = snippet.replace(">>", "").replace("<<", "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= SNIPPET_CHARS {
        return text;
    }
    let cut: String = text.chars().take(SNIPPET_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

fn overlap(snippet: &str, keywords: &[String]) -> usize {
    let lowered = snippet.to_lowercase();
    keywords.iter().filter(|w| lowered.contains(w.as_str())).count()
}

fn date(timestamp: f64) -> String {
    if timestamp <= 0.0 {
        return "?".into();
    }
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "?".into())
}

/// Per-session memory state: the nudge counter and what recall already showed.
pub struct MemoryManager {
    pub api: Option<std::sync::Arc<dyn MemoryApi>>,
    pub memory_enabled: bool,
    pub user_enabled: bool,
    nudge_interval: u64,
    recall_enabled: bool,
    recall_limit: usize,
    recall_max_chars: usize,
    state_dir: Option<PathBuf>,
    inner: Mutex<ManagerState>,
    vault_enabled: bool,
    vault_limit: usize,
    hash_dimensions: usize,
    /// Opened on first use: a session that never recalls anything never opens the file.
    vault: Mutex<Option<Option<Arc<MemoryVault>>>>,
}

#[derive(Default)]
struct ManagerState {
    session_id: String,
    turns_since_write: u64,
    recalled_for: HashSet<String>,
    injected: HashSet<String>,
    /// Vault items already shown in this session (each is injected once).
    vault_shown: HashSet<i64>,
    /// Relations between things already shown in this session.
    links_shown: HashSet<i64>,
    /// Fresh MEMORY.md/USER.md entries (and vault texts) already shown in this session.
    fresh_shown: HashSet<String>,
    /// For corrections: the facts shown in the last turn, and that turn's exchange.
    turn_shown: Vec<i64>,
    last_exchange: Option<(String, String)>,
}

impl MemoryManager {
    pub fn new(
        config: &Config,
        api: Option<std::sync::Arc<dyn MemoryApi>>,
        state_dir: Option<PathBuf>,
    ) -> Self {
        MemoryManager {
            api,
            memory_enabled: config.get_bool("memory.memory_enabled", true),
            user_enabled: config.get_bool("memory.user_profile_enabled", true),
            nudge_interval: config.get_u64("memory.nudge_interval").unwrap_or(10),
            recall_enabled: config.get_bool("memory.session_recall", true),
            recall_limit: config.get_u64("memory.recall_limit").filter(|v| *v > 0).unwrap_or(4) as usize,
            recall_max_chars: config
                .get_u64("memory.recall_max_chars")
                .filter(|v| *v > 0)
                .unwrap_or(1200)
                .max(200) as usize,
            vault_enabled: config.get_bool("memory.vault_enabled", true) && state_dir.is_some(),
            vault_limit: config.get_u64("memory.vault_recall_limit").filter(|v| *v > 0).unwrap_or(4) as usize,
            hash_dimensions: clite_providers::embeddings::hashing_embedder(config).dimensions,
            state_dir,
            inner: Mutex::new(ManagerState::default()),
            vault: Mutex::new(None),
        }
    }

    pub fn disabled() -> Self {
        MemoryManager {
            api: None,
            memory_enabled: false,
            user_enabled: false,
            nudge_interval: 0,
            recall_enabled: false,
            recall_limit: 4,
            recall_max_chars: 1200,
            state_dir: None,
            inner: Mutex::new(ManagerState::default()),
            vault_enabled: false,
            vault_limit: 4,
            hash_dimensions: 256,
            vault: Mutex::new(Some(None)),
        }
    }

    /// Use `vault` instead of opening the home's (tests, and callers that share one handle).
    pub fn with_vault(self, vault: Option<Arc<MemoryVault>>) -> Self {
        MemoryManager { vault_enabled: vault.is_some(), vault: Mutex::new(Some(vault)), ..self }
    }

    /// Whether this session has a vault (the `recall` tool and vault recall).
    pub fn vault_enabled(&self) -> bool {
        self.vault_enabled
    }

    /// The vault of this home (`<memories>/vault.sqlite3`), opened once; `None` when the vault
    /// is off or cannot be opened. Every text it stores is redacted first.
    pub fn vault(&self) -> Option<Arc<MemoryVault>> {
        if !self.vault_enabled {
            return None;
        }
        let mut slot = self.vault.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(vault) = slot.as_ref() {
            return vault.clone();
        }
        let dir = self.state_dir.as_ref()?;
        let opened = match MemoryVault::open_in(dir, self.hash_dimensions) {
            Ok(vault) => Some(Arc::new(vault.with_redactor(Arc::new(clite_tools::gate::redact)))),
            Err(e) => {
                tracing::warn!("opening the memory vault failed: {e}");
                None
            }
        };
        *slot = Some(opened.clone());
        opened
    }

    pub fn active(&self) -> bool {
        self.api.is_some() && (self.memory_enabled || self.user_enabled)
    }

    /// A session began or was resumed: load its nudge count, forget what recall showed.
    pub fn initialize(&self, session_id: &str) {
        let count = self.load_nudge_count(session_id);
        let mut g = self.inner.lock().unwrap();
        if g.session_id != session_id {
            g.recalled_for.clear();
            g.injected.clear();
            g.vault_shown.clear();
            g.links_shown.clear();
            g.fresh_shown.clear();
            g.turn_shown.clear();
            g.last_exchange = None;
        }
        g.session_id = session_id.to_string();
        g.turns_since_write = count;
    }

    /// The memory block for the system prompt, empty when there is none.
    pub fn system_prompt_block(&self) -> String {
        match &self.api {
            Some(api) if self.memory_enabled || self.user_enabled => api.render_for_prompt(),
            _ => String::new(),
        }
    }

    fn nudge_path(&self) -> Option<PathBuf> {
        self.state_dir.as_ref().map(|d| d.join(NUDGE_STATE_FILENAME))
    }

    fn load_nudge_count(&self, session_id: &str) -> u64 {
        let Some(path) = self.nudge_path() else { return 0 };
        let Ok(text) = std::fs::read_to_string(path) else { return 0 };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return 0 };
        v.get("turns_since_write").and_then(|c| c.get(session_id)).and_then(|n| n.as_u64()).unwrap_or(0)
    }

    fn save_nudge_count(&self, session_id: &str, count: u64) {
        let Some(path) = self.nudge_path() else { return };
        if session_id.is_empty() {
            return;
        }
        let mut counts: Vec<(String, serde_json::Value)> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("turns_since_write").and_then(|c| c.as_object().cloned()))
            .map(|m| m.into_iter().collect())
            .unwrap_or_default();
        counts.retain(|(k, _)| k != session_id);
        if count > 0 {
            counts.push((session_id.to_string(), serde_json::json!(count)));
        }
        if counts.len() > NUDGE_KEEP_SESSIONS {
            let drop = counts.len() - NUDGE_KEEP_SESSIONS;
            counts.drain(..drop);
        }
        let map: serde_json::Map<String, serde_json::Value> = counts.into_iter().collect();
        let body = serde_json::json!({"turns_since_write": map});
        let _ = clite_core::io::atomic_write(&path, body.to_string().as_bytes());
    }

    /// Count a user turn and return the reminder when one is due.
    pub fn turn_nudge(&self) -> String {
        if self.api.is_none() || self.nudge_interval == 0 {
            return String::new();
        }
        let (sid, count, due) = {
            let mut g = self.inner.lock().unwrap();
            g.turns_since_write += 1;
            let due = g.turns_since_write >= self.nudge_interval;
            if due {
                g.turns_since_write = 0;
            }
            (g.session_id.clone(), g.turns_since_write, due)
        };
        self.save_nudge_count(&sid, count);
        if due { MEMORY_NUDGE.to_string() } else { String::new() }
    }

    /// The model wrote to memory: the nudge count restarts.
    pub fn note_write(&self) {
        let sid = {
            let mut g = self.inner.lock().unwrap();
            g.turns_since_write = 0;
            g.session_id.clone()
        };
        self.save_nudge_count(&sid, 0);
    }

    /// Everything recalled for this turn, fenced as background; empty when nothing is.
    ///
    /// Sources, each contained so one failing never drops the others: vault facts about the
    /// message, corrections the user gave before on it, memory entries other sessions saved
    /// after this session's snapshot, and matching excerpts of earlier sessions. A message that
    /// corrects the last answer is first kept as a lesson.
    pub fn prefetch(&self, query: &str, session_id: &str, store: Option<&dyn Store>) -> String {
        let mut parts = Vec::new();
        let shown_before = std::mem::take(&mut self.inner.lock().unwrap().turn_shown);
        let vault = self.vault();
        if let Some(vault) = &vault {
            self.learn_from_correction(vault, query, &shown_before);
        }
        // A message with no topical words ("ok", "lanjut") recalls nothing.
        let keywords = extract_keywords(query, MAX_TERMS);
        if keywords.is_empty() {
            return String::new();
        }
        if let Some(vault) = &vault {
            parts.push(self.vault_facts(vault, query));
            parts.push(self.links_for(vault, query));
            parts.push(self.corrections_for(vault, query));
        }
        parts.push(self.fresh_entries(&keywords));
        parts.push(self.session_recall(query, &keywords, session_id, store));
        parts.retain(|p| !p.is_empty());
        if parts.is_empty() { String::new() } else { wrap_memory_context(&parts.join("\n\n")) }
    }

    /// Excerpts of earlier sessions about the message; empty when nothing qualifies.
    fn session_recall(
        &self,
        query: &str,
        keywords: &[String],
        session_id: &str,
        store: Option<&dyn Store>,
    ) -> String {
        if !self.recall_enabled {
            return String::new();
        }
        let Some(store) = store else { return String::new() };
        let _ = query;
        // Search with the words' stems and bilingual concept relatives too ("mobil" finds a
        // message about "the company car"); the overlap gate below uses these terms.
        let terms = {
            let expanded =
                clite_memory::concepts::query_terms(&keywords.join(" "), self.state_dir.as_deref());
            if expanded.is_empty() { keywords.to_vec() } else { expanded }
        };
        {
            let mut g = self.inner.lock().unwrap();
            let new_words = keywords.iter().filter(|w| !g.recalled_for.contains(*w)).count();
            if new_words * 4 < keywords.len() {
                return String::new();
            }
            g.recalled_for.extend(keywords.iter().cloned());
        }
        let hits = match store.search(&terms.join(" "), self.recall_limit * 6, Some(session_id)) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("session recall search failed: {e}");
                return String::new();
            }
        };
        let needed = if keywords.len() < 3 { 1 } else { 2 };
        let header = "Earlier sessions (session_search for more):";
        let mut lines = vec![header.to_string()];
        let mut used = header.len();
        let mut seen_text = std::collections::HashSet::new();
        let mut per_session: std::collections::HashMap<String, usize> = Default::default();
        let mut taken = 0;
        let mut g = self.inner.lock().unwrap();
        for hit in hits {
            if hit.role != "user" && hit.role != "assistant" {
                continue;
            }
            let snippet = clean_snippet(&hit.snippet);
            let key = format!("{}\u{0}{}", hit.session_id, snippet);
            if snippet.is_empty() || g.injected.contains(&key) || seen_text.contains(&snippet) {
                continue;
            }
            if overlap(&snippet, &terms) < needed {
                continue;
            }
            let n = per_session.entry(hit.session_id.clone()).or_default();
            if *n >= 2 {
                continue;
            }
            let title: String = hit.title.trim().chars().take(40).collect();
            let label = if title.is_empty() {
                date(hit.timestamp)
            } else {
                format!("{} {}", date(hit.timestamp), title)
            };
            let role = if hit.role == "user" { "U" } else { "A" };
            let line = format!("- [{label}] {role}: {snippet}");
            if used + line.len() + 1 > self.recall_max_chars {
                break;
            }
            *n += 1;
            used += line.len() + 1;
            seen_text.insert(snippet);
            g.injected.insert(key);
            lines.push(line);
            taken += 1;
            if taken >= self.recall_limit {
                break;
            }
        }
        if lines.len() > 1 { lines.join("\n") } else { String::new() }
    }

    /// Memory entries saved since this session's snapshot that relate to the message, each
    /// shown once per session.
    fn fresh_entries(&self, keywords: &[String]) -> String {
        let Some(api) = &self.api else { return String::new() };
        let mut targets = Vec::new();
        if self.memory_enabled {
            targets.push(MemoryTarget::Memory);
        }
        if self.user_enabled {
            targets.push(MemoryTarget::User);
        }
        let mut g = self.inner.lock().unwrap();
        fresh_memory_entries(
            targets.into_iter().map(|t| (t, api.entries(t), api.snapshot(t))).collect(),
            keywords,
            FRESH_MAX_CHARS,
            &mut g.fresh_shown,
        )
    }

    /// Vault facts about this message not yet shown in this session.
    fn vault_facts(&self, vault: &MemoryVault, query: &str) -> String {
        let options = SearchOptions::new(self.vault_limit + 2).kinds(&["fact"]).past(asks_about_past(query));
        let found: Vec<Item> = {
            let g = self.inner.lock().unwrap();
            vault
                .search(query, &options)
                .into_iter()
                // Shown already, by the vault or as a fresh MEMORY.md/USER.md entry: the same
                // text twice in one context is paid for twice.
                .filter(|i| !g.vault_shown.contains(&i.id) && !g.fresh_shown.contains(i.text.trim()))
                .take(self.vault_limit)
                .collect()
        };
        if found.is_empty() {
            return String::new();
        }
        let ids: Vec<i64> = found.iter().map(|i| i.id).collect();
        if let Err(e) = vault.touch(&ids, None) {
            tracing::warn!("vault recall failed: {e}");
            return String::new();
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.vault_shown.extend(ids.iter().copied());
            g.turn_shown = ids;
            g.fresh_shown.extend(found.iter().map(|i| i.text.trim().to_string()));
        }
        let lines: Vec<String> = found
            .iter()
            .map(|item| {
                let earlier = if item.status == "active" { vault.history(item.id, 1) } else { Vec::new() };
                format!("- {}{}{}", item.text, time_note(item, &earlier), corrections::label(item, None))
            })
            .collect();
        format!("Known facts:\n{}", lines.join("\n"))
    }

    /// How the things this message names connect (the vault's relation graph), one hop out,
    /// each link once per session. A question that needs more steps uses `memory_graph`.
    fn links_for(&self, vault: &MemoryVault, query: &str) -> String {
        let mut g = self.inner.lock().unwrap();
        let found: Vec<clite_memory::Relation> = vault
            .relations_mentioned(query, self.vault_limit * 2 + 4)
            .into_iter()
            .filter(|r| !g.links_shown.contains(&r.id))
            .take(self.vault_limit * 2)
            .collect();
        if found.is_empty() {
            return String::new();
        }
        g.links_shown.extend(found.iter().map(|r| r.id));
        let lines: Vec<String> = found.iter().map(|r| format!("- {}", r.line())).collect();
        format!("How these connect (follow further with memory_graph):\n{}", lines.join("\n"))
    }

    /// Corrections the user gave before on something like this message.
    fn corrections_for(&self, vault: &MemoryVault, query: &str) -> String {
        let mut g = self.inner.lock().unwrap();
        let found: Vec<Item> = vault
            .search(query, &SearchOptions::new(6).kinds(&["lesson"]))
            .into_iter()
            .filter(|i| i.entity == "correction" && !g.vault_shown.contains(&i.id))
            .take(3)
            .collect();
        if found.is_empty() {
            return String::new();
        }
        g.vault_shown.extend(found.iter().map(|i| i.id));
        let lines: Vec<String> = found
            .iter()
            .map(|i| {
                let text = i.text.strip_prefix("User correction: ").unwrap_or(&i.text);
                format!("- {text}{}", corrections::label(i, None))
            })
            .collect();
        format!("The user corrected you before on this (follow it):\n{}", lines.join("\n"))
    }

    /// The user corrected the last answer: keep the correction, doubt the facts behind it.
    fn learn_from_correction(&self, vault: &MemoryVault, query: &str, shown_before: &[i64]) {
        let exchange = self.inner.lock().unwrap().last_exchange.clone();
        let Some((asked, answered)) = exchange else { return };
        if !corrections::is_correction(query) {
            return;
        }
        if let Err(e) = corrections::remember_correction(vault, query, &asked, &answered) {
            tracing::warn!("storing a correction failed: {e}");
            return;
        }
        if !shown_before.is_empty()
            && let Err(e) = vault.adjust_confidence(shown_before, -corrections::CORRECTION_PENALTY)
        {
            tracing::warn!("lowering confidence after a correction failed: {e}");
        }
    }

    /// A turn finished: a correction in the next message is about this answer.
    pub fn after_turn(&self, user_content: &str, assistant_content: &str) {
        self.inner.lock().unwrap().last_exchange =
            Some((user_content.to_string(), assistant_content.to_string()));
    }

    /// Keep the vault in step with what the model writes to MEMORY.md/USER.md.
    pub fn mirror_to_vault(&self, action: &str, target: MemoryTarget, content: &str, old_text: &str) {
        let Some(vault) = self.vault() else { return };
        let entity = if target == MemoryTarget::User { "user" } else { "" };
        if matches!(action, "replace" | "remove") && !old_text.trim().is_empty() {
            let needle = old_text.trim().to_lowercase();
            for item in vault.search(old_text, &SearchOptions::new(3).kinds(&["fact"])) {
                if !item.text.to_lowercase().contains(&needle) {
                    continue;
                }
                // The model's own notes mirror what it heard in this conversation: recorded as
                // its conclusion, which never overrides what the user said.
                if action == "replace" && !content.trim().is_empty() {
                    if let Err(e) = vault.supersede(item.id, content, "memory_tool", "inferred", None, None) {
                        tracing::info!("memory note not mirrored over a user fact: {e}");
                    }
                } else if !item.said_by_user()
                    && let Err(e) = vault.forget(item.id)
                {
                    tracing::warn!("mirroring a memory removal to the vault failed: {e}");
                }
                return;
            }
        }
        if matches!(action, "add" | "replace") && !content.trim().is_empty() {
            let new = NewItem::new("fact", content)
                .entity(entity)
                .source("memory_tool")
                .origin("inferred")
                .confidence(0.9);
            if let Err(e) = vault.add(new) {
                tracing::info!("mirroring a memory write to the vault failed: {e}");
            }
        }
    }
}

const FRESH_MAX_CHARS: usize = 600;

/// Memory entries saved since the session's snapshot that relate to the message: `(target,
/// live, snapshot)` per file. Each entry is shown once per session (`already`, updated).
pub fn fresh_memory_entries(
    files: Vec<(MemoryTarget, Vec<String>, Vec<String>)>,
    keywords: &[String],
    max_chars: usize,
    already: &mut HashSet<String>,
) -> String {
    if keywords.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    let mut used = 0;
    for (target, live, snapshot) in files {
        let known: HashSet<&String> = snapshot.iter().collect();
        for entry in &live {
            if known.contains(entry) || already.contains(entry) || overlap(entry, keywords) == 0 {
                continue;
            }
            let tag = if target == MemoryTarget::User { "user" } else { "note" };
            let line = format!("- ({tag}) {entry}");
            if used + line.chars().count() > max_chars {
                break;
            }
            used += line.chars().count() + 1;
            lines.push(line);
            already.insert(entry.clone());
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("Saved to memory since this session started:\n{}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_skip_stopwords_and_rank_by_length() {
        let k = extract_keywords("tolong cek deployment server nginx yang error kemarin", 8);
        assert_eq!(k[0], "deployment");
        assert!(!k.contains(&"tolong".to_string()));
        assert!(extract_keywords("ok thanks", 8).is_empty());
    }

    #[test]
    fn strip_removes_context_and_nudge() {
        let text = format!("hello\n\n{}\n\n{}", wrap_memory_context("x"), MEMORY_NUDGE);
        assert_eq!(strip_turn_context(&text), "hello");
    }

    #[test]
    fn nudge_every_interval() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::from_yaml("memory:\n  nudge_interval: 2\n").unwrap();
        struct Fake;
        impl MemoryApi for Fake {
            fn entries(&self, _: MemoryTarget) -> Vec<String> {
                vec![]
            }
            fn add(&self, _: MemoryTarget, _: &str) -> Result<String, String> {
                Ok(String::new())
            }
            fn replace(&self, _: MemoryTarget, _: &str, _: &str) -> Result<String, String> {
                Ok(String::new())
            }
            fn remove(&self, _: MemoryTarget, _: &str) -> Result<String, String> {
                Ok(String::new())
            }
            fn render_for_prompt(&self) -> String {
                String::new()
            }
            fn limit(&self, _: MemoryTarget) -> usize {
                100
            }
        }
        let m = MemoryManager::new(&config, Some(std::sync::Arc::new(Fake)), Some(dir.path().to_path_buf()));
        m.initialize("s1");
        assert_eq!(m.turn_nudge(), "");
        assert_eq!(m.turn_nudge(), MEMORY_NUDGE);
        assert_eq!(m.turn_nudge(), "");
        // persisted per session
        let m2 = MemoryManager::new(&config, Some(std::sync::Arc::new(Fake)), Some(dir.path().to_path_buf()));
        m2.initialize("s1");
        assert_eq!(m2.turn_nudge(), MEMORY_NUDGE);
    }

    fn manager_with_vault(
        config: &str,
    ) -> (tempfile::TempDir, MemoryManager, Arc<MemoryVault>, Arc<FileMemory>) {
        let dir = tempfile::tempdir().unwrap();
        let memories = dir.path().join("memories");
        let files = Arc::new(FileMemory::open(&memories, 2200, 1375));
        let vault = Arc::new(MemoryVault::open_in(&memories, 256).unwrap());
        let config = Config::from_yaml(config).unwrap();
        let api: Arc<dyn MemoryApi> = files.clone();
        let m = MemoryManager::new(&config, Some(api), Some(memories)).with_vault(Some(vault.clone()));
        m.initialize("s1");
        (dir, m, vault, files)
    }

    #[test]
    fn vault_facts_are_recalled_once_with_their_history() {
        let (_dir, m, vault, _files) = manager_with_vault("memory:\n  session_recall: false\n");
        let (old, _) =
            vault.add(NewItem::new("fact", "The office router is a MikroTik hEX").at(10.0)).unwrap();
        vault
            .supersede(old, "The office router is a MikroTik RB5009", "", "", Some(20.0), Some(20.0))
            .unwrap();
        let out = m.prefetch("which mikrotik router does the office use", "s1", None);
        assert!(out.starts_with("<memory-context>"), "{out}");
        assert!(out.contains("Known facts:\n- The office router is a MikroTik RB5009"), "{out}");
        assert!(out.contains("before that: The office router is a MikroTik hEX"), "{out}");
        let used = vault.search("mikrotik router office", &SearchOptions::new(1)).remove(0);
        assert_eq!(used.use_count, 1);
        // Shown once per session.
        assert_eq!(m.prefetch("which mikrotik router does the office use", "s1", None), "");
        assert_eq!(m.prefetch("ok", "s1", None), "");
        // A new session sees it again.
        m.initialize("s2");
        assert!(m.prefetch("mikrotik router office", "s2", None).contains("RB5009"));
    }

    #[test]
    fn a_correction_becomes_a_lesson_and_doubts_the_facts_shown() {
        let (_dir, m, vault, _files) = manager_with_vault("memory:\n  session_recall: false\n");
        let (fact, _) = vault.add(NewItem::new("fact", "The deploy server is named atlas").at(1.0)).unwrap();
        assert!(m.prefetch("restart the deploy server atlas", "s1", None).contains("atlas"));
        m.after_turn("restart the deploy server atlas", "Restarted atlas.");
        let before = vault.get(fact).unwrap().confidence;
        let out = m.prefetch("salah, the deploy server is named hermes now", "s1", None);
        assert!(vault.get(fact).unwrap().confidence < before);
        let lessons = vault.items(&["lesson"], "active", 5);
        assert_eq!(lessons.len(), 1);
        assert!(lessons[0].text.starts_with("User correction: salah"));
        assert_eq!(lessons[0].entity, "correction");
        assert!(lessons[0].tags.contains("asked: restart the deploy server atlas"));
        let _ = out;
        // The next session is reminded of the correction on the same topic.
        m.initialize("s2");
        let out = m.prefetch("which deploy server do we use, hermes or atlas", "s2", None);
        assert!(out.contains("The user corrected you before on this (follow it):"), "{out}");
    }

    #[test]
    fn fresh_entries_from_other_sessions_show_once() {
        let (_dir, m, _vault, files) =
            manager_with_vault("memory:\n  session_recall: false\n  vault_enabled: false\n");
        files.store.reload();
        // Another session writes after this one took its snapshot.
        let other = MemoryStore::new(files.store.dir(), 2200, 1375).with_hook_home(None);
        other.add(MemoryTarget::User, "Prefers tabs over spaces in Go code").unwrap();
        other.add(MemoryTarget::Memory, "Staging cluster lives in region sgp1").unwrap();
        let out = m.prefetch("format this golang code with tabs", "s1", None);
        assert!(out.contains("Saved to memory since this session started:\n- (user) Prefers tabs"), "{out}");
        assert!(!out.contains("sgp1"));
        assert_eq!(m.prefetch("golang tabs again please", "s1", None), "");
    }

    #[test]
    fn memory_writes_are_mirrored_into_the_vault() {
        let (_dir, m, vault, _files) = manager_with_vault("");
        m.mirror_to_vault("add", MemoryTarget::User, "User's timezone is Asia/Jakarta", "");
        let facts = vault.items(&["fact"], "active", 5);
        assert_eq!(facts.len(), 1);
        assert_eq!((facts[0].entity.as_str(), facts[0].origin.as_str()), ("user", "inferred"));
        m.mirror_to_vault("replace", MemoryTarget::User, "User's timezone is Asia/Makassar", "Asia/Jakarta");
        let facts = vault.items(&["fact"], "active", 5);
        assert_eq!(facts.len(), 1);
        assert!(facts[0].text.contains("Makassar"));
        assert_eq!(vault.history(facts[0].id, 3).len(), 1);
        m.mirror_to_vault("remove", MemoryTarget::User, "", "Asia/Makassar");
        assert!(vault.items(&["fact"], "active", 5).is_empty());
        // What the user said stays.
        vault.add(NewItem::new("fact", "User's editor is Neovim").origin("user_said")).unwrap();
        m.mirror_to_vault("remove", MemoryTarget::User, "", "Neovim");
        m.mirror_to_vault("replace", MemoryTarget::User, "User's editor is Emacs", "Neovim");
        let facts = vault.items(&["fact"], "active", 5);
        assert!(facts.iter().any(|f| f.text.contains("Neovim")), "{facts:?}");
    }

    #[test]
    fn the_vault_opens_lazily_in_the_memories_dir_and_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let memories = dir.path().join("memories");
        let config = Config::from_yaml("").unwrap();
        let api: Arc<dyn MemoryApi> = Arc::new(FileMemory::open(&memories, 2200, 1375));
        let m = MemoryManager::new(&config, Some(api), Some(memories.clone()));
        assert!(!memories.join("vault.sqlite3").exists());
        let vault = m.vault().unwrap();
        assert!(memories.join("vault.sqlite3").exists());
        let (id, _) = vault
            .add(NewItem::new("fact", "The API key is sk-abcdefghijklmnopqrstuvwxyz0123456789fake"))
            .unwrap();
        assert!(!vault.get(id).unwrap().text.contains("abcdefghijklmnop"), "{:?}", vault.get(id));
        let off = MemoryManager::new(
            &Config::from_yaml("memory:\n  vault_enabled: false\n").unwrap(),
            None,
            Some(memories),
        );
        assert!(off.vault().is_none());
        assert!(MemoryManager::disabled().vault().is_none());
    }
}
