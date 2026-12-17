//! Built-in memory: two small files the agent curates itself (port of
//! `clite/agent/memory/store.py`).
//!
//! `MEMORY.md` holds the agent's notes (environment facts, conventions, lessons). `USER.md`
//! holds what it knows about the user. Entries are separated by `"\n§\n"`. Both files are
//! bounded in characters (Unicode scalar values, as Python's `len`): the limit is what forces
//! the agent to consolidate instead of accumulate.
//!
//! The snapshot rule: a session's system prompt holds memory as it was when the session
//! started ([`MemoryStore::new`] or [`MemoryStore::reload`]). Writes reach disk at once but do
//! not change [`MemoryStore::render_for_prompt`], because a changing system prompt would
//! invalidate the provider's prompt cache on every write. The tool always sees live state.
//!
//! Writes are atomic (temp file + rename) and serialised by an exclusive lock on
//! `<dir>/.lock`, across threads and processes, with a read of the live file inside the lock,
//! so two sessions never lose each other's entries.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

use crate::lock::FileLock;
use crate::threats;

pub const ENTRY_DELIMITER: &str = "\n§\n";
pub const DEFAULT_MEMORY_CHAR_LIMIT: usize = 2200;
pub const DEFAULT_USER_CHAR_LIMIT: usize = 1375;

/// Which memory file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryTarget {
    /// MEMORY.md: what the agent learned (environment, conventions, lessons).
    Memory,
    /// USER.md: who the user is and how they like to work.
    User,
}

impl MemoryTarget {
    pub const ALL: [MemoryTarget; 2] = [MemoryTarget::Memory, MemoryTarget::User];

    /// The tool's name for it: `"memory"` or `"user"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryTarget::Memory => "memory",
            MemoryTarget::User => "user",
        }
    }

    pub fn parse(name: &str) -> Option<MemoryTarget> {
        match name {
            "memory" => Some(MemoryTarget::Memory),
            "user" => Some(MemoryTarget::User),
            _ => None,
        }
    }

    pub fn file_name(&self) -> &'static str {
        match self {
            MemoryTarget::Memory => "MEMORY.md",
            MemoryTarget::User => "USER.md",
        }
    }

    pub fn heading(&self) -> &'static str {
        match self {
            MemoryTarget::Memory => "MEMORY (your personal notes)",
            MemoryTarget::User => "USER PROFILE (who the user is)",
        }
    }

    fn index(&self) -> usize {
        match self {
            MemoryTarget::Memory => 0,
            MemoryTarget::User => 1,
        }
    }
}

/// The result of a write, shaped like the Python store's dict (and serialised the same way,
/// keys in the same order), so the tool can return it to the model as is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryOutcome {
    pub success: bool,
    pub target: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For an ambiguous `old_text`: the entries it matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<String>>,
    /// `"62% — 1,364/2,200 chars"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
}

