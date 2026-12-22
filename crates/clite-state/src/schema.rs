//! The SQLite schema and how a database is brought up to it.
//!
//! Every change to the schema is a numbered migration in [`MIGRATIONS`], applied once, in
//! order, each in its own `BEGIN IMMEDIATE` transaction together with the row in
//! `schema_migrations` that records it. A fresh database runs all of them; an older one runs
//! only what it lacks. A database written by a newer build (a version this build does not
//! know) is refused rather than guessed at.

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};

use crate::{StateError, now_secs};

/// `(version, name, sql)`. Append only: never edit a migration that has shipped.
pub(crate) const MIGRATIONS: &[(i64, &str, &str)] = &[
    (1, "base tables", BASE_SQL),
    (2, "fts5 index over message text", FTS_SQL),
    (3, "session end reason", END_SQL),
];

/// The newest schema version this build understands.
pub const SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

const MIGRATIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at REAL NOT NULL
);";

const BASE_SQL: &str = r#"
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    title TEXT,
    source TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    parent_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    message_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
    api_call_count INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL,
    compression_count INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    hidden INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX idx_sessions_title ON sessions(title) WHERE title IS NOT NULL;
CREATE INDEX idx_sessions_updated ON sessions(updated_at DESC);
CREATE INDEX idx_sessions_source ON sessions(source, updated_at DESC);
CREATE INDEX idx_sessions_parent ON sessions(parent_id);

-- One row per stored message. `seq` orders a session's messages; rows that left the active
-- transcript (compaction, undo) keep `active = 0` and stay searchable.
CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT,
    parts TEXT,
    -- The plain words of the message: the only text FTS sees, so an image's base64 (in
    -- `parts`) never reaches the index.
    search_text TEXT,
    tool_calls TEXT,
    -- Tool call names and arguments, without JSON keys, for the index.
    tool_text TEXT,
    tool_call_id TEXT,
    name TEXT,
    reasoning TEXT,
    provider_data TEXT,
    finish_reason TEXT,
    timestamp REAL NOT NULL,
    active INTEGER NOT NULL DEFAULT 1,
    compacted INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX idx_messages_session_seq ON messages(session_id, seq);
CREATE INDEX idx_messages_session_active ON messages(session_id, active, seq);

CREATE TABLE state_meta (
    key TEXT PRIMARY KEY,
    value TEXT
);
"#;

const FTS_SQL: &str = r#"
CREATE VIRTUAL TABLE messages_fts USING fts5(
    search_text, name, tool_text,
    content='messages', content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, search_text, name, tool_text)
    VALUES (new.id, new.search_text, new.name, new.tool_text);
END;

CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, search_text, name, tool_text)
    VALUES ('delete', old.id, old.search_text, old.name, old.tool_text);
END;

CREATE TRIGGER messages_fts_update AFTER UPDATE OF search_text, name, tool_text ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, search_text, name, tool_text)
    VALUES ('delete', old.id, old.search_text, old.name, old.tool_text);
    INSERT INTO messages_fts(rowid, search_text, name, tool_text)
    VALUES (new.id, new.search_text, new.name, new.tool_text);
END;

-- Rows written before this migration (none on a fresh database) enter the index.
INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
"#;

// When a session was closed and why (`mcp_complete`, `mcp_timeout` ...); both NULL while it
// is live or was never closed.
const END_SQL: &str = r#"
ALTER TABLE sessions ADD COLUMN ended_at REAL;
ALTER TABLE sessions ADD COLUMN end_reason TEXT;
"#;

/// The schema version recorded in `conn` (0 for an empty database). Only reads.
pub(crate) fn current_version(conn: &Connection) -> Result<i64> {
    let recorded = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'";
    if !conn.prepare(recorded)?.exists([])? {
        return Ok(0);
    }
    let version: Option<i64> =
        conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| row.get(0))?;
    Ok(version.unwrap_or(0))
}

/// Apply every migration `conn` lacks, up to `target` (normally [`SCHEMA_VERSION`]).
pub(crate) fn migrate_to(conn: &mut Connection, target: i64) -> Result<()> {
    for &(version, name, sql) in MIGRATIONS.iter().filter(|(v, _, _)| *v <= target) {
        // Re-read inside the write lock: another process may have migrated meanwhile.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let have = current_version(&tx)?;
        if have >= version {
            continue;
        }
        tx.execute_batch(MIGRATIONS_TABLE)?;
        tx.execute_batch(sql).with_context(|| format!("schema migration {version} ({name}) failed"))?;
        tx.execute(
            "INSERT INTO schema_migrations(version, name, applied_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![version, name, now_secs()],
        )?;
        tx.commit()?;
        tracing::debug!(version, name, "applied state schema migration");
    }
    Ok(())
}

/// Bring `conn` up to the current schema, refusing a database from a newer build.
pub(crate) fn prepare(conn: &mut Connection) -> Result<()> {
    let found = current_version(conn)?;
    if found > SCHEMA_VERSION {
        return Err(StateError::SchemaTooNew { found, supported: SCHEMA_VERSION }.into());
    }
    // A database that is up to date is only read: opening one never waits for a writer.
    if found < SCHEMA_VERSION {
        migrate_to(conn, SCHEMA_VERSION)?;
    }
    Ok(())
}
