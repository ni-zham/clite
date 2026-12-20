//! [`SessionDb`]: durable sessions and transcripts in one SQLite file.
//!
//! Contracts the agent loop relies on:
//!
//! * A message is durable the moment [`SessionDb::append_messages`] returns.
//! * Every multi-row write runs in one `BEGIN IMMEDIATE` transaction: it is committed when
//!   the whole write succeeded and rolled back on any failure, so a later, unrelated write
//!   can never commit half of an earlier one (the Python build's bug #6).
//! * History is never thrown away by a rewrite: [`SessionDb::replace_messages`] takes rows out
//!   of the active transcript (`active = 0`) and they stay searchable under the same session.
//! * Messages round-trip exactly as [`clite_core::Message`] values.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clite_core::{FinishReason, Message, Role, Usage};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::search::{self, ELLIPSIS, MARK_CLOSE, MARK_OPEN};
use crate::{SearchHit, SessionEnd, SessionInfo, StateError, now_secs, schema};

/// Longest stored title, in characters (as the Python build).
const TITLE_MAX_CHARS: usize = 120;
/// How many terms the `LIKE` fallback looks at.
const LIKE_MAX_TERMS: usize = 16;
/// Characters of context on each side of a `LIKE` fallback match.
const LIKE_SNIPPET_CONTEXT: usize = 60;

const SESSION_COLUMNS: &str = "id, COALESCE(title, ''), source, model, parent_id, created_at, updated_at, \
     message_count, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, \
     pinned, archived";

const MESSAGE_COLUMNS: &str = "id, seq, role, content, parts, tool_calls, tool_call_id, name, reasoning, \
     provider_data, finish_reason, timestamp, active";

const INSERT_MESSAGE: &str = "INSERT INTO messages (session_id, seq, role, content, parts, search_text, \
     tool_calls, tool_text, tool_call_id, name, reasoning, provider_data, finish_reason, timestamp) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)";

/// A stored message with the bookkeeping the store keeps beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredMessage {
    /// Row id: unique across the database, increasing in insertion order.
    pub row_id: i64,
    /// Position within the session (the transcript is ordered by it).
    pub seq: i64,
    /// When it was stored, Unix seconds.
    pub timestamp: f64,
    /// Part of the active transcript (false once compacted away or undone).
    pub active: bool,
    pub message: Message,
}

/// Which sessions [`SessionDb::list_sessions_filtered`] returns.
#[derive(Debug, Clone, PartialEq)]
pub struct ListFilter {
    pub limit: usize,
    pub offset: usize,
    /// Only sessions from this source (cli, tui, telegram ...).
    pub source: Option<String>,
    pub include_archived: bool,
    /// Hidden sessions (e.g. subagent runs marked with [`SessionDb::set_hidden`]).
    pub include_hidden: bool,
    /// Leave out sessions that have a parent (branches, subagents).
    pub roots_only: bool,
    /// Pinned sessions first, then by recency.
    pub pinned_first: bool,
}

impl Default for ListFilter {
    fn default() -> Self {
        ListFilter {
            limit: 50,
            offset: 0,
            source: None,
            include_archived: false,
            include_hidden: false,
            roots_only: false,
            pinned_first: false,
        }
    }
}

/// Options for [`SessionDb::search_with`].
#[derive(Debug, Clone, PartialEq)]
pub struct SearchOptions {
    pub limit: usize,
    /// Only this session.
    pub session_id: Option<String>,
    /// Skip these sessions (typically the current one).
    pub exclude_sessions: Vec<String>,
    /// A message matching *any* term is a hit and the best BM25 match comes first (what
    /// recall from free text needs). Default: every term required, newest first.
    pub match_any: bool,
    /// Terms at least this many characters long also match longer words (0 = off).
    pub prefix_from: usize,
    /// Only these roles ("user", "assistant", ...); empty = all.
    pub roles: Vec<String>,
    /// Only the active transcript (default: archived rows too, as the Python build).
    pub active_only: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            limit: 20,
            session_id: None,
            exclude_sessions: Vec::new(),
            match_any: false,
            prefix_from: 0,
            roles: Vec::new(),
            active_only: false,
        }
    }
}

/// Options for [`SessionDb::prune_with`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PruneOptions {
    pub older_than_days: f64,
    /// "Now", Unix seconds (tests); `None` = the clock.
    pub now: Option<f64>,
    /// Ids that survive regardless (the current session).
    pub keep: Vec<String>,
    /// Count only; delete nothing.
    pub dry_run: bool,
}

/// Totals over a period, for `/usage`-style reports.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    /// Root sessions (subagents and branches count toward their parent).
    pub sessions: u64,
    /// Sessions with a parent.
    pub child_sessions: u64,
    /// Active messages.
    pub messages: u64,
    pub usage: Usage,
    pub api_calls: u64,
    /// Summed estimated cost of the sessions that have one; `None` when none do.
    pub cost_usd: Option<f64>,
    /// Sessions nobody could price.
    pub unpriced_sessions: u64,
}

