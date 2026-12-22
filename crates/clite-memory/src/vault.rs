//! The memory vault: structured long-term memory with hybrid search (port of
//! `agent/memory/vault.py`).
//!
//! `MEMORY.md`/`USER.md` stay what they are: a few thousand characters the model curates and
//! reads every turn. The vault holds everything that does not fit there, as separate items:
//!
//! * `fact`: something true about the user, their environment or their work;
//! * `episode`: a one or two sentence summary of a past session;
//! * `lesson`: what a task learned (what worked, what failed), and the user's corrections;
//! * `open_loop`: something promised or left for later in a conversation.
//!
//! Each item keeps where it came from (`source`), how sure we are (`confidence`), when it was
//! last used, and a status (`active`, `superseded`, `ended`, `forgotten`): nothing is deleted
//! outright. Who said a fact (`origin`) and when it holds (`valid_from`/`valid_to`) make it
//! trustworthy over months: a conclusion never replaces what the user said, and a change
//! closes the old fact instead of overwriting it.
//!
//! The file is `<home>/memories/vault.sqlite3`, with the same schema as the Python build, so
//! either build reads the other's vault.
//!
//! Search is hybrid: FTS5 keyword search over the query's words and their concept-group
//! relatives, vector search in every embedding space the vault has vectors for (the built-in
//! hashing space always, a provider's space when one is configured), merged with reciprocal
//! rank fusion; weak matches are dropped.
//!
//! Before an item is stored its text is passed through the redactor the caller installed
//! ([`MemoryVault::with_redactor`]), scanned for prompt-injection patterns, and offered to the
//! `pre_memory_write` hook (fail-closed) with `target: "vault"`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use once_cell::sync::Lazy;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use sha1::{Digest, Sha1};

use clite_core::CancellationToken;
use clite_providers::embeddings::{
    HashingEmbedder, ProviderEmbedder, Vector, quantize, reciprocal_rank_fusion,
};
use clite_state::threats;

use crate::concepts::query_terms;
use crate::keywords::extract_keywords;

pub const KINDS: &[&str] = &["fact", "episode", "lesson", "open_loop"];
/// Who a fact comes from, most authoritative first. "" is an item written before origins existed.
pub const ORIGINS: &[&str] = &["user_confirmed", "user_said", "observed", "inferred", "web"];
const USER_ORIGINS: &[&str] = &["user_confirmed", "user_said"];
/// Statuses a search over the past also looks at.
pub const PAST: &[&str] = &["superseded", "ended"];
pub const MAX_TEXT: usize = 1000;
pub const VAULT_FILENAME: &str = "vault.sqlite3";
/// Below these a vector match is noise, not a memory about the query.
const MIN_COSINE_HASH: f64 = 0.22;
const MIN_COSINE_PROVIDER: f64 = 0.40;
/// A new fact this close to an existing one is the same fact, said again.
const DUPLICATE_COSINE: f64 = 0.92;
const Q: f64 = 16129.0; // 127 * 127

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    norm_hash TEXT NOT NULL,
    entity TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 0.7,
    status TEXT NOT NULL DEFAULT 'active',
    superseded_by INTEGER,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    last_used_at REAL,
    use_count INTEGER NOT NULL DEFAULT 0,
    origin TEXT NOT NULL DEFAULT '',
    valid_from REAL,
    valid_to REAL
);
CREATE INDEX IF NOT EXISTS idx_items_status ON items(status, kind);
CREATE INDEX IF NOT EXISTS idx_items_norm ON items(norm_hash);
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(text, entity, tags, content='items', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
    INSERT INTO items_fts(rowid, text, entity, tags) VALUES (new.id, new.text, new.entity, new.tags);
END;
CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, text, entity, tags) VALUES ('delete', old.id, old.text, old.entity, old.tags);
END;
CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE OF text, entity, tags ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, text, entity, tags) VALUES ('delete', old.id, old.text, old.entity, old.tags);
    INSERT INTO items_fts(rowid, text, entity, tags) VALUES (new.id, new.text, new.entity, new.tags);
