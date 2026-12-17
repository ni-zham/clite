//! The process-wide set of credential values that redaction masks (the registry half of
//! `core/redact.py`).
//!
//! It lives here, below every other crate, so that code which may not depend on the redactor
//! (the providers, which hold OAuth tokens) can still register what it holds. The redactor in
//! `clite-tools` (`gate::redact`) masks every value registered here, also in its encoded forms;
//! [`scrub`] is the plain exact-value replacement for crates without it.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use serde_json::Value;

pub const REDACTED: &str = "[REDACTED]";
/// Shorter values cannot be told from ordinary text and are never registered.
pub const MIN_SECRET_LENGTH: usize = 8;
/// The token fields of an OAuth token set that are secrets.
pub const OAUTH_TOKEN_FIELDS: &[&str] = &["access_token", "refresh_token"];

static VALUES: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));

/// Register an arbitrary secret value (e.g. an OAuth access token) for redaction.
pub fn register(value: &str) {
    if value.chars().count() >= MIN_SECRET_LENGTH {
        VALUES.lock().unwrap_or_else(|e| e.into_inner()).insert(value.to_string());
    }
}

pub fn unregister(value: &str) {
    VALUES.lock().unwrap_or_else(|e| e.into_inner()).remove(value);
}

/// Every registered value.
pub fn values() -> HashSet<String> {
    VALUES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The token values of one provider's OAuth token set (`{"access_token", "refresh_token", ...}`).
pub fn oauth_tokens(data: &serde_json::Map<String, Value>) -> Vec<String> {
    OAUTH_TOKEN_FIELDS
        .iter()
        .filter_map(|field| data.get(*field).and_then(Value::as_str))
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

/// Register every token of an OAuth store (`{"providers": {"<name>": {token set}}}`).
pub fn register_oauth_store(store: &Value) {
    let Some(providers) = store.get("providers").and_then(Value::as_object) else { return };
    for data in providers.values().filter_map(Value::as_object) {
        for token in oauth_tokens(data) {
            register(&token);
        }
    }
}

/// Register every token and client secret of the MCP OAuth store
/// (`{"servers": {"<name>": {"access_token", "refresh_token", "client_secret", ...}}}`).
pub fn register_mcp_oauth_store(store: &Value) {
    let Some(servers) = store.get("servers").and_then(Value::as_object) else { return };
    for data in servers.values().filter_map(Value::as_object) {
        for token in oauth_tokens(data) {
            register(&token);
        }
        if let Some(secret) = data.get("client_secret").and_then(Value::as_str) {
            register(secret);
        }
    }
}

/// Register the tokens of the MCP OAuth store at `path` (`<home>/mcp-auth.json`), if it exists.
pub fn register_mcp_oauth_file(path: &Path) {
    if let Some(store) =
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        register_mcp_oauth_store(&store);
    }
}

/// Register the tokens of the OAuth store at `path` (`<home>/auth.json`), if it exists.
pub fn register_oauth_file(path: &Path) {
    if let Some(store) =
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        register_oauth_store(&store);
    }
}

/// `text` with every registered value replaced, longest first (exact matches only; the
/// redactor in `clite-tools` also catches encoded forms and key shapes).
pub fn scrub(text: &str) -> String {
    let values = values();
    if values.is_empty() {
        return text.to_string();
    }
    let mut sorted: Vec<&String> = values.iter().collect();
    sorted.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for value in sorted {
        if out.contains(value.as_str()) {
            out = out.replace(value.as_str(), REDACTED);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_tokens_are_registered_and_scrubbed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"version": 1, "providers": {"lab": {"access_token": "fake-core-access-not-real",
                "refresh_token": "fake-core-refresh-not-real", "token_type": "Bearer"}, "odd": "x"}}"#,
        )
        .unwrap();
        register_oauth_file(&path);
        let text = "Authorization: Bearer fake-core-access-not-real; refresh=fake-core-refresh-not-real";
        assert_eq!(scrub(text), "Authorization: Bearer [REDACTED]; refresh=[REDACTED]");
        assert!(!values().contains("Bearer"), "the token type is not a secret");
        unregister("fake-core-access-not-real");
        unregister("fake-core-refresh-not-real");
        assert_eq!(scrub(text), text);
        register_oauth_file(&dir.path().join("missing.json"));
        register("short");
        assert!(!values().contains("short"));
    }
}