impl MemoryOutcome {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Error text for the model: the error, then what it needs to act on it (the matching
    /// entries, or the current ones when the store is full).
    fn error_text(&self) -> String {
        let mut text = self.error.clone().unwrap_or_default();
        if let Some(matches) = &self.matches {
            text.push_str("\n\nMatching entries:\n");
            text.push_str(&matches.join(ENTRY_DELIMITER));
        } else if let Some(entries) = self.entries.as_ref().filter(|e| !e.is_empty()) {
            text.push_str("\n\nCurrent entries:\n");
            text.push_str(&entries.join(ENTRY_DELIMITER));
        }
        text
    }

    fn into_result(self) -> Result<String, String> {
        if self.success { Ok(self.to_json()) } else { Err(self.error_text()) }
    }
}

type FileKey = (u64, i128, u64);
type CacheSlot = Option<(FileKey, Vec<String>)>;

/// The two bounded memory files under `<home>/memories/` (entries separated by "\n§\n").
pub struct MemoryStore {
    dir: PathBuf,
    limits: [usize; 2],
    snapshot: Mutex<[Vec<String>; 2]>,
    /// Parsed entries per file, keyed by (inode, mtime ns, size): recall reads the live files
    /// before every turn, and a stat is far cheaper than a read. Writes are renames (a new
    /// inode), so a same-size rewrite inside one mtime tick is never taken for the cache.
    cache: Mutex<[CacheSlot; 2]>,
    /// Whose `pre_memory_write` hooks guard writes: the home holding `memories/`.
    hook_home: Option<PathBuf>,
}

/// Ask the `pre_memory_write` guards of `home` whether a write may happen; their reason when
/// it may not. The hook is fail-closed: a guard that failed or timed out arrives as a block.
/// `target` is `memory`, `user` or `vault`.
pub fn memory_write_guard(
    home: &Path,
    action: &str,
    target: &str,
    content: &str,
    old_text: &str,
) -> Option<String> {
    use serde_json::{Value, json};
    let args = clite_core::hooks::hook_args([
        ("action", json!(action)),
        ("target", json!(target)),
        ("content", json!(content)),
        ("old_text", json!(old_text)),
    ]);
    clite_core::hooks::invoke_hook(home, "pre_memory_write", args).into_iter().find_map(|directive| {
        (directive.get("action").and_then(Value::as_str) == Some("block")).then(|| {
            directive
                .get("message")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or("A plugin blocked this memory write.")
                .to_string()
        })
    })
}

impl MemoryStore {
    pub fn new(dir: &Path, memory_char_limit: usize, user_char_limit: usize) -> Self {
        let store = MemoryStore {
            dir: dir.to_path_buf(),
            limits: [memory_char_limit, user_char_limit],
            snapshot: Mutex::new([Vec::new(), Vec::new()]),
            cache: Mutex::new([None, None]),
            hook_home: dir.parent().map(Path::to_path_buf),
        };
        store.reload();
        store
    }

    /// Whose `pre_memory_write` hooks guard writes (`None`: none). Default: `dir`'s parent.
    pub fn with_hook_home(mut self, home: Option<PathBuf>) -> Self {
        self.hook_home = home;
        self
    }

    fn guard(&self, action: &str, target: MemoryTarget, content: &str, old_text: &str) -> Option<String> {
        let home = self.hook_home.as_ref()?;
        memory_write_guard(home, action, target.as_str(), content, old_text)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, target: MemoryTarget) -> PathBuf {
        self.dir.join(target.file_name())
    }

    pub fn limit(&self, target: MemoryTarget) -> usize {
        self.limits[target.index()]
    }

    // ── reading ──────────────────────────────────────────────────────────────────────────