END;
CREATE TABLE IF NOT EXISTS vectors (
    item_id INTEGER NOT NULL,
    space TEXT NOT NULL,
    blob BLOB NOT NULL,
    PRIMARY KEY (item_id, space)
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";
/// Columns added after the first release: a vault from then gets them on open.
const ADDED_COLUMNS: &[(&str, &str)] =
    &[("origin", "TEXT NOT NULL DEFAULT ''"), ("valid_from", "REAL"), ("valid_to", "REAL")];

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct VaultError(pub String);

fn verr<T>(message: impl Into<String>) -> Result<T, VaultError> {
    Err(VaultError(message.into()))
}

impl From<rusqlite::Error> for VaultError {
    fn from(e: rusqlite::Error) -> Self {
        VaultError(format!("memory vault: {e}"))
    }
}

pub type Redactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct Item {
    pub id: i64,
    pub kind: String,
    pub text: String,
    pub entity: String,
    pub tags: String,
    pub source: String,
    pub confidence: f64,
    pub status: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub last_used_at: Option<f64>,
    pub use_count: i64,
    pub score: f64,
    pub origin: String,
    pub valid_from: Option<f64>,
    pub valid_to: Option<f64>,
    pub superseded_by: Option<i64>,
}

impl Item {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Item> {
        Ok(Item {
            id: row.get("id")?,
            kind: row.get("kind")?,
            text: row.get("text")?,
            entity: row.get("entity")?,
            tags: row.get("tags")?,
            source: row.get("source")?,
            confidence: row.get("confidence")?,
            status: row.get("status")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
            last_used_at: row.get("last_used_at")?,
            use_count: row.get("use_count")?,
            score: 0.0,
            origin: row.get("origin")?,
            valid_from: row.get("valid_from")?,
            valid_to: row.get("valid_to")?,
            superseded_by: row.get("superseded_by")?,
        })
    }

    pub fn said_by_user(&self) -> bool {
        USER_ORIGINS.contains(&self.origin.as_str())
    }
}

pub fn origin_rank(origin: &str) -> i32 {
    match origin {
        "user_confirmed" => 4,
        "user_said" => 3,
        "observed" => 2,
        "inferred" | "" => 1,
        "web" => 0,
        _ => 1,
    }
}

pub(crate) fn check_origin(origin: &str) -> Result<String, VaultError> {
    let origin = origin.trim();
    if !origin.is_empty() && !ORIGINS.contains(&origin) {
        return verr(format!("origin must be one of {}", ORIGINS.join(", ")));
    }
    Ok(origin.to_string())
}

static NON_WORD: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\w\s]").unwrap());

pub(crate) fn normalize(text: &str) -> String {
    NON_WORD.replace_all(&text.to_lowercase(), "").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm_hash(text: &str) -> String {
    let digest = Sha1::digest(normalize(text).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn truncate_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn to_i8(blob: &[u8]) -> Vec<i8> {
    blob.iter().map(|b| *b as i8).collect()
}

fn dot(a: &[i8], b: &[i8]) -> i64 {
    a.iter().zip(b).map(|(x, y)| i64::from(*x) * i64::from(*y)).sum()
}

/// What to store with [`MemoryVault::add`].
#[derive(Debug, Clone)]
pub struct NewItem {
    pub kind: String,
    pub text: String,
    pub entity: String,
    pub tags: Vec<String>,
    pub source: String,
    pub confidence: f64,
    pub origin: String,
    pub valid_from: Option<f64>,
    pub now: Option<f64>,
}

impl NewItem {
    pub fn new(kind: &str, text: &str) -> Self {
        NewItem {
            kind: kind.to_string(),
            text: text.to_string(),
            entity: String::new(),
            tags: Vec::new(),
            source: String::new(),
            confidence: 0.7,
            origin: String::new(),
            valid_from: None,
            now: None,
        }
    }
    pub fn entity(mut self, entity: &str) -> Self {
        self.entity = entity.to_string();
        self
    }
    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.tags = tags.iter().map(|t| t.to_string()).collect();
        self
    }
    pub fn source(mut self, source: &str) -> Self {
        self.source = source.to_string();
        self
    }
    pub fn confidence(mut self, confidence: f64) -> Self {
        self.confidence = confidence;
        self
    }
    pub fn origin(mut self, origin: &str) -> Self {
        self.origin = origin.to_string();
        self
    }
    pub fn valid_from(mut self, when: f64) -> Self {
        self.valid_from = Some(when);
        self
    }
    pub fn at(mut self, now: f64) -> Self {
        self.now = Some(now);
        self
    }
}

/// How to search: which kinds, how many, and whether the past counts.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub kinds: Vec<String>,
    pub limit: usize,
    pub include_past: bool,
}

impl SearchOptions {
    pub fn new(limit: usize) -> Self {
        SearchOptions { kinds: Vec::new(), limit, include_past: false }
    }
    pub fn kinds(mut self, kinds: &[&str]) -> Self {
        self.kinds = kinds.iter().map(|k| k.to_string()).collect();
        self
    }
    pub fn past(mut self, include_past: bool) -> Self {
        self.include_past = include_past;
        self
    }
}

/// The columns an older vault lacks, with their declarations.
fn missing_columns(conn: &Connection) -> rusqlite::Result<Vec<(&'static str, &'static str)>> {
    let mut stmt = conn.prepare("PRAGMA table_info(items)")?;
    let present: HashSet<String> = stmt.query_map([], |r| r.get(1))?.collect::<rusqlite::Result<_>>()?;
    Ok(ADDED_COLUMNS.iter().copied().filter(|(column, _)| !present.contains(*column)).collect())
}

type Rows = Arc<Vec<(i64, Vec<i8>)>>;

/// One SQLite file per home (`memories/vault.sqlite3`), shared by every session.
pub struct MemoryVault {
    pub path: PathBuf,
    conn: Mutex<Connection>,
    hasher: HashingEmbedder,
    /// space|statuses -> (data version, rows); rebuilt when the table changes.
    cache: Mutex<HashMap<String, (i64, Rows)>>,
    redactor: Option<Redactor>,
    hook_home: Option<PathBuf>,
}

impl std::fmt::Debug for MemoryVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryVault").field("path", &self.path).finish()
    }
}

