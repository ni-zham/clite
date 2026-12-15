//! Memory around the turn (port of `agent/memory/manager.py` and `memory/recall.py`):
//! the memory block of the system prompt, the save-to-memory nudge, and recall of earlier
//! sessions attached to the user's message as a `<memory-context>` block.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
    Regex::new(r"(?s)<memory-context>.*?</memory-context>\s*|\s*<mode-context>.*?</mode-context>\s*").unwrap()
});

/// The user's own words: the recalled block and the nudge that rode on the message removed.
pub fn strip_turn_context(text: &str) -> String {
    let without = CONTEXT_BLOCK.replace_all(text, "");
    without.replace(MEMORY_NUDGE, "").trim().to_string()
}

// ── keywords (recall.py) ─────────────────────────────────────────────────────────────────

const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "let",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "please",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
    "hi",
    "hello",
    "thanks",
    "thank",
    "ok",
    "okay",
    "yes",
    "yeah",
    "tell",
    "show",
    "give",
    "make",
    "want",
    "need",
    "know",
    "like",
    "get",
    "got",
    "also",
    "still",
    "really",
    "one",
    "two",
    "use",
    "using",
    "used",
    "way",
    "thing",
    "things",
    "something",
    "anything",
    "help",
    "sure",
    "great",
    "good",
    "nice",
    "cool",
    "continue",
    "yang",
    "dan",
    "di",
    "ke",
    "dari",
    "ini",
    "itu",
    "untuk",
    "dengan",
    "pada",
    "adalah",
    "ada",
    "tidak",
    "bukan",
    "juga",
    "atau",
    "saya",
    "aku",
    "kamu",
    "anda",
    "dia",
    "kita",
    "kami",
    "mereka",
    "akan",
    "sudah",
    "belum",
    "bisa",
    "dapat",
    "harus",
    "mau",
    "ingin",
    "tolong",
    "coba",
    "apa",
    "siapa",
    "kapan",
    "mana",
    "bagaimana",
    "gimana",
    "kenapa",
    "mengapa",
    "berapa",
    "jadi",
    "kalau",
    "kalo",
    "karena",
    "tapi",
    "tetapi",
    "lagi",
    "sama",
    "saja",
    "aja",
    "dong",
    "deh",
    "nih",
    "sih",
    "ya",
    "yah",
    "iya",
    "oke",
    "tadi",
    "nanti",
    "sekarang",
    "masih",
    "hanya",
    "cuma",
    "biar",
    "supaya",
    "agar",
    "oleh",
    "para",
    "lebih",
    "sangat",
    "banget",
    "buat",
    "bikin",
    "kasih",
    "nya",
    "nah",
    "lah",
    "kah",
    "pun",
    "pernah",
    "sebelumnya",
    "seperti",
    "gitu",
    "begitu",
    "begini",
    "gini",
    "terus",
    "lalu",
    "lanjut",
    "lanjutkan",
    "sip",
    "mantap",
    "makasih",
    "terima",
    "baik",
    "bagus",
    "gas",
    "siap",
    "betul",
    "benar",
];

pub const MAX_TERMS: usize = 8;
const MIN_TERM_LENGTH: usize = 3;
const SNIPPET_CHARS: usize = 220;

static WORD_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\W_][\w.-]*[^\W_]|[^\W_]").unwrap());

/// The topical words of `text`, most distinctive (longest) first, without duplicates.
pub fn extract_keywords(text: &str, max_terms: usize) -> Vec<String> {
    let mut seen: Vec<(String, usize)> = Vec::new();
    for (index, m) in WORD_RE.find_iter(text).enumerate() {
        let word = m.as_str().to_lowercase().trim_matches(|c| c == '.' || c == '-').to_string();
        let has_digit = word.chars().any(|c| c.is_ascii_digit());
        if word.chars().count() < MIN_TERM_LENGTH && !has_digit {
            continue;
        }
        if STOPWORDS.contains(&word.as_str()) || (word.chars().all(|c| c.is_ascii_digit()) && word.len() < 3)
        {
            continue;
        }
        if !seen.iter().any(|(w, _)| *w == word) {
            seen.push((word, index));
        }
    }
    seen.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()).then(a.1.cmp(&b.1)));
    seen.into_iter().take(max_terms).map(|(w, _)| w).collect()
}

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
}

#[derive(Default)]
struct ManagerState {
    session_id: String,
    turns_since_write: u64,
    recalled_for: std::collections::HashSet<String>,
    injected: std::collections::HashSet<String>,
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
            state_dir,
            inner: Mutex::new(ManagerState::default()),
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
        }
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

    /// Excerpts of earlier sessions about `query`, fenced; empty when nothing qualifies.
    pub fn prefetch(&self, query: &str, session_id: &str, store: Option<&dyn Store>) -> String {
        if !self.recall_enabled {
            return String::new();
        }
        let Some(store) = store else { return String::new() };
        let keywords = extract_keywords(query, MAX_TERMS);
        if keywords.is_empty() {
            return String::new();
        }
        {
            let mut g = self.inner.lock().unwrap();
            let new_words = keywords.iter().filter(|w| !g.recalled_for.contains(*w)).count();
            if new_words * 4 < keywords.len() {
                return String::new();
            }
            g.recalled_for.extend(keywords.iter().cloned());
        }
        let hits = match store.search(&keywords.join(" "), self.recall_limit * 6, Some(session_id)) {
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
            if overlap(&snippet, &keywords) < needed {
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
        if lines.len() > 1 { wrap_memory_context(&lines.join("\n")) } else { String::new() }
    }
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
}