/// SQLite session store. Thread-safe (internal mutex); every multi-row write is one
/// transaction that rolls back on any failure.
pub struct SessionDb {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

impl SessionDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::init(conn, Some(path.to_path_buf()))
            .with_context(|| format!("cannot prepare session database {}", path.display()))
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.set_prepared_statement_cache_capacity(64);
        // Returns the mode in effect ("memory" for an in-memory database).
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;")?;
        schema::prepare(&mut conn)?;
        Ok(SessionDb { conn: Mutex::new(conn), path })
    }

    /// The database file (`None` in memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while the lock was held cannot leave a transaction half-committed (the
        // `Transaction` guard rolls back on drop), so the connection is still sound.
        self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run `f` in one write transaction: committed when it returns `Ok`, rolled back otherwise.
    fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?; // on Err the transaction is dropped: rollback
        tx.commit()?;
        Ok(value)
    }

    #[cfg(test)]
    pub(crate) fn raw<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        f(&self.conn())
    }

    // ── sessions ─────────────────────────────────────────────────────────────────────────

    /// Insert the session row. Idempotent: an existing id is left as it is.
    pub fn create_session(&self, id: &str, source: &str, model: &str, parent_id: Option<&str>) -> Result<()> {
        self.create_session_if_new(id, source, model, parent_id).map(|_| ())
    }

    /// [`create_session`](Self::create_session) that says whether a row was inserted.
    pub fn create_session_if_new(
        &self,
        id: &str,
        source: &str,
        model: &str,
        parent_id: Option<&str>,
    ) -> Result<bool> {
        if id.trim().is_empty() {
            bail!("session id must not be empty");
        }
        self.write(|tx| {
            if let Some(parent) = parent_id {
                ensure_session(tx, parent)?;
            }
            let now = now_secs();
            let inserted = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO sessions (id, source, model, parent_id, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                )?
                .execute(params![id, source, model, parent_id, now])?;
            Ok(inserted > 0)
        })
    }

    pub fn session_exists(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        Ok(conn.prepare_cached("SELECT 1 FROM sessions WHERE id = ?1")?.exists([id])?)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionInfo>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare_cached(&format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"))?;
        Ok(stmt.query_row([id], session_from_row).optional()?)
    }

    /// Most recently updated first. Archived and hidden sessions are left out unless
    /// `include_archived` (hidden ones always; see [`list_sessions_filtered`](Self::list_sessions_filtered)).
    pub fn list_sessions(&self, limit: usize, include_archived: bool) -> Result<Vec<SessionInfo>> {
        self.list_sessions_filtered(&ListFilter { limit, include_archived, ..ListFilter::default() })
    }

    pub fn list_sessions_filtered(&self, filter: &ListFilter) -> Result<Vec<SessionInfo>> {
        let mut clauses: Vec<&str> = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();
        if let Some(source) = &filter.source {
            clauses.push("source = ?");
            values.push(SqlValue::Text(source.clone()));
        }
        if !filter.include_archived {
            clauses.push("archived = 0");
        }
        if !filter.include_hidden {
            clauses.push("hidden = 0");
        }
        if filter.roots_only {
            clauses.push("parent_id IS NULL");
        }
        let where_sql =
            if clauses.is_empty() { String::new() } else { format!("WHERE {}", clauses.join(" AND ")) };
        let pinned = if filter.pinned_first { "pinned DESC, " } else { "" };
        values.push(SqlValue::Integer(to_i64(filter.limit)));
        values.push(SqlValue::Integer(to_i64(filter.offset)));
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM sessions {where_sql} \
             ORDER BY {pinned}updated_at DESC, rowid DESC LIMIT ? OFFSET ?"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The most recently updated session that is neither archived nor hidden, optionally from
    /// one source: what "continue where I left off" resumes.
    pub fn latest_session(&self, source: Option<&str>) -> Result<Option<String>> {
        let filter = ListFilter { limit: 1, source: source.map(str::to_string), ..ListFilter::default() };
        Ok(self.list_sessions_filtered(&filter)?.into_iter().next().map(|s| s.id))
    }

    /// Resolve a full id, an exact title, or a unique id prefix. `Ok(None)` when nothing
    /// matches; an [`StateError::AmbiguousSession`] error when a prefix fits several ids.
    pub fn resolve_session(&self, needle: &str) -> Result<Option<String>> {
        let needle = needle.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let conn = self.conn();
        let exact: Option<String> = conn
            .prepare_cached(
                "SELECT id FROM sessions WHERE id = ?1 \
                 UNION ALL SELECT id FROM sessions WHERE title = ?1 LIMIT 1",
            )?
            .query_row([needle], |row| row.get(0))
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        // substr() rather than LIKE: case-sensitive, and no wildcard to escape.
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM sessions WHERE substr(id, 1, ?2) = ?1 ORDER BY updated_at DESC, rowid DESC LIMIT 11",
        )?;
        let ids = stmt
            .query_map(params![needle, to_i64(needle.chars().count())], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match ids.len() {
            0 => Ok(None),
            1 => Ok(ids.into_iter().next()),
            _ => Err(StateError::AmbiguousSession { needle: needle.to_string(), candidates: ids }.into()),
        }
    }

    /// Set a unique title (whitespace collapsed, at most 120 characters); a clash with another
    /// session gets a numeric suffix (`"Refactor auth #2"`).
    pub fn set_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.set_title_unique(session_id, title).map(|_| ())
    }

    /// [`set_title`](Self::set_title) returning the title actually stored.
    pub fn set_title_unique(&self, session_id: &str, title: &str) -> Result<String> {
        let base = normalize_title(title).ok_or(StateError::EmptyTitle)?;
        self.write(|tx| {
            ensure_session(tx, session_id)?;
            let stored = unique_title(tx, &base, session_id)?;
            tx.prepare_cached("UPDATE sessions SET title = ?1 WHERE id = ?2")?
                .execute(params![stored, session_id])?;
            Ok(stored)
        })
    }

    pub fn set_model(&self, session_id: &str, model: &str) -> Result<()> {
        self.update_column(session_id, "model", SqlValue::Text(model.to_string()))
    }

    pub fn set_pinned(&self, session_id: &str, pinned: bool) -> Result<()> {
        self.update_column(session_id, "pinned", SqlValue::Integer(pinned.into()))
    }

    pub fn set_archived(&self, session_id: &str, archived: bool) -> Result<()> {
        self.update_column(session_id, "archived", SqlValue::Integer(archived.into()))
    }

    /// Hide a session from listings and from [`latest_session`](Self::latest_session)
    /// (subagent runs). It stays searchable.
    pub fn set_hidden(&self, session_id: &str, hidden: bool) -> Result<()> {
        self.update_column(session_id, "hidden", SqlValue::Integer(hidden.into()))
    }

    /// `column` is always one of the literals above, never caller text.
    /// Record that the session was closed, and why. Ok(false) when there is no such session.
    pub fn end_session(&self, session_id: &str, reason: &str) -> Result<bool> {
        let changed = self.write(|tx| {
            Ok(tx
                .prepare_cached("UPDATE sessions SET ended_at = ?1, end_reason = ?2 WHERE id = ?3")?
                .execute(params![now_secs(), reason, session_id])?)
        })?;
        Ok(changed > 0)
    }

    /// The session is live again (resumed): clear when and why it ended.
    pub fn reopen_session(&self, session_id: &str) -> Result<bool> {
        let changed = self.write(|tx| {
            Ok(tx
                .prepare_cached("UPDATE sessions SET ended_at = NULL, end_reason = NULL WHERE id = ?1")?
                .execute(params![session_id])?)
        })?;
        Ok(changed > 0)
    }

    /// When the session ended and why; None while it is live (or there is no such session).
    pub fn session_end(&self, session_id: &str) -> Result<Option<SessionEnd>> {
        let conn = self.conn();
        let row: Option<(Option<f64>, Option<String>)> = conn
            .prepare_cached("SELECT ended_at, end_reason FROM sessions WHERE id = ?1")?
            .query_row([session_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(match row {
            Some((Some(ended_at), reason)) => {
                Some(SessionEnd { ended_at, reason: reason.unwrap_or_default() })
            }
            _ => None,
        })
    }

    fn update_column(&self, session_id: &str, column: &'static str, value: SqlValue) -> Result<()> {
        let changed = self.write(|tx| {
            Ok(tx
                .prepare_cached(&format!("UPDATE sessions SET {column} = ?1 WHERE id = ?2"))?
                .execute(params![value, session_id])?)
        })?;
        if changed == 0 {
            return Err(StateError::SessionNotFound(session_id.to_string()).into());
        }
        Ok(())
    }

    /// `(model calls, estimated cost)` recorded for one session; the cost is None while nobody
    /// could price it.
    pub fn session_cost(&self, session_id: &str) -> Result<(u64, Option<f64>)> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare_cached("SELECT api_call_count, estimated_cost_usd FROM sessions WHERE id = ?1")?;
        Ok(stmt
            .query_row([session_id], |row| {
                Ok((row.get::<_, Option<i64>>(0)?.unwrap_or(0).max(0) as u64, row.get::<_, Option<f64>>(1)?))
            })
            .optional()?
            .unwrap_or((0, None)))
    }

    /// Add one model call's token counts.
    pub fn add_usage(&self, session_id: &str, usage: &Usage) -> Result<()> {
        self.add_usage_with(session_id, usage, 1, None)
    }

    /// Add token counts for `api_calls` calls and, when known, their cost. An unknown cost
    /// leaves the column as it is: NULL marks a session nobody could price.
    pub fn add_usage_with(
        &self,
        session_id: &str,
        usage: &Usage,
        api_calls: u64,
        cost_usd: Option<f64>,
    ) -> Result<()> {
        let changed = self.write(|tx| {
            Ok(tx
                .prepare_cached(
                    "UPDATE sessions SET \
                       input_tokens = input_tokens + ?1, output_tokens = output_tokens + ?2, \
                       cache_read_tokens = cache_read_tokens + ?3, cache_write_tokens = cache_write_tokens + ?4, \
                       reasoning_tokens = reasoning_tokens + ?5, api_call_count = api_call_count + ?6, \
                       estimated_cost_usd = CASE WHEN ?7 IS NULL THEN estimated_cost_usd \
                                                 ELSE COALESCE(estimated_cost_usd, 0) + ?7 END, \
                       updated_at = ?8 \
                     WHERE id = ?9",
                )?
                .execute(params![
                    to_i64(usage.input_tokens),
                    to_i64(usage.output_tokens),
                    to_i64(usage.cache_read_tokens),
                    to_i64(usage.cache_write_tokens),
                    to_i64(usage.reasoning_tokens),
                    to_i64(api_calls),
                    cost_usd,
                    now_secs(),
                    session_id
                ])?)
        })?;
        if changed == 0 {
            return Err(StateError::SessionNotFound(session_id.to_string()).into());
        }
        Ok(())
    }

    /// Delete a session and its messages; its children are detached, not deleted.
    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.prepare_cached("DELETE FROM sessions WHERE id = ?1")?.execute([session_id])? > 0)
        })
    }

    /// Delete unpinned sessions not updated for `days` days; returns how many.
    pub fn prune(&self, days: u64) -> Result<usize> {
        self.prune_with(&PruneOptions { older_than_days: days as f64, ..PruneOptions::default() })
    }

    /// Delete sessions with no activity for `older_than_days` and return how many. Pinned
    /// sessions and `keep` survive; children of a deleted session are detached and judged by
    /// their own activity. One transaction.
    pub fn prune_with(&self, options: &PruneOptions) -> Result<usize> {
        let cutoff = options.now.unwrap_or_else(now_secs) - options.older_than_days * 86_400.0;
        self.write(|tx| {
            let victims: Vec<String> = tx
                .prepare_cached("SELECT id FROM sessions WHERE pinned = 0 AND updated_at < ?1")?
                .query_map([cutoff], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|id| !options.keep.contains(id))
                .collect();
            if !options.dry_run {
                let mut delete = tx.prepare_cached("DELETE FROM sessions WHERE id = ?1")?;
                for id in &victims {
                    delete.execute([id])?;
                }
            }
            Ok(victims.len())
        })
    }

    /// Copy `src_id`'s active transcript into a new session `new_id` whose parent is `src_id`
    /// (title: the source's title plus " (branch)"). Replay data (`provider_data`) is not
    /// copied: it was signed for the parent's prefix. One transaction.
    pub fn branch_session(&self, src_id: &str, new_id: &str) -> Result<()> {
        self.branch_session_titled(src_id, new_id, None).map(|_| ())
    }

    /// [`branch_session`](Self::branch_session) with an optional title; returns the title stored.
    pub fn branch_session_titled(&self, src_id: &str, new_id: &str, title: Option<&str>) -> Result<String> {
        if new_id.trim().is_empty() {
            bail!("session id must not be empty");
        }
        self.write(|tx| {
            let source: Option<(String, String, String)> = tx
                .prepare_cached("SELECT source, model, COALESCE(title, '') FROM sessions WHERE id = ?1")?
                .query_row([src_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?;
            let Some((source, model, parent_title)) = source else {
                return Err(StateError::SessionNotFound(src_id.to_string()).into());
            };
            if tx.prepare_cached("SELECT 1 FROM sessions WHERE id = ?1")?.exists([new_id])? {
                return Err(StateError::SessionExists(new_id.to_string()).into());
            }
            let wanted = title.and_then(normalize_title).unwrap_or_else(|| {
                let base = if parent_title.is_empty() { "branch".to_string() } else { parent_title.clone() };
                normalize_title(&format!("{base} (branch)")).unwrap_or_else(|| "branch".into())
            });
            let stored = unique_title(tx, &wanted, new_id)?;
            let now = now_secs();
            tx.prepare_cached(
                "INSERT INTO sessions (id, title, source, model, parent_id, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            )?
            .execute(params![new_id, stored, source, model, src_id, now])?;
            tx.prepare_cached(
                "INSERT INTO messages (session_id, seq, role, content, parts, search_text, tool_calls, \
                   tool_text, tool_call_id, name, reasoning, provider_data, finish_reason, timestamp) \
                 SELECT ?1, ROW_NUMBER() OVER (ORDER BY seq) - 1, role, content, parts, search_text, \
                   tool_calls, tool_text, tool_call_id, name, reasoning, NULL, finish_reason, timestamp \
                 FROM messages WHERE session_id = ?2 AND active = 1 ORDER BY seq",
            )?
            .execute(params![new_id, src_id])?;
            refresh_session(tx, new_id, now)?;
            Ok(stored)
        })
    }

    // ── messages ─────────────────────────────────────────────────────────────────────────

    /// Append to the active transcript (one transaction).
    pub fn append_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            ensure_session(tx, session_id)?;
            let now = now_secs();
            let first = next_seq(tx, session_id)?;
            insert_messages(tx, session_id, messages, first, now)?;
            refresh_session(tx, session_id, now)
        })
    }

    /// Replace the active transcript (after compression / undo), one transaction.
    ///
    /// Rows the old and new transcripts share at the start, and at the end, are kept as they
    /// are (same row, same timestamp): an undo only takes the tail out, and a compaction that
    /// keeps the latest messages verbatim does not store them twice. Everything else leaves
    /// the active transcript (`active = 0`, `compacted = 1` when replaced by new rows) and
    /// stays searchable. A rewrite that inserted new rows counts as one compression.
    pub fn replace_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        self.write(|tx| {
            ensure_session(tx, session_id)?;
            let current = load_rows(tx, session_id, false)?;
            let prefix = current.iter().zip(messages).take_while(|(row, new)| &row.message == *new).count();
            let suffix = current[prefix..]
                .iter()
                .rev()
                .zip(messages[prefix..].iter().rev())
                .take_while(|(row, new)| &row.message == *new)
                .count();
            let removed = &current[prefix..current.len() - suffix];
            let kept_tail = &current[current.len() - suffix..];
            let inserted = &messages[prefix..messages.len() - suffix];
            if removed.is_empty() && inserted.is_empty() {
                return Ok(()); // same transcript
            }
            let now = now_secs();
            let rewrite = !inserted.is_empty();
            if !removed.is_empty() {
                let mut archive =
                    tx.prepare_cached("UPDATE messages SET active = 0, compacted = ?2 WHERE id = ?1")?;
                for row in removed {
                    archive.execute(params![row.row_id, rewrite])?;
                }
            }
            if rewrite {
                let mut seq = next_seq(tx, session_id)?;
                insert_messages(tx, session_id, inserted, seq, now)?;
                seq += to_i64(inserted.len());
                // The shared tail follows the new rows.
                let mut reorder = tx.prepare_cached("UPDATE messages SET seq = ?2 WHERE id = ?1")?;
                for row in kept_tail {
                    reorder.execute(params![row.row_id, seq])?;
                    seq += 1;
                }
                if !removed.is_empty() {
                    tx.prepare_cached(
                        "UPDATE sessions SET compression_count = compression_count + 1 WHERE id = ?1",
                    )?
                    .execute([session_id])?;
                }
            }
            refresh_session(tx, session_id, now)
        })
    }

    /// Keep only the first `keep` messages of the active transcript (undo / rewind). Returns
    /// how many left it; they stay searchable.
    pub fn truncate_messages(&self, session_id: &str, keep: usize) -> Result<usize> {
        self.write(|tx| {
            ensure_session(tx, session_id)?;
            let current = load_rows(tx, session_id, false)?;
            let Some(first_dropped) = current.get(keep) else { return Ok(0) };
            let changed = tx
                .prepare_cached(
                    "UPDATE messages SET active = 0 WHERE session_id = ?1 AND active = 1 AND seq >= ?2",
                )?
                .execute(params![session_id, first_dropped.seq])?;
            refresh_session(tx, session_id, now_secs())?;
            Ok(changed)
        })
    }

    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        Ok(self.load_stored_messages(session_id, false)?.into_iter().map(|row| row.message).collect())
    }

    /// Messages in order with their row ids and timestamps; archived rows too when
    /// `include_inactive`.
    pub fn load_stored_messages(
        &self,
        session_id: &str,
        include_inactive: bool,
    ) -> Result<Vec<StoredMessage>> {
        load_rows(&self.conn(), session_id, include_inactive)
    }

    /// The searchable text of a session's first active message from `role` (one row read).
    pub fn first_message_text(&self, session_id: &str, role: &str) -> Result<Option<String>> {
        let conn = self.conn();
        let text = conn
            .prepare_cached(
                "SELECT search_text FROM messages WHERE session_id = ?1 AND role = ?2 AND active = 1 \
                 AND search_text IS NOT NULL ORDER BY id LIMIT 1",
            )?
            .query_row([session_id, role], |row| row.get::<_, String>(0))
            .optional()?;
        Ok(text)
    }

    /// Active messages in a session.
    pub fn count_messages(&self, session_id: &str) -> Result<u64> {
        let conn = self.conn();
        let n: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND active = 1")?
            .query_row([session_id], |row| row.get(0))?;
        Ok(n.max(0) as u64)
    }

    /// When the user wrote, newest first: every user message since `since` in a conversation
    /// someone had (root sessions, not runs that clite started itself), at most `limit`.
    /// Archived messages count too: compressing a conversation does not change when it happened.
    pub fn user_message_times(&self, since: f64, limit: usize) -> Result<Vec<f64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT m.timestamp FROM messages m JOIN sessions s ON s.id = m.session_id \
             WHERE m.role = 'user' AND s.parent_id IS NULL AND m.timestamp >= ?1 \
             AND s.source NOT IN ('cron', 'batch', 'api', 'webhook', 'a2a') \
             ORDER BY m.timestamp DESC LIMIT ?2",
        )?;
        let times = stmt
            .query_map(params![since, limit as i64], |row| row.get::<_, f64>(0))?
            .collect::<rusqlite::Result<Vec<f64>>>()?;
        Ok(times)
    }

    // ── search ───────────────────────────────────────────────────────────────────────────

    /// Full-text search over message text, newest first. `exclude_session` is skipped.
    pub fn search(&self, query: &str, limit: usize, exclude_session: Option<&str>) -> Result<Vec<SearchHit>> {
        self.search_with(
            query,
            &SearchOptions {
                limit,
                exclude_sessions: exclude_session.map(|s| vec![s.to_string()]).unwrap_or_default(),
                ..SearchOptions::default()
            },
        )
    }

    /// Search every stored message (archived ones included unless `active_only`).
    ///
    /// User text is never SQL or FTS syntax (see [`crate::search`]). FTS5 runs first; when it
    /// finds nothing, rejects the expression, or the query has no indexable word (emoji,
    /// punctuation), a `LIKE` scan runs instead. That scan also catches what the `unicode61`
    /// tokenizer cannot split, such as a word inside an unbroken run of CJK text.
    pub fn search_with(&self, query: &str, options: &SearchOptions) -> Result<Vec<SearchHit>> {
        let terms = search::terms(query);
        if terms.is_empty() || options.limit == 0 {
            return Ok(Vec::new());
        }
        let (filter_sql, filter_values) = search_filters(options);
        let conn = self.conn();
        let fts = search::fts_query(query, options.match_any, options.prefix_from);
        if !fts.is_empty() {
            match fts_search(&conn, &fts, &filter_sql, &filter_values, options) {
                Ok(hits) if !hits.is_empty() => return Ok(hits),
                Ok(_) => {}
                Err(err) => tracing::debug!(%err, "FTS query failed; using LIKE"),
            }
        }
        like_search(&conn, &terms, &filter_sql, &filter_values, options)
    }

    // ── key/value ────────────────────────────────────────────────────────────────────────

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn();
        Ok(conn
            .prepare_cached("SELECT value FROM state_meta WHERE key = ?1")?
            .query_row([key], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.write(|tx| {
            tx.prepare_cached(
                "INSERT INTO state_meta(key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, value])?;
            Ok(())
        })
    }

    // ── usage ────────────────────────────────────────────────────────────────────────────

    /// Totals over sessions created in the last `days` days (all time when `days <= 0`).
    pub fn usage_totals(&self, days: f64) -> Result<UsageTotals> {
        let cutoff = if days > 0.0 { now_secs() - days * 86_400.0 } else { f64::NEG_INFINITY };
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT \
               COALESCE(SUM(parent_id IS NULL), 0), COALESCE(SUM(parent_id IS NOT NULL), 0), \
               COALESCE(SUM(message_count), 0), \
               COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
               COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), \
               COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(api_call_count), 0), \
               SUM(estimated_cost_usd), COALESCE(SUM(estimated_cost_usd IS NULL), 0) \
             FROM sessions WHERE created_at >= ?1",
        )?;
        Ok(stmt.query_row([cutoff], |row| {
            let n = |i: usize| -> rusqlite::Result<u64> { Ok(row.get::<_, i64>(i)?.max(0) as u64) };
            Ok(UsageTotals {
                sessions: n(0)?,
                child_sessions: n(1)?,
                messages: n(2)?,
                usage: Usage {
                    input_tokens: n(3)?,
                    output_tokens: n(4)?,
                    cache_read_tokens: n(5)?,
                    cache_write_tokens: n(6)?,
                    reasoning_tokens: n(7)?,
                },
                api_calls: n(8)?,
                cost_usd: row.get(9)?,
                unpriced_sessions: n(10)?,
            })
        })?)
    }
}