    fn file_key(meta: &std::fs::Metadata) -> FileKey {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                meta.ino(),
                i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
                meta.size(),
            )
        }
        #[cfg(not(unix))]
        {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128);
            (0, mtime, meta.len())
        }
    }

    fn read(&self, target: MemoryTarget) -> Vec<String> {
        let path = self.path(target);
        let slot = target.index();
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(meta) = std::fs::metadata(&path) else {
            cache[slot] = None;
            return Vec::new();
        };
        let key = Self::file_key(&meta);
        if let Some((_, entries)) = cache[slot].as_ref().filter(|(cached, _)| *cached == key) {
            return entries.clone();
        }
        let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
        let entries = parse_entries(&text);
        cache[slot] = Some((key, entries.clone()));
        entries
    }

    /// Take the snapshot the system prompt uses for the rest of the session.
    pub fn reload(&self) {
        let fresh = [self.read(MemoryTarget::Memory), self.read(MemoryTarget::User)];
        *self.snapshot.lock().unwrap_or_else(|p| p.into_inner()) = fresh;
    }

    /// Live entries, straight from disk (another session may have written since).
    pub fn entries(&self, target: MemoryTarget) -> Vec<String> {
        self.read(target)
    }

    /// The entries frozen into this session's system prompt.
    pub fn snapshot(&self, target: MemoryTarget) -> Vec<String> {
        self.snapshot.lock().unwrap_or_else(|p| p.into_inner())[target.index()].clone()
    }

    /// The frozen snapshot of one file as a prompt block; `""` when it is empty.
    pub fn format_for_system_prompt(&self, target: MemoryTarget) -> String {
        let entries = self.snapshot(target);
        if entries.is_empty() {
            return String::new();
        }
        let body = entries.join(ENTRY_DELIMITER);
        let used = body.chars().count();
        let limit = self.limit(target);
        // One compact header line: this block is sent with every request of the session.
        format!("## {} [{}% of {} chars]\n{body}", target.heading(), percent(used, limit), thousands(limit))
    }

    /// The block for the system prompt (both files with usage headers), empty when empty.
    pub fn render_for_prompt(&self) -> String {
        MemoryTarget::ALL
            .iter()
            .map(|t| self.format_for_system_prompt(*t))
            .filter(|block| !block.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// `"62% — 1,364/2,200 chars"` for the live file.
    pub fn usage(&self, target: MemoryTarget) -> String {
        self.usage_of(target, &self.entries(target))
    }

    fn usage_of(&self, target: MemoryTarget, entries: &[String]) -> String {
        let used = joined_len(entries);
        let limit = self.limit(target);
        format!("{}% — {}/{} chars", percent(used, limit), thousands(used), thousands(limit))
    }

    // ── writing ──────────────────────────────────────────────────────────────────────────

    fn write(&self, target: MemoryTarget, entries: &[String]) -> std::io::Result<()> {
        let mut text = entries.join(ENTRY_DELIMITER);
        if !entries.is_empty() {
            text.push('\n');
        }
        clite_core::io::atomic_write(&self.path(target), text.as_bytes())
    }

    fn lock(&self) -> std::io::Result<FileLock> {
        FileLock::acquire(&self.dir.join(".lock"))
    }

    fn ok(&self, target: MemoryTarget, entries: Vec<String>, message: &str) -> MemoryOutcome {
        MemoryOutcome {
            success: true,
            target: target.as_str(),
            message: Some(message.to_string()),
            error: None,
            matches: None,
            usage: Some(self.usage_of(target, &entries)),
            entries: Some(entries),
        }
    }

    fn fail(target: MemoryTarget, error: impl Into<String>, entries: Option<Vec<String>>) -> MemoryOutcome {
        MemoryOutcome {
            success: false,
            target: target.as_str(),
            message: None,
            error: Some(error.into()),
            matches: None,
            entries,
            usage: None,
        }
    }

    fn io_failure(target: MemoryTarget, err: std::io::Error) -> MemoryOutcome {
        Self::fail(target, format!("Could not write memory: {err}"), None)
    }

    fn scan(content: &str) -> Option<String> {
        let found = threats::scan_text(content);
        (!found.is_empty()).then(|| {
            format!(
                "Rejected by the security scan ({}). Memory is injected into the system prompt.",
                threats::describe(&found)
            )
        })
    }

    /// The index of the one entry containing `old_text`, or the outcome that says why not.
    fn locate(target: MemoryTarget, entries: &[String], old_text: &str) -> Result<usize, Box<MemoryOutcome>> {
        let needle = old_text.trim();
        if needle.is_empty() {
            return Err(Box::new(Self::fail(
                target,
                "old_text is required: a short unique substring of the entry.",
                Some(entries.to_vec()),
            )));
        }
        let matches: Vec<usize> = (0..entries.len()).filter(|&i| entries[i].contains(needle)).collect();
        match matches.as_slice() {
            [] => Err(Box::new(Self::fail(
                target,
                format!("No entry contains {}.", py_repr(needle)),
                Some(entries.to_vec()),
            ))),
            [one] => Ok(*one),
            many => {
                let mut outcome = Self::fail(
                    target,
                    format!(
                        "{} entries contain {}. Use a more specific substring.",
                        many.len(),
                        py_repr(needle)
                    ),
                    None,
                );
                outcome.matches = Some(many.iter().map(|&i| entries[i].clone()).collect());
                Err(Box::new(outcome))
            }
        }
    }

    /// Add an entry, with the full structured outcome.
    pub fn add_detailed(&self, target: MemoryTarget, content: &str) -> MemoryOutcome {
        let content = content.trim();
        if content.is_empty() {
            return Self::fail(target, "content is required", None);
        }
        if let Some(rejected) = Self::scan(content) {
            return Self::fail(target, rejected, None);
        }
        if let Some(blocked) = self.guard("add", target, content, "") {
            return Self::fail(target, blocked, None);
        }
        let _guard = match self.lock() {
            Ok(guard) => guard,
            Err(err) => return Self::io_failure(target, err),
        };
        let entries = self.read(target);
        if entries.iter().any(|e| e == content) {
            return self.ok(target, entries, "That entry already exists; nothing added.");
        }
        let mut updated = entries.clone();
        updated.push(content.to_string());
        let (size, limit) = (joined_len(&updated), self.limit(target));
        if size > limit {
            return Self::fail(
                target,
                format!(
                    "Adding this would use {} of {} chars. Replace or remove existing entries first: merge \
                     related ones and drop what is no longer true.",
                    thousands(size),
                    thousands(limit)
                ),
                Some(entries),
            );
        }
        if let Err(err) = self.write(target, &updated) {
            return Self::io_failure(target, err);
        }
        self.ok(target, updated, "Entry added.")
    }

    /// Replace the single entry containing `old_text`, with the full structured outcome.
    pub fn replace_detailed(&self, target: MemoryTarget, old_text: &str, content: &str) -> MemoryOutcome {
        let content = content.trim();
        if content.is_empty() {
            return Self::fail(target, "content is required; use action='remove' to delete an entry", None);
        }
        if let Some(rejected) = Self::scan(content) {
            return Self::fail(target, rejected, None);
        }
        if let Some(blocked) = self.guard("replace", target, content, old_text) {
            return Self::fail(target, blocked, None);
        }
        let _guard = match self.lock() {
            Ok(guard) => guard,
            Err(err) => return Self::io_failure(target, err),
        };
        let entries = self.read(target);
        let index = match Self::locate(target, &entries, old_text) {
            Ok(index) => index,
            Err(outcome) => return *outcome,
        };
        let mut updated = entries.clone();
        updated[index] = content.to_string();
        let (size, limit) = (joined_len(&updated), self.limit(target));
        if size > limit {
            return Self::fail(
                target,
                format!(
                    "The replacement would use {} of {} chars. Shorten it.",
                    thousands(size),
                    thousands(limit)
                ),
                Some(entries),
            );
        }
        if let Err(err) = self.write(target, &updated) {
            return Self::io_failure(target, err);
        }
        self.ok(target, updated, "Entry replaced.")
    }

    /// Remove the single entry containing `old_text`, with the full structured outcome.
    pub fn remove_detailed(&self, target: MemoryTarget, old_text: &str) -> MemoryOutcome {
        if let Some(blocked) = self.guard("remove", target, "", old_text) {
            return Self::fail(target, blocked, None);
        }
        let _guard = match self.lock() {
            Ok(guard) => guard,
            Err(err) => return Self::io_failure(target, err),
        };
        let entries = self.read(target);
        let index = match Self::locate(target, &entries, old_text) {
            Ok(index) => index,
            Err(outcome) => return *outcome,
        };
        let mut updated = entries;
        updated.remove(index);
        if let Err(err) = self.write(target, &updated) {
            return Self::io_failure(target, err);
        }
        self.ok(target, updated, "Entry removed.")
    }

    /// Add an entry; Err with a message the model can act on when over the limit or a duplicate.
    ///
    /// `Ok` is the outcome as JSON (`{"success": true, "target", "message", "entries",
    /// "usage"}`), what the tool returns to the model. An exact duplicate is not an error: it
    /// is `Ok` with the message "That entry already exists; nothing added." (as the Python
    /// build). `Err` is the error text followed by the entries the model needs to act on it.
    pub fn add(&self, target: MemoryTarget, content: &str) -> Result<String, String> {
        self.add_detailed(target, content).into_result()
    }

    /// Replace the single entry containing `old_text`.
    pub fn replace(&self, target: MemoryTarget, old_text: &str, content: &str) -> Result<String, String> {
        self.replace_detailed(target, old_text, content).into_result()
    }

    /// Remove the single entry containing `old_text`.
    pub fn remove(&self, target: MemoryTarget, old_text: &str) -> Result<String, String> {
        self.remove_detailed(target, old_text).into_result()
    }
}

fn parse_entries(text: &str) -> Vec<String> {
    text.split(ENTRY_DELIMITER).map(str::trim).filter(|e| !e.is_empty()).map(str::to_string).collect()
}

fn joined_len(entries: &[String]) -> usize {
    let delimiter = ENTRY_DELIMITER.chars().count();
    entries.iter().map(|e| e.chars().count()).sum::<usize>() + delimiter * entries.len().saturating_sub(1)
}

/// `round(used * 100 / limit)` with Python's round-half-to-even.
fn percent(used: usize, limit: usize) -> i64 {
    if limit == 0 {
        return if used == 0 { 0 } else { 100 };
    }
    let exact = used as f64 * 100.0 / limit as f64;
    let floor = exact.floor();
    let rounded = if exact - floor == 0.5 {
        // A tie goes to the even neighbour.
        if floor % 2.0 == 0.0 { floor } else { floor + 1.0 }
    } else {
        exact.round()
    };
    rounded as i64
}

/// `f"{n:,}"`.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let first = match digits.len() % 3 {
        0 => 3,
        r => r,
    };
    let mut out = digits[..first].to_string();
    for chunk in digits.as_bytes()[first..].chunks(3) {
        out.push(',');
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    out
}

