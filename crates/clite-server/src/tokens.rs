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

use clite_state::FileLock;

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

    fn lock(&self) -> Result<FileLock, TokenError> {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".lock");
        FileLock::acquire(Path::new(&name))
            .map_err(|e| TokenError(format!("could not lock the token file: {e}")))
    }

    fn load(&self) -> Vec<TokenRecord> {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return Vec::new() };
        let Ok(document) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
        let Some(entries) = document.get("tokens").and_then(Value::as_array) else { return Vec::new() };
        entries
            .iter()
            .filter_map(|entry| serde_json::from_value::<TokenRecord>(entry.clone()).ok())
            .filter(|r| {
                r.created_at.is_finite()
                    && r.expires_at.is_none_or(f64::is_finite)
                    && r.last_used_at.is_none_or(f64::is_finite)
            })
            .collect()
    }

    fn save(&self, records: &[TokenRecord]) -> Result<(), TokenError> {
        let text = serde_json::to_string_pretty(&json!({ "tokens": records })).unwrap_or_default() + "\n";
        write_private(&self.path, &text)
            .map_err(|e| TokenError(format!("could not save the token file: {e}")))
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
        let _lock = self.lock()?;
        let mut records = self.load();
        if records.iter().any(|r| r.name == clean) {
            return Err(TokenError(format!("a token named '{clean}' already exists; revoke it first")));
        }
        let secret = new_secret();
        let record = TokenRecord {
            name: clean,
            digest: token_digest(&secret),
            created_at: at,
            expires_at: ttl_days.map(|d| at + d * 86_400.0),
            last_used_at: None,
        };
        records.push(record.clone());
        self.save(&records)?;
        Ok((record, secret))
    }

    pub fn revoke(&self, name: &str) -> Result<bool, TokenError> {
        let clean = name.trim();
        let _lock = self.lock()?;
        let records = self.load();
        let kept: Vec<TokenRecord> = records.iter().filter(|r| r.name != clean).cloned().collect();
        if kept.len() == records.len() {
            return Ok(false);
        }
        self.save(&kept)?;
        Ok(true)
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
        let Ok(_lock) = self.lock() else { return };
        let mut records = self.load();
        let at = now();
        let mut changed = false;
        for record in records.iter_mut().filter(|r| r.name == name) {
            record.last_used_at = Some(at);
            changed = true;
        }
        if changed {
            let _ = self.save(&records);
        }
    }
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

/// Write `text` to `path` atomically, readable by the owner only.
pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}