impl Drop for SessionDb {
    fn drop(&mut self) {
        // Cheap: lets SQLite refresh statistics the query planner uses.
        let _ = self.conn().execute_batch("PRAGMA optimize;");
    }
}

// ── row mapping ──────────────────────────────────────────────────────────────────────────

fn to_i64<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<SessionInfo> {
    let count = |i: usize| -> rusqlite::Result<u64> { Ok(row.get::<_, i64>(i)?.max(0) as u64) };
    Ok(SessionInfo {
        id: row.get(0)?,
        title: row.get(1)?,
        source: row.get(2)?,
        model: row.get(3)?,
        parent_id: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        message_count: count(7)?,
        usage: Usage {
            input_tokens: count(8)?,
            output_tokens: count(9)?,
            cache_read_tokens: count(10)?,
            cache_write_tokens: count(11)?,
            reasoning_tokens: count(12)?,
        },
        pinned: row.get::<_, i64>(13)? != 0,
        archived: row.get::<_, i64>(14)? != 0,
    })
}

fn conversion_error(index: usize, err: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
}

fn json_column<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<T>> {
    match row.get::<_, Option<String>>(index)? {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| conversion_error(index, e)),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown {0} {1:?} in the session database")]
struct UnknownValue(&'static str, String);

fn parse_role(text: &str) -> Option<Role> {
    Some(match text {
        "system" => Role::System,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => return None,
    })
}

fn parse_finish_reason(text: &str) -> Option<FinishReason> {
    Some(match text {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => return None,
    })
}

fn stored_from_row(row: &Row<'_>) -> rusqlite::Result<StoredMessage> {
    let role_text: String = row.get(2)?;
    let role = parse_role(&role_text).ok_or_else(|| conversion_error(2, UnknownValue("role", role_text)))?;
    let finish_reason = match row.get::<_, Option<String>>(10)? {
        None => None,
        Some(text) => Some(
            parse_finish_reason(&text)
                .ok_or_else(|| conversion_error(10, UnknownValue("finish reason", text)))?,
        ),
    };
    Ok(StoredMessage {
        row_id: row.get(0)?,
        seq: row.get(1)?,
        timestamp: row.get(11)?,
        active: row.get::<_, i64>(12)? != 0,
        message: Message {
            role,
            content: row.get(3)?,
            parts: json_column(row, 4)?,
            tool_calls: json_column(row, 5)?.unwrap_or_default(),
            tool_call_id: row.get(6)?,
            name: row.get(7)?,
            reasoning: row.get(8)?,
            provider_data: json_column(row, 9)?,
            finish_reason,
        },
    })
}

fn load_rows(conn: &Connection, session_id: &str, include_inactive: bool) -> Result<Vec<StoredMessage>> {
    let sql = if include_inactive {
        format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = ?1 ORDER BY seq")
    } else {
        format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = ?1 AND active = 1 ORDER BY seq")
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([session_id], stored_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ── write helpers (all run inside a transaction) ─────────────────────────────────────────

fn ensure_session(conn: &Connection, session_id: &str) -> Result<()> {
    if conn.prepare_cached("SELECT 1 FROM sessions WHERE id = ?1")?.exists([session_id])? {
        Ok(())
    } else {
        Err(StateError::SessionNotFound(session_id.to_string()).into())
    }
}

fn next_seq(conn: &Connection, session_id: &str) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1")?
        .query_row([session_id], |row| row.get(0))?)
}

fn insert_messages(
    conn: &Connection,
    session_id: &str,
    messages: &[Message],
    first_seq: i64,
    now: f64,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(INSERT_MESSAGE)?;
    for (offset, message) in messages.iter().enumerate() {
        let parts = message.parts.as_ref().map(serde_json::to_string).transpose()?;
        let tool_calls = if message.tool_calls.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&message.tool_calls)?)
        };
        let provider_data = message.provider_data.as_ref().map(serde_json::to_string).transpose()?;
        stmt.execute(params![
            session_id,
            first_seq + to_i64(offset),
            message.role.as_str(),
            message.content,
            parts,
            search::search_text_of(message),
            tool_calls,
            search::tool_text_of(message),
            message.tool_call_id,
            message.name,
            message.reasoning,
            provider_data,
            message.finish_reason.map(|r| r.as_str()),
            now,
        ])?;
    }
    Ok(())
}

