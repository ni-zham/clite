//! What the connector keeps on disk under `<home>/a2a/`:
//!
//! - `tokens.json`: the tokens other agents use to reach C-lite, one per peer, as SHA-256
//!   digests. A token is shown once, when it is created, and never stored.
//! - `outbound.json`: the tasks C-lite has sent to other agents (who, which task, its last
//!   known state), so `agent_task` still finds them in a later session.
//! - `tasks/<id>.json`: the tasks other agents sent, one file each, so a restart keeps them:
//!   what came in, the result or the question, and the work under way. Only the process that
//!   listens writes them.
//! - `inbox/<id>/`: the files that came with a task. They go when the task is forgotten.
//!
//! The files are small and written atomically; the first two, which every process of the home
//! may change, under a file lock (never held across an await).

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use clite_core::Paths;
use clite_core::io::{atomic_write_private, read_json, update_json};

use crate::trace::Trace;
use crate::types::Task;

/// Bytes of randomness in a token.
pub const TOKEN_BYTES: usize = 32;
/// Tokens start with this, so one found in a log is recognisable.
pub const TOKEN_PREFIX: &str = "clite_a2a_";
/// Outbound records kept (oldest dropped first).
pub const KEEP_OUTBOUND: usize = 200;

pub fn dir(paths: &Paths) -> PathBuf {
    paths.home.join("a2a")
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn read_list<T: DeserializeOwned>(path: &Path) -> Vec<T> {
    read_json(path)
        .unwrap_or_else(|e| {
            tracing::warn!("agents: {e}");
            None
        })
        .unwrap_or_default()
}

// ── incoming tokens ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenRecord {
    pub peer: String,
    pub digest: String,
    pub created_at: f64,
    #[serde(default)]
    pub last_used_at: Option<f64>,
}

