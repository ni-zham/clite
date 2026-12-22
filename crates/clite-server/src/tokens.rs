//! Named tokens for `clite-rust serve`, stored as hashes (port of `server/tokens.py`).
//!
//! A token is shown once, when it is created, and never stored: `tokens.json` keeps a SHA-256
//! digest, so a copy of the home directory hands nobody a working credential. Each token has
//! a name (so it can be revoked alone), an optional expiry and a note of when it was last used.
//!
//! The one-off token in `CLITE_SESSION_TOKEN` is not in here: that is what a parent process
//! hands a child, and it lives only as long as that process.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use clite_core::io::{read_json, update_json};

/// Long enough that guessing is hopeless; the file only ever holds its hash.
pub const TOKEN_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenRecord {
    pub name: String,
    pub digest: String,
    pub created_at: f64,
    #[serde(default)]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub last_used_at: Option<f64>,
}

impl TokenRecord {
    pub fn expired_at(&self, now: f64) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }
    pub fn expired(&self) -> bool {
        self.expired_at(now())
    }
    pub fn summary(&self) -> Value {
        json!({
            "name": self.name,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "last_used_at": self.last_used_at,
            "expired": self.expired(),
        })
    }
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn token_digest(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A fresh random token, URL-safe.
pub fn new_secret() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::getrandom(&mut bytes).expect("the OS random source failed");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Equal strings, compared in constant time.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenError(pub String);

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TokenError {}

/// The named tokens of one home. Changes are serialized across threads and processes.
#[derive(Debug, Clone)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        TokenStore { path: path.into() }
    }
    /// `<home>/tokens.json`.
    pub fn for_home(home: &Path) -> Self {
        TokenStore::new(home.join("tokens.json"))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Vec<TokenRecord> {
        let document = read_json::<Value>(&self.path).unwrap_or_else(|e| {
            tracing::warn!("access tokens: {e}");
            None
        });
        records_of(&document.unwrap_or_default())
    }

    /// Change the records under the file's lock, saving when `change` says so.
    fn change<R>(&self, change: impl FnOnce(&mut Vec<TokenRecord>) -> (R, bool)) -> Result<R, TokenError> {
        let mut lock = self.path.as_os_str().to_owned();
        lock.push(".lock");
        update_json(&self.path, Path::new(&lock), |document: &mut Value| {
            let mut records = records_of(document);
            let (result, changed) = change(&mut records);
            if changed {
                *document = json!({ "tokens": records });
            }
            (result, changed)
        })
        .map_err(|e| TokenError(format!("could not change the token file: {e}")))
    }

    pub fn list(&self) -> Vec<TokenRecord> {
        self.load()
    }

    pub fn get(&self, name: &str) -> Option<TokenRecord> {
        let wanted = name.trim();
        self.load().into_iter().find(|r| r.name == wanted)
    }

    /// Make a token and return `(record, plaintext)`. The plaintext is not stored.
    pub fn create(&self, name: &str, ttl_days: Option<f64>) -> Result<(TokenRecord, String), TokenError> {
        self.create_at(name, ttl_days, now())
    }

    pub fn create_at(
        &self,
        name: &str,
        ttl_days: Option<f64>,
        at: f64,
    ) -> Result<(TokenRecord, String), TokenError> {
        let clean = check_name(name)?;
        if let Some(days) = ttl_days
            && (!days.is_finite() || days <= 0.0)
        {
            return Err(TokenError("token lifetime must be a finite, positive number of days".into()));
        }
        let secret = new_secret();
        let record = TokenRecord {
            name: clean,
            digest: token_digest(&secret),
            created_at: at,
            expires_at: ttl_days.map(|d| at + d * 86_400.0),
            last_used_at: None,
        };
        let added = self.change(|records| {
            let free = records.iter().all(|r| r.name != record.name);
            if free {
                records.push(record.clone());
            }
            (free, free)
        })?;
        if !added {
            let name = &record.name;
            return Err(TokenError(format!("a token named '{name}' already exists; revoke it first")));
        }
        Ok((record, secret))
    }

    pub fn revoke(&self, name: &str) -> Result<bool, TokenError> {
        self.change(|records| {
            let before = records.len();
            records.retain(|r| r.name != name.trim());
            let removed = records.len() < before;
            (removed, removed)
        })
    }

    /// The record a presented token belongs to, or None. Digests are compared, every one of
    /// them and in constant time, so timing says nothing about which name it matched.
    pub fn verify(&self, token: &str) -> Option<TokenRecord> {
        self.verify_at(token, now())
    }

    pub fn verify_at(&self, token: &str, at: f64) -> Option<TokenRecord> {
        if token.is_empty() {
            return None;
        }
        let wanted = token_digest(token);
        let mut found = None;
        for record in self.load() {
            if same_secret(&record.digest, &wanted) {
                found = Some(record);
            }
        }
        found.filter(|r| !r.expired_at(at))
    }

    pub fn touch(&self, name: &str) {
        let _ = self.change(|records| {
            let record = records.iter_mut().find(|r| r.name == name);
            let known = record.is_some();
            if let Some(record) = record {
                record.last_used_at = Some(now());
            }
            ((), known)
        });
    }
}

/// The records in the token file; an entry that is not one is left out.
fn records_of(document: &Value) -> Vec<TokenRecord> {
    let entries = document.get("tokens").and_then(Value::as_array);
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value::<TokenRecord>(entry.clone()).ok())
        .filter(|r| {
            r.created_at.is_finite()
                && r.expires_at.is_none_or(f64::is_finite)
                && r.last_used_at.is_none_or(f64::is_finite)
        })
        .collect()
}

fn check_name(name: &str) -> Result<String, TokenError> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err(TokenError("a token needs a name".into()));
    }
    if clean.chars().count() > 64 {
        return Err(TokenError("a token name is at most 64 characters".into()));
    }
    if !clean.chars().all(|c| c.is_alphanumeric() || "-_. ".contains(c)) {
        return Err(TokenError(
            "a token name may hold letters, digits, spaces, dashes, dots and underscores".into(),
        ));
    }
    Ok(clean.to_string())
}