fn refresh_session(conn: &Connection, session_id: &str, now: f64) -> Result<()> {
    conn.prepare_cached(
        "UPDATE sessions SET \
           message_count = (SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND active = 1), \
           updated_at = ?2 \
         WHERE id = ?1",
    )?
    .execute(params![session_id, now])?;
    Ok(())
}

fn normalize_title(title: &str) -> Option<String> {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = collapsed.chars().take(TITLE_MAX_CHARS).collect();
    let cut = cut.trim_end().to_string();
    if cut.is_empty() { None } else { Some(cut) }
}

/// `base`, or `base #2`, `base #3` ... whichever no other session holds.
fn unique_title(conn: &Connection, base: &str, session_id: &str) -> Result<String> {
    let mut stmt = conn.prepare_cached("SELECT 1 FROM sessions WHERE title = ?1 AND id != ?2")?;
    let mut candidate = base.to_string();
    let mut attempt = 1;
    while stmt.exists(params![candidate, session_id])? {
        attempt += 1;
        candidate = format!("{base} #{attempt}");
    }
    Ok(candidate)
}

// ── search helpers ───────────────────────────────────────────────────────────────────────

fn search_filters(options: &SearchOptions) -> (String, Vec<SqlValue>) {
    let mut sql = String::new();
    let mut values = Vec::new();
    let placeholders = |n: usize| vec!["?"; n].join(",");
    if let Some(session) = &options.session_id {
        sql.push_str(" AND m.session_id = ?");
        values.push(SqlValue::Text(session.clone()));
    }
    if !options.exclude_sessions.is_empty() {
        sql.push_str(&format!(" AND m.session_id NOT IN ({})", placeholders(options.exclude_sessions.len())));
        values.extend(options.exclude_sessions.iter().cloned().map(SqlValue::Text));
    }
    if !options.roles.is_empty() {
        sql.push_str(&format!(" AND m.role IN ({})", placeholders(options.roles.len())));
        values.extend(options.roles.iter().cloned().map(SqlValue::Text));
    }
    if options.active_only {
        sql.push_str(" AND m.active = 1");
    }
    (sql, values)
}