/// Python's `repr()` of a string, as the error messages quote `old_text` with `{!r}`.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_match_python() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1364), "1,364");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(percent(1364, 2200), 62);
        assert_eq!(percent(1, 8), 12); // 12.5 rounds to even
        assert_eq!(percent(3, 8), 38); // 37.5 rounds to even
        assert_eq!(py_repr("dark mode"), "'dark mode'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("x\ny"), "'x\\ny'");
    }

    #[test]
    fn pre_memory_write_guards_the_files() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = MemoryStore::new(&home.join("memories"), 2200, 1375);
        let bus = clite_core::hooks::bus_for(&home);
        let id = bus
            .register(
                "pre_memory_write",
                "guard",
                "no-cats",
                Arc::new(|args: &clite_core::hooks::HookArgs| {
                    let text = format!(
                        "{}{}",
                        args["content"].as_str().unwrap_or(""),
                        args["old_text"].as_str().unwrap_or("")
                    );
                    Ok(text
                        .contains("cat")
                        .then(|| serde_json::json!({"action": "block", "message": "no cats"})))
                }),
            )
            .unwrap();
        assert!(store.add(MemoryTarget::User, "Has a dog").is_ok());
        assert!(store.add(MemoryTarget::User, "Has a cat").unwrap_err().contains("no cats"));
        assert!(store.replace(MemoryTarget::User, "dog", "Has a cat").unwrap_err().contains("no cats"));
        bus.unregister(id);
        let id = bus
            .register(
                "pre_memory_write",
                "guard",
                "broken",
                Arc::new(|_: &clite_core::hooks::HookArgs| Err("crashed".into())),
            )
            .unwrap();
        assert!(store.remove(MemoryTarget::User, "dog").unwrap_err().contains("crashed"));
        assert_eq!(store.entries(MemoryTarget::User), vec!["Has a dog"]);
        bus.unregister(id);
        assert!(store.remove(MemoryTarget::User, "dog").is_ok());
        // No hook home: nothing is asked.
        let free = MemoryStore::new(&home.join("memories"), 2200, 1375).with_hook_home(None);
        assert!(free.add(MemoryTarget::User, "Has a cat").is_ok());
    }

    #[test]
    fn entries_parse_trimmed_and_non_empty() {
        assert_eq!(parse_entries("a\n§\n\n§\n b \n"), vec!["a", "b"]);
        assert_eq!(joined_len(&["ab".into(), "c".into()]), 2 + 3 + 1);
    }
}
