//! What the connector keeps on disk under `<home>/a2a/`:
//!
//! - `tokens.json`: the tokens other agents use to reach C-lite, one per peer, as SHA-256
//!   digests. A token is shown once, when it is created, and never stored.
//! - `outbound.json`: the tasks C-lite has sent to other agents (who, which task, its last
//!   known state), so `agent_task` still finds them in a later session.
//!
//! Both files are small, written atomically, under a file lock (never held across an await).

use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use clite_core::Paths;
use clite_state::FileLock;

/// Bytes of randomness in a token.
pub const TOKEN_BYTES: usize = 32;
/// Tokens start with this, so one found in a log is recognisable.
pub const TOKEN_PREFIX: &str = "clite_a2a_";
/// Outbound records kept (oldest dropped first).
pub const KEEP_OUTBOUND: usize = 200;

pub fn dir(paths: &Paths) -> PathBuf {
    paths.home.join("a2a")
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn read_list<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

fn write_list<T: Serialize>(path: &Path, items: &[T]) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(items).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    clite_core::io::atomic_write(path, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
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
        let _lock = FileLock::acquire(&self.lock)?;
        let mut records: Vec<TokenRecord> = read_list(&self.path);
        records.retain(|r| r.peer != peer);
        records.push(TokenRecord {
            peer: peer.to_string(),
            digest: digest(&token),
            created_at: now(),
            last_used_at: None,
        });
        write_list(&self.path, &records)?;
        Ok(token)
    }

    /// Remove `peer`'s token; `true` when there was one.
    pub fn revoke(&self, peer: &str) -> std::io::Result<bool> {
        let _lock = FileLock::acquire(&self.lock)?;
        let mut records: Vec<TokenRecord> = read_list(&self.path);
        let before = records.len();
        records.retain(|r| r.peer != peer);
        if records.len() == before {
            return Ok(false);
        }
        write_list(&self.path, &records)?;
        Ok(true)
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

    /// Note that `peer`'s token was just used (best effort).
    pub fn touch(&self, peer: &str) {
        let Ok(_lock) = FileLock::acquire(&self.lock) else { return };
        let mut records: Vec<TokenRecord> = read_list(&self.path);
        if let Some(record) = records.iter_mut().find(|r| r.peer == peer) {
            record.last_used_at = Some(now());
            let _ = write_list(&self.path, &records);
        }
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
        let _lock = FileLock::acquire(&self.lock)?;
        let mut records: Vec<OutboundRecord> = read_list(&self.path);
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
        write_list(&self.path, &records)
    }
}