fn fts_search(
    conn: &Connection,
    expression: &str,
    filter_sql: &str,
    filter_values: &[SqlValue],
    options: &SearchOptions,
) -> Result<Vec<SearchHit>> {
    // Rank and limit first, then build snippets for the rows that made the cut only:
    // snippet() in the ranking query would run for every match before the sort.
    let score = if options.match_any { "bm25(messages_fts)" } else { "0" };
    let sql = format!(
        "WITH top AS ( \
           SELECT m.id AS id, m.session_id AS session_id, COALESCE(s.title, '') AS title, m.role AS role, \
             m.timestamp AS timestamp, {score} AS score \
           FROM messages_fts \
           JOIN messages m ON m.id = messages_fts.rowid \
           JOIN sessions s ON s.id = m.session_id \
           WHERE messages_fts MATCH ?{filter_sql} \
           ORDER BY score, m.timestamp DESC, m.id DESC LIMIT ? \
         ) \
         SELECT top.session_id, top.title, top.role, \
           snippet(messages_fts, -1, '{MARK_OPEN}', '{MARK_CLOSE}', '{ELLIPSIS}', 24), top.timestamp \
         FROM top JOIN messages_fts ON messages_fts.rowid = top.id \
         WHERE messages_fts MATCH ? \
         ORDER BY top.score, top.timestamp DESC, top.id DESC"
    );
    let mut values = Vec::with_capacity(filter_values.len() + 3);
    values.push(SqlValue::Text(expression.to_string()));
    values.extend_from_slice(filter_values);
    values.push(SqlValue::Integer(to_i64(options.limit)));
    values.push(SqlValue::Text(expression.to_string()));
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |row| {
        Ok(SearchHit {
            session_id: row.get(0)?,
            title: row.get(1)?,
            role: row.get(2)?,
            snippet: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            timestamp: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn like_search(
    conn: &Connection,
    terms: &[&str],
    filter_sql: &str,
    filter_values: &[SqlValue],
    options: &SearchOptions,
) -> Result<Vec<SearchHit>> {
    let terms: Vec<&str> = terms.iter().copied().take(LIKE_MAX_TERMS).collect();
    let one = "(m.search_text LIKE ? ESCAPE '\\' OR m.tool_text LIKE ? ESCAPE '\\')";
    let joined = vec![one; terms.len()].join(if options.match_any { " OR " } else { " AND " });
    let sql = format!(
        "SELECT m.session_id, COALESCE(s.title, ''), m.role, m.search_text, m.tool_text, m.timestamp \
         FROM messages m JOIN sessions s ON s.id = m.session_id \
         WHERE ({joined}){filter_sql} \
         ORDER BY m.timestamp DESC, m.id DESC LIMIT ?"
    );
    let mut values = Vec::with_capacity(terms.len() * 2 + filter_values.len() + 1);
    for term in &terms {
        let pattern = format!("%{}%", search::escape_like(term));
        values.push(SqlValue::Text(pattern.clone()));
        values.push(SqlValue::Text(pattern));
    }
    values.extend_from_slice(filter_values);
    values.push(SqlValue::Integer(to_i64(options.limit)));
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |row| {
        let text: Option<String> = row.get(3)?;
        let tools: Option<String> = row.get(4)?;
        let contains = |hay: &str| {
            let hay = hay.to_ascii_lowercase();
            terms.iter().any(|t| hay.contains(&t.to_ascii_lowercase()))
        };
        let source = match (&text, &tools) {
            (Some(t), _) if contains(t) => t.as_str(),
            (_, Some(t)) if contains(t) => t.as_str(),
            (Some(t), _) => t.as_str(),
            (None, Some(t)) => t.as_str(),
            (None, None) => "",
        };
        Ok(SearchHit {
            session_id: row.get(0)?,
            title: row.get(1)?,
            role: row.get(2)?,
            snippet: search::like_snippet(source, &terms, LIKE_SNIPPET_CONTEXT),
            timestamp: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