impl MemoryVault {
    /// Open (or create) the vault at `path` with the built-in embedder of `hash_dimensions`
    /// (256 in the default config). The hooks of the home two levels up
    /// (`<home>/memories/vault.sqlite3`) guard its writes.
    pub fn open(path: &Path, hash_dimensions: usize) -> Result<Self, VaultError> {
        let mut conn =
            clite_state::sqlite::open(path).map_err(|e| VaultError(format!("memory vault: {e:#}")))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(crate::graph::SCHEMA)?;
        if !missing_columns(&conn)?.is_empty() {
            // Looked up again inside the write lock: another process may be adding them too.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (column, declaration) in missing_columns(&tx)? {
                tx.execute_batch(&format!("ALTER TABLE items ADD COLUMN {column} {declaration}"))?;
            }
            tx.commit()?;
        }
        let hook_home = path.parent().and_then(Path::parent).map(Path::to_path_buf);
        Ok(MemoryVault {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
            hasher: HashingEmbedder::new(hash_dimensions),
            cache: Mutex::new(HashMap::new()),
            redactor: None,
            hook_home,
        })
    }

    /// The vault of a home: `<memories_dir>/vault.sqlite3`.
    pub fn open_in(memories_dir: &Path, hash_dimensions: usize) -> Result<Self, VaultError> {
        Self::open(&memories_dir.join(VAULT_FILENAME), hash_dimensions)
    }

    /// Run every stored text through `redact` first (credentials never reach the vault).
    pub fn with_redactor(mut self, redact: Redactor) -> Self {
        self.redactor = Some(redact);
        self
    }

    /// Whose `pre_memory_write` hooks guard writes (`None`: none).
    pub fn with_hook_home(mut self, home: Option<PathBuf>) -> Self {
        self.hook_home = home;
        self
    }

    /// The directory holding the vault (where `concepts.txt` is looked up).
    pub fn dir(&self) -> Option<&Path> {
        self.path.parent()
    }

    pub fn hash_space(&self) -> &str {
        &self.hasher.space
    }

    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        match &self.redactor {
            Some(redact) => redact(text),
            None => text.to_string(),
        }
    }

    /// Ask `pre_memory_write` guards; their reason when the write may not happen.
    pub(crate) fn write_guard(&self, action: &str, content: &str, old_text: &str) -> Option<String> {
        let home = self.hook_home.as_ref()?;
        crate::guard::memory_write_guard(home, action, "vault", content, old_text)
    }

    /// Run `f` inside one transaction: committed when it returns Ok, rolled back otherwise,
    /// so a write that failed halfway (an item inserted, its vector not) never stays.
    pub(crate) fn write<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, VaultError>,
    ) -> Result<T, VaultError> {
        let mut conn = self.conn();
        // Immediate: one that reads first and then writes would fail, without waiting, whenever
        // another process wrote in between.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ── writing ──────────────────────────────────────────────────────────────────────────

    /// Store an item; `(id, created)`. The same fact said again updates the old one (and
    /// takes the stronger origin: a conclusion the user later says becomes theirs).
    pub fn add(&self, new: NewItem) -> Result<(i64, bool), VaultError> {
        if !KINDS.contains(&new.kind.as_str()) {
            return verr(format!("kind must be one of {}", KINDS.join(", ")));
        }
        let origin = check_origin(&new.origin)?;
        if origin == "web" && new.entity.trim().eq_ignore_ascii_case("user") {
            return verr("a web page is never a fact about the user");
        }
        let text = truncate_chars(&collapse(&self.redact(&new.text)), MAX_TEXT);
        if text.is_empty() {
            return verr("text is required");
        }
        let found = threats::scan_text(&text);
        if !found.is_empty() {
            // Vault items are injected into prompts; held to the same bar as MEMORY.md.
            return verr(format!("rejected by the security scan ({})", threats::describe(&found)));
        }
        let tags = self.redact(&new.tags.join(" "));
        if let Some(reason) = self.write_guard("add", &text, "") {
            return verr(reason);
        }
        let current = new.now.unwrap_or_else(now);
        let vector = self.hasher.embed(&text);
        let probe = to_i8(&quantize(&vector));
        let kind = new.kind.clone();
        self.write(|conn| {
            // Looked up in the same transaction: somebody else may be storing it right now.
            if let Some(duplicate) = self.find_duplicate(conn, &kind, &text, &probe)? {
                conn.execute(
                    "UPDATE items SET updated_at = ?1, confidence = MIN(1.0, MAX(confidence, ?2) + 0.05) WHERE id = ?3",
                    params![current, new.confidence, duplicate],
                )?;
                let held: String =
                    conn.query_row("SELECT origin FROM items WHERE id = ?1", [duplicate], |r| r.get(0))?;
                if !origin.is_empty() && origin_rank(&origin) > origin_rank(&held) {
                    conn.execute("UPDATE items SET origin = ?1 WHERE id = ?2", params![origin, duplicate])?;
                }
                return Ok((duplicate, false));
            }
            let valid_from =
                if kind == "fact" { Some(new.valid_from.unwrap_or(current)) } else { None };
            conn.execute(
                "INSERT INTO items (kind, text, norm_hash, entity, tags, source, confidence, created_at, \
                 updated_at, origin, valid_from) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    kind,
                    text,
                    norm_hash(&text),
                    truncate_chars(new.entity.trim(), 80),
                    truncate_chars(&tags, 200),
                    truncate_chars(&new.source, 120),
                    new.confidence,
                    current,
                    current,
                    origin,
                    valid_from,
                ],
            )?;
            let item_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO vectors (item_id, space, blob) VALUES (?1, ?2, ?3)",
                params![item_id, self.hasher.space, quantize(&vector)],
            )?;
            Ok((item_id, true))
        })
    }

    fn find_duplicate(
        &self,
        conn: &Connection,
        kind: &str,
        text: &str,
        probe: &[i8],
    ) -> Result<Option<i64>, VaultError> {
        let row: Option<i64> = conn
            .query_row(
                "SELECT id FROM items WHERE norm_hash = ?1 AND kind = ?2 AND status = 'active'",
                params![norm_hash(text), kind],
                |r| r.get(0),
            )
            .optional()?;
        if row.is_some() {
            return Ok(row);
        }
        let rows = self.rows_locked(conn, &self.hasher.space, &["active"])?;
        let mut best = 0.0;
        let mut best_id = None;
        for (item_id, row_vector) in rows.iter() {
            let score = dot(probe, row_vector) as f64 / Q;
            if score > best {
                best = score;
                best_id = Some(*item_id);
            }
        }
        if let Some(best_id) = best_id
            && best >= DUPLICATE_COSINE
        {
            let same_kind: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM items WHERE id = ?1 AND kind = ?2 AND status = 'active'",
                    params![best_id, kind],
                    |r| r.get(0),
                )
                .optional()?;
            return Ok(same_kind.map(|_| best_id));
        }
        Ok(None)
    }

    /// What the user said is changed only by the user (or a tool that shows it changed).
    fn may_change(old: &Item, origin: &str) -> Result<(), VaultError> {
        if old.said_by_user() && origin_rank(origin) < origin_rank("observed") {
            let who = if origin.is_empty() { "conclusion" } else { origin };
            return verr(format!("item {} is what the user said; a {who} does not replace it", old.id));
        }
        Ok(())
    }

    /// The item changed: the new text holds from `since` (default now), the old one held until
    /// then and stays as history. Refused when a weaker origin would replace what the user said.
    pub fn supersede(
        &self,
        item_id: i64,
        text: &str,
        source: &str,
        origin: &str,
        since: Option<f64>,
        now_at: Option<f64>,
    ) -> Result<i64, VaultError> {
        let Some(old) = self.get(item_id) else { return verr(format!("no item {item_id}")) };
        let origin = match check_origin(origin)? {
            o if o.is_empty() => old.origin.clone(),
            o => o,
        };
        Self::may_change(&old, &origin)?;
        let current = now_at.unwrap_or_else(now);
        let changed_at = since.unwrap_or(current);
        let tags: Vec<&str> = old.tags.split_whitespace().collect();
        let mut new = NewItem::new(&old.kind, text)
            .entity(&old.entity)
            .tags(&tags)
            .source(if source.is_empty() { &old.source } else { source })
            .origin(&origin)
            .valid_from(changed_at)
            .at(current);
        new.tags = tags.iter().map(|t| t.to_string()).collect();
        let (new_id, _) = self.add(new)?;
        if new_id != item_id {
            self.write(|conn| {
                conn.execute(
                    "UPDATE items SET status = 'superseded', superseded_by = ?1, valid_to = COALESCE(valid_to, ?2) \
                     WHERE id = ?3",
                    params![new_id, changed_at, item_id],
                )?;
                Ok(())
            })?;
        }
        Ok(new_id)
    }

    /// The item stopped being true, with nothing in its place (a job left, a plan dropped).
    pub fn end(&self, item_id: i64, origin: &str, when: Option<f64>) -> Result<bool, VaultError> {
        let Some(old) = self.get(item_id).filter(|i| i.status == "active") else { return Ok(false) };
        Self::may_change(&old, &check_origin(origin)?)?;
        self.write(|conn| {
            let n = conn.execute(
                "UPDATE items SET status = 'ended', valid_to = ?1 WHERE id = ?2 AND status = 'active'",
                params![when.unwrap_or_else(now), item_id],
            )?;
            Ok(n > 0)
        })
    }

    /// The user confirmed the item still holds: it becomes theirs, and fresh.
    pub fn confirm(&self, item_id: i64, now_at: Option<f64>) -> Result<bool, VaultError> {
        let at = now_at.unwrap_or_else(now);
        self.write(|conn| {
            let n = conn.execute(
                "UPDATE items SET origin = 'user_confirmed', confidence = MIN(1.0, MAX(confidence, 0.9)), \
                 updated_at = ?1, last_used_at = ?1 WHERE id = ?2 AND status = 'active'",
                params![at, item_id],
            )?;
            Ok(n > 0)
        })
    }

    /// Facts relied on (`min_uses`) that nobody confirmed for `older_than_days`: worth asking
    /// whether they still hold.
    pub fn stale_facts(
        &self,
        min_uses: i64,
        older_than_days: f64,
        limit: usize,
        now_at: Option<f64>,
    ) -> Vec<Item> {
        let cutoff = now_at.unwrap_or_else(now) - older_than_days * 86400.0;
        self.query_items(
            "SELECT * FROM items WHERE kind = 'fact' AND status = 'active' AND use_count >= ?1 \
             AND updated_at < ?2 AND COALESCE(valid_from, created_at) < ?2 \
             ORDER BY use_count DESC, updated_at ASC LIMIT ?3",
            params![min_uses, cutoff, limit as i64],
        )
    }

    /// What the item replaced, most recent first (empty for an item that never changed).
    pub fn history(&self, item_id: i64, limit: usize) -> Vec<Item> {
        let conn = self.conn();
        let mut found = Vec::new();
        let mut current = item_id;
        while found.len() < limit {
            let row = conn
                .query_row(
                    "SELECT * FROM items WHERE superseded_by = ?1 ORDER BY id DESC LIMIT 1",
                    [current],
                    Item::from_row,
                )
                .optional()
                .ok()
                .flatten();
            let Some(item) = row else { break };
            current = item.id;
            found.push(item);
        }
        found
    }

    /// Soft delete: the item stays as history with status `forgotten`.
    pub fn forget(&self, item_id: i64) -> Result<bool, VaultError> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE items SET status = 'forgotten' WHERE id = ?1 AND status = 'active'",
                [item_id],
            )? > 0)
        })
    }

    /// The items were used (shown in a prompt).
    pub fn touch(&self, ids: &[i64], now_at: Option<f64>) -> Result<(), VaultError> {
        let at = now_at.unwrap_or_else(now);
        self.write(|conn| {
            let mut stmt =
                conn.prepare("UPDATE items SET last_used_at = ?1, use_count = use_count + 1 WHERE id = ?2")?;
            for id in ids {
                stmt.execute(params![at, id])?;
            }
            Ok(())
        })
    }

    /// Raise or lower how sure we are about items (kept within 0.05..1.0, never deleted here).
    pub fn adjust_confidence(&self, ids: &[i64], delta: f64) -> Result<(), VaultError> {
        self.write(|conn| {
            let mut stmt = conn.prepare(
                "UPDATE items SET confidence = MIN(1.0, MAX(0.05, confidence + ?1)) WHERE id = ?2",
            )?;
            for id in ids {
                stmt.execute(params![delta, id])?;
            }
            Ok(())
        })
    }

    /// Forget low-confidence items nobody has used for `days`. Lessons and episodes too.
    pub fn decay(&self, days: f64, below: f64, now_at: Option<f64>) -> Result<usize, VaultError> {
        let cutoff = now_at.unwrap_or_else(now) - days * 86400.0;
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE items SET status = 'forgotten' WHERE status = 'active' AND confidence < ?1 \
                 AND COALESCE(last_used_at, updated_at) < ?2",
                params![below, cutoff],
            )?)
        })
    }

    // ── provider vectors ─────────────────────────────────────────────────────────────────

    /// Whether any item has a vector in `space`.
    pub fn has_space(&self, space: &str) -> bool {
        self.conn()
            .query_row("SELECT 1 FROM vectors WHERE space = ?1 LIMIT 1", [space], |r| r.get::<_, i64>(0))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Compute vectors for active items that lack one in the provider's space (batched).
    /// A failure is logged and leaves the items to the built-in space.
    pub async fn embed_pending(
        &self,
        embedder: &mut ProviderEmbedder,
        limit: usize,
        cancel: &CancellationToken,
    ) -> usize {
        let space = embedder.space.clone();
        let rows: Vec<(i64, String)> = {
            let conn = self.conn();
            let Ok(mut stmt) = conn.prepare(
                "SELECT id, text FROM items WHERE status = 'active' AND id NOT IN \
                 (SELECT item_id FROM vectors WHERE space = ?1) LIMIT ?2",
            ) else {
                return 0;
            };
            stmt.query_map(params![space, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                .and_then(|rows| rows.collect())
                .unwrap_or_default()
        };
        if rows.is_empty() {
            return 0;
        }
        let texts: Vec<String> = rows.iter().map(|(_, t)| t.clone()).collect();
        let vectors = match embedder.embed_documents(&texts, cancel).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("embedding {} memory items in {space} failed: {e}", rows.len());
                return 0;
            }
        };
        // The space may name the size only once the first answer came back.
        let space = embedder.space.clone();
        let stored = self.write(|conn| {
            let mut stmt =
                conn.prepare("INSERT OR REPLACE INTO vectors (item_id, space, blob) VALUES (?1, ?2, ?3)")?;
            for ((id, _), vector) in rows.iter().zip(&vectors) {
                stmt.execute(params![id, space, quantize(vector)])?;
            }
            Ok(rows.len())
        });
        stored.unwrap_or(0)
    }

    // ── reading ──────────────────────────────────────────────────────────────────────────

    fn query_items<P: rusqlite::Params>(&self, sql: &str, params: P) -> Vec<Item> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        stmt.query_map(params, Item::from_row).and_then(|rows| rows.collect()).unwrap_or_default()
    }

    pub fn get(&self, item_id: i64) -> Option<Item> {
        Self::get_locked(&self.conn(), item_id)
    }

    fn get_locked(conn: &Connection, item_id: i64) -> Option<Item> {
        conn.query_row("SELECT * FROM items WHERE id = ?1", [item_id], Item::from_row)
            .optional()
            .ok()
            .flatten()
    }

    /// Items of a status (newest change first), optionally of some kinds only.
    pub fn items(&self, kinds: &[&str], status: &str, limit: usize) -> Vec<Item> {
        let mut sql = "SELECT * FROM items WHERE status = ?".to_string();
        let mut values: Vec<rusqlite::types::Value> = vec![status.to_string().into()];
        if !kinds.is_empty() {
            sql.push_str(&format!(" AND kind IN ({})", marks(kinds.len())));
            values.extend(kinds.iter().map(|k| k.to_string().into()));
        }
        sql.push_str(" ORDER BY updated_at DESC LIMIT ?");
        values.push((limit as i64).into());
        self.query_items(&sql, params_from_iter(values))
    }

    /// `kind:status` -> count.
    pub fn counts(&self) -> Vec<(String, i64)> {
        let conn = self.conn();
        let Ok(mut stmt) = conn
            .prepare("SELECT kind, status, COUNT(*) FROM items GROUP BY kind, status ORDER BY kind, status")
        else {
            return Vec::new();
        };
        stmt.query_map([], |r| {
            Ok((format!("{}:{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get(2)?))
        })
        .and_then(|rows| rows.collect())
        .unwrap_or_default()
    }

    fn data_version(conn: &Connection) -> i64 {
        let version: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap_or(0);
        let changes: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0)).unwrap_or(0);
        version * 1_000_000 + changes
    }

    fn rows_locked(&self, conn: &Connection, space: &str, statuses: &[&str]) -> Result<Rows, VaultError> {
        let version = Self::data_version(conn);
        let key = format!("{space}|{}", statuses.join(","));
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((v, rows)) = cache.get(&key)
            && *v == version
        {
            return Ok(rows.clone());
        }
        let sql = format!(
            "SELECT v.item_id, v.blob FROM vectors v JOIN items i ON i.id = v.item_id \
             WHERE v.space = ? AND i.status IN ({})",
            marks(statuses.len())
        );
        let mut values: Vec<String> = vec![space.to_string()];
        values.extend(statuses.iter().map(|s| s.to_string()));
        let mut stmt = conn.prepare(&sql)?;
        let loaded: Vec<(i64, Vec<i8>)> = stmt
            .query_map(params_from_iter(values), |r| {
                Ok((r.get::<_, i64>(0)?, to_i8(&r.get::<_, Vec<u8>>(1)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let rows = Arc::new(loaded);
        cache.insert(key, (version, rows.clone()));
        Ok(rows)
    }

    fn keyword_ranking(
        conn: &Connection,
        terms: &[String],
        kinds: &[String],
        depth: usize,
        statuses: &[&str],
    ) -> Vec<i64> {
        if terms.is_empty() {
            return Vec::new();
        }
        let query = clite_state::search::fts_query(&terms.join(" "), true, 4);
        if query.is_empty() {
            return Vec::new();
        }
        let mut sql = format!(
            "SELECT i.id FROM items_fts f JOIN items i ON i.id = f.rowid WHERE items_fts MATCH ? \
             AND i.status IN ({})",
            marks(statuses.len())
        );
        let mut values: Vec<rusqlite::types::Value> = vec![query.into()];
        values.extend(statuses.iter().map(|s| s.to_string().into()));
        if !kinds.is_empty() {
            sql.push_str(&format!(" AND i.kind IN ({})", marks(kinds.len())));
            values.extend(kinds.iter().map(|k| k.clone().into()));
        }
        sql.push_str(" ORDER BY bm25(items_fts) LIMIT ?");
        values.push((depth as i64).into());
        let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new() };
        stmt.query_map(params_from_iter(values), |r| r.get(0))
            .and_then(|rows| rows.collect())
            .unwrap_or_default()
    }

    fn vector_ranking(
        rows: &Rows,
        probe: &[i8],
        floor: f64,
        allowed: Option<&HashSet<i64>>,
        depth: usize,
    ) -> Vec<i64> {
        let floor = floor * Q;
        let mut scored: Vec<(i64, i64)> = rows
            .iter()
            .filter(|(id, _)| allowed.is_none_or(|a| a.contains(id)))
            .map(|(id, row)| (dot(probe, row), *id))
            .filter(|(score, _)| *score as f64 >= floor)
            .collect();
        scored.sort_by(|a, b| b.cmp(a));
        scored.into_iter().take(depth).map(|(_, id)| id).collect()
    }

    /// The best matching items for `query`, best first (empty when none is close), in the
    /// built-in space only.
    pub fn search(&self, query: &str, options: &SearchOptions) -> Vec<Item> {
        self.search_with_vectors(query, options, &[])
    }

    /// [`search`](Self::search) plus rankings in provider spaces, for which the caller has
    /// embedded the query: `(space, query vector)`.
    pub fn search_with_vectors(
        &self,
        query: &str,
        options: &SearchOptions,
        extra: &[(String, Vector)],
    ) -> Vec<Item> {
        let terms = query_terms(query, self.dir());
        if terms.is_empty() {
            return Vec::new();
        }
        let limit = options.limit.max(1);
        let depth = (limit * 4).max(20);
        let mut statuses: Vec<&str> = vec!["active"];
        if options.include_past {
            statuses.extend_from_slice(PAST);
        }
        let conn = self.conn();
        let allowed: Option<HashSet<i64>> = if options.kinds.is_empty() {
            None
        } else {
            let sql = format!(
                "SELECT id FROM items WHERE status IN ({}) AND kind IN ({})",
                marks(statuses.len()),
                marks(options.kinds.len())
            );
            let values: Vec<String> =
                statuses.iter().map(|s| s.to_string()).chain(options.kinds.iter().cloned()).collect();
            let ids: HashSet<i64> = conn
                .prepare(&sql)
                .and_then(|mut stmt| stmt.query_map(params_from_iter(values), |r| r.get(0))?.collect())
                .unwrap_or_default();
            if ids.is_empty() {
                return Vec::new();
            }
            Some(ids)
        };
        let keyword = Self::keyword_ranking(&conn, &terms, &options.kinds, depth, &statuses);
        let mut rankings = vec![keyword];
        let mut vector_hits: HashSet<i64> = HashSet::new();
        let mut spaces: Vec<(String, Vec<i8>, f64)> = vec![(
            self.hasher.space.clone(),
            to_i8(&quantize(&self.hasher.embed_query(query))),
            MIN_COSINE_HASH,
        )];
        for (space, vector) in extra {
            if *space != self.hasher.space {
                spaces.push((space.clone(), to_i8(&quantize(vector)), MIN_COSINE_PROVIDER));
            }
        }
        for (space, probe, floor) in spaces {
            let Ok(rows) = self.rows_locked(&conn, &space, &statuses) else { continue };
            if rows.is_empty() {
                continue;
            }
            let ranking = Self::vector_ranking(&rows, &probe, floor, allowed.as_ref(), depth);
            vector_hits.extend(ranking.iter().copied());
            rankings.push(ranking);
        }
        let rankings: Vec<Vec<i64>> = rankings.into_iter().filter(|r| !r.is_empty()).collect();
        let fused = reciprocal_rank_fusion(&rankings, 60);
        // A keyword-only hit must share enough of the query: one common word (or one synonym
        // of it) is how unrelated memories sneak into a prompt.
        let words = extract_keywords(query, 10);
        let needed = if words.len() < 3 { 1 } else { 2 };
        let mut results = Vec::new();
        for (id, score) in fused {
            let Some(mut item) = Self::get_locked(&conn, id) else { continue };
            if !statuses.contains(&item.status.as_str()) {
                continue;
            }
            if !vector_hits.contains(&item.id) {
                let lowered = item.text.to_lowercase();
                if terms.iter().filter(|t| lowered.contains(t.as_str())).count() < needed {
                    continue;
                }
            }
            item.score = (score * 100_000.0).round() / 100_000.0;
            results.push(item);
            if results.len() >= limit {
                break;
            }
        }
        results
    }

    /// Search with the provider's space too, when the vault already has vectors there (the
    /// query is embedded only then). A provider failure drops that ranking, not the search.
    pub async fn search_with_provider(
        &self,
        query: &str,
        options: &SearchOptions,
        embedder: Option<&mut ProviderEmbedder>,
        cancel: &CancellationToken,
    ) -> Vec<Item> {
        let mut extra = Vec::new();
        if let Some(embedder) = embedder
            && self.has_space(&embedder.space)
        {
            match embedder.embed_query(query, cancel).await {
                Ok(vector) => extra.push((embedder.space.clone(), vector)),
                Err(e) => tracing::info!("memory query embedding in {} failed: {e}", embedder.space),
            }
        }
        self.search_with_vectors(query, options, &extra)
    }
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// Words that ask about how things were, not how they are: the search then includes the past.
static PAST_QUESTION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(dulu|dahulu|sebelum(?:nya)?|pernah|lama|mantan|bekas|used to|before|previous(?:ly)?|former|earlier|back then|originally|history|riwayat)\b",
    )
    .unwrap()
});

pub fn asks_about_past(query: &str) -> bool {
    PAST_QUESTION.is_match(query)
}

/// `YYYY-MM-DD` in local time; `?` for none.
pub fn day(stamp: Option<f64>) -> String {
    match stamp.filter(|s| *s != 0.0) {
        Some(s) => chrono::DateTime::from_timestamp(s as i64, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "?".into()),
        None => "?".into(),
    }
}

/// When a fact holds, as a suffix for its line in a prompt: what no longer holds says so, and
/// a fact that changed says what it replaced.
pub fn time_note(item: &Item, earlier: &[Item]) -> String {
    if item.kind != "fact" {
        return String::new();
    }
    if PAST.contains(&item.status.as_str()) {
        return format!(" (no longer true since {}; held from {})", day(item.valid_to), day(item.valid_from));
    }
    if let Some(before) = earlier.first() {
        return format!(" (since {}; before that: {})", day(item.valid_from), before.text);
    }
    String::new()
}

#[cfg(test)]
#[path = "vault_tests.rs"]
mod tests;