pub fn digest(token: &str) -> String {
    let hash = Sha256::digest(token.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

pub struct TokenStore {
    path: PathBuf,
    lock: PathBuf,
}

impl TokenStore {
    pub fn for_home(paths: &Paths) -> Self {
        TokenStore::at(&dir(paths))
    }

    pub fn at(dir: &Path) -> Self {
        TokenStore { path: dir.join("tokens.json"), lock: dir.join(".tokens.lock") }
    }

    pub fn list(&self) -> Vec<TokenRecord> {
        read_list(&self.path)
    }

    /// A new token for `peer`, replacing any earlier one. Returned once; only its hash is kept.
    pub fn create(&self, peer: &str) -> std::io::Result<String> {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        let token =
            format!("{TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes));
        update_json(&self.path, &self.lock, |records: &mut Vec<TokenRecord>| {
            records.retain(|r| r.peer != peer);
            records.push(TokenRecord {
                peer: peer.to_string(),
                digest: digest(&token),
                created_at: now(),
                last_used_at: None,
            });
            ((), true)
        })?;
        Ok(token)
    }

    /// Remove `peer`'s token; `true` when there was one.
    pub fn revoke(&self, peer: &str) -> std::io::Result<bool> {
        update_json(&self.path, &self.lock, |records: &mut Vec<TokenRecord>| {
            let before = records.len();
            records.retain(|r| r.peer != peer);
            let removed = records.len() < before;
            (removed, removed)
        })
    }

    /// The peer this token belongs to, compared in constant time against every record.
    pub fn verify(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let wanted = digest(token);
        let mut found = None;
        for record in read_list::<TokenRecord>(&self.path) {
            if bool::from(record.digest.as_bytes().ct_eq(wanted.as_bytes())) {
                found = Some(record.peer);
            }
        }
        found
    }

    /// Note that `peer`'s token was just used, to the minute (best effort).
    pub fn touch(&self, peer: &str) {
        let now = now();
        let noted = |r: &TokenRecord| r.last_used_at.is_some_and(|at| (now - at).abs() < 60.0);
        if self.list().iter().any(|r| r.peer == peer && noted(r)) {
            return;
        }
        let _ = update_json(&self.path, &self.lock, |records: &mut Vec<TokenRecord>| {
            let record = records.iter_mut().find(|r| r.peer == peer);
            let known = record.is_some();
            if let Some(record) = record {
                record.last_used_at = Some(now);
            }
            ((), known)
        });
    }
}

// ── tasks sent to other agents ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundRecord {
    pub task_id: String,
    pub context_id: String,
    pub peer: String,
    pub summary: String,
    pub state: String,
    pub created_at: f64,
    pub updated_at: f64,
    #[serde(default)]
    pub session_id: String,
}

pub struct OutboundStore {
    path: PathBuf,
    lock: PathBuf,
}

impl OutboundStore {
    pub fn for_home(paths: &Paths) -> Self {
        OutboundStore::at(&dir(paths))
    }

    pub fn at(dir: &Path) -> Self {
        OutboundStore { path: dir.join("outbound.json"), lock: dir.join(".outbound.lock") }
    }

    pub fn list(&self) -> Vec<OutboundRecord> {
        read_list(&self.path)
    }

    pub fn get(&self, task_id: &str) -> Option<OutboundRecord> {
        self.list().into_iter().find(|r| r.task_id == task_id)
    }

    /// Insert or update the record of `task_id`.
    pub fn upsert(&self, mut record: OutboundRecord) -> std::io::Result<()> {
        update_json(&self.path, &self.lock, |records: &mut Vec<OutboundRecord>| {
            record.updated_at = now();
            match records.iter_mut().find(|r| r.task_id == record.task_id) {
                Some(existing) => {
                    existing.state = record.state;
                    existing.updated_at = record.updated_at;
                    if !record.context_id.is_empty() {
                        existing.context_id = record.context_id;
                    }
                }
                None => {
                    if record.created_at == 0.0 {
                        record.created_at = record.updated_at;
                    }
                    records.push(record);
                }
            }
            let excess = records.len().saturating_sub(KEEP_OUTBOUND);
            records.drain(..excess);
            ((), true)
        })
    }
}

// ── tasks received from other agents ─────────────────────────────────────────────────────

/// A task another agent sent, with what a restart needs to answer for it or go on with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboundRecord {
    pub peer: String,
    pub created_at: f64,
    pub task: Task,
    pub trace: Trace,
    /// The messages it took; one of them sent again does not run twice.
    pub message_ids: Vec<String>,
    /// The agent session that works on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The work under way. It stays when C-lite stops in the middle, for the next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub prompt: String,
    pub started_at: f64,
    /// The session holds the prompt, so the work goes on there instead of starting over.
    #[serde(default)]
    pub in_session: bool,
    /// How many processes took this run up, less those that stopped in an orderly way.
    pub attempts: u32,
}

impl RunRecord {
    pub fn new(prompt: String) -> Self {
        RunRecord { prompt, started_at: now(), in_session: false, attempts: 1 }
    }

    /// What is left of `limit`, which counts from the first start and goes on while C-lite is down.
    pub fn left(&self, limit: Duration) -> Duration {
        let spent = Duration::try_from_secs_f64((now() - self.started_at).max(0.0)).unwrap_or(limit);
        limit.saturating_sub(spent)
    }
}

pub struct InboundStore {
    /// `<home>/a2a`
    home: PathBuf,
    dir: PathBuf,
}

impl InboundStore {
    pub fn for_home(paths: &Paths) -> Self {
        InboundStore::at(&dir(paths))
    }

    pub fn at(dir: &Path) -> Self {
        InboundStore { home: dir.to_path_buf(), dir: dir.join("tasks") }
    }

    /// Where the files that come with a task are kept.
    pub fn inbox(&self, task_id: &str) -> PathBuf {
        self.home.join("inbox").join(task_id)
    }

    fn path(&self, task_id: &str) -> PathBuf {
        self.dir.join(format!("{task_id}.json"))
    }

    /// Every task on disk, the oldest first. A file that cannot be read is left where it is.
    pub fn load(&self) -> Vec<InboundRecord> {
        let Ok(files) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut records: Vec<InboundRecord> = files
            .flatten()
            .map(|f| f.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .filter_map(|path| {
                let read = read_json::<InboundRecord>(&path).map_err(|e| e.to_string()).and_then(|r| {
                    let record = r.ok_or_else(|| "it is empty".to_string())?;
                    match self.path(&record.task.id) == path {
                        true => Ok(record),
                        false => Err(format!("it holds task {}", record.task.id)),
                    }
                });
                read.inspect_err(|e| tracing::warn!("agents: {} is skipped: {e}", path.display())).ok()
            })
            .collect();
        records.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        records
    }

    pub fn put(&self, record: &InboundRecord) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(record).map_err(std::io::Error::other)?;
        atomic_write_private(&self.path(&record.task.id), text.as_bytes())
    }

    /// Forget a task and the files that came with it.
    pub fn remove(&self, task_id: &str) {
        let _ = std::fs::remove_file(self.path(task_id));
        let _ = std::fs::remove_dir_all(self.inbox(task_id));
    }
}
