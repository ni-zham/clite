//! Session storage and memory.
//!
//! * [`SessionDb`]: sessions and their transcripts in SQLite (WAL, FTS5 search, numbered
//!   migrations). Every multi-row write is one transaction that rolls back on any failure.
//! * [`MemoryStore`]: the two bounded memory files, `MEMORY.md` and `USER.md`.
//! * [`journal::Journal`]: an fsynced, append-only log of every session write, replayable
//!   into the database after a crash.
//!
//! Ported from `clite/state/` and `clite/agent/memory/store.py`.

use serde::{Deserialize, Serialize};

use clite_core::Usage;

mod db;
mod export;
pub mod insights;
pub mod journal;
mod lock;
pub use lock::{FileLock, InstanceLock};
pub mod memory;
pub mod schema;
pub mod search;
pub mod threats;

pub use db::{ListFilter, PruneOptions, SearchOptions, SessionDb, StoredMessage, UsageTotals};
pub use memory::{
    DEFAULT_MEMORY_CHAR_LIMIT, DEFAULT_USER_CHAR_LIMIT, ENTRY_DELIMITER, MemoryOutcome, MemoryStore,
    MemoryTarget, memory_write_guard,
};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub source: String,
    pub model: String,
    pub parent_id: Option<String>,
    /// Unix seconds.
    pub created_at: f64,
    pub updated_at: f64,
    pub message_count: u64,
    pub usage: Usage,
    pub pinned: bool,
    pub archived: bool,
}

/// When and why a session was closed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEnd {
    /// Unix seconds.
    pub ended_at: f64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub title: String,
    pub role: String,
    pub snippet: String,
    pub timestamp: f64,
}

/// Errors callers may want to tell apart (`anyhow::Error::downcast_ref::<StateError>()`).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StateError {
    #[error("no session {0:?}")]
    SessionNotFound(String),
    #[error("session {0:?} already exists")]
    SessionExists(String),
    #[error("{needle:?} matches {} sessions: {}; type more of the id", candidates.len(), candidates.join(", "))]
    AmbiguousSession { needle: String, candidates: Vec<String> },
    #[error("title must not be empty")]
    EmptyTitle,
    #[error(
        "the session database is at schema version {found}, newer than this build supports ({supported}); upgrade clite"
    )]
    SchemaTooNew { found: i64, supported: i64 },
}

/// Sortable session id: UTC timestamp plus a short random suffix (`20261213_101500_1a2b3c4d`).
pub fn new_session_id() -> String {
    let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}_{}", &random[..8])
}

/// Now, in Unix seconds.
pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn new_session_ids_are_unique_and_sortable() {
        let (a, b) = (super::new_session_id(), super::new_session_id());
        assert_ne!(a, b);
        assert!(a[..8].chars().all(|c| c.is_ascii_digit()));
        assert_eq!(a.len(), "20261213_101500_1a2b3c4d".len());
    }
}
