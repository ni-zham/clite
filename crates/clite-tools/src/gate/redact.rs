//! Redaction: keep credentials out of transcripts and logs (port of `core/redact.py`).
//!
//! Two layers: the exact values of every known credential (certain), and shape-based patterns
//! for well-known key formats (best effort). Redaction is one-way.
//!
//! A known value is also masked in the forms a command turns it into to slip past an exact
//! match: reversed (`rev`), hex (`xxd -p`), and base64, standard or URL-safe, padded or not, at
//! each of the three byte offsets it can start at inside a longer encoded text, and wrapped
//! over lines. A value encoded some other way (compressed, encrypted, split up) is not
//! recognised: this keeps honest output clean, it cannot stop a program bent on smuggling a key
//! out.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, Once};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use once_cell::sync::Lazy;
use regex::Regex;

use super::env::{known_secret_names, numbered_names};

pub const REDACTED: &str = "[REDACTED]";
const MIN_SECRET_LENGTH: usize = 8;
/// The shortest encoded run masked on its own: shorter runs turn up in ordinary text by chance.
const MIN_ENCODED_LENGTH: usize = 12;

/// Every name a loaded `.env` defined.
static LOADED_NAMES: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));
static DEFAULT_ENV_LOADED: Once = Once::new();

/// Register an arbitrary secret value (e.g. an OAuth access token) for redaction. The set is
/// shared with every crate through `clite_core::credentials`: the providers register the OAuth
/// tokens they load or receive there.
pub fn register_credential_value(value: &str) {
    clite_core::credentials::register(value);
}

pub fn unregister_credential_value(value: &str) {
    clite_core::credentials::unregister(value);
}

pub fn credential_values() -> HashSet<String> {
    clite_core::credentials::values()
}

/// Record a `.env` file's entries: their names are credentials, their values are masked.
pub fn register_env_entries(entries: &[(String, String)]) {
    let mut names = LOADED_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    for (name, value) in entries {
        names.insert(name.clone());
        register_credential_value(value);
    }
}

/// Names loaded from `.env` files so far.
pub fn loaded_secret_names() -> HashSet<String> {
    LOADED_NAMES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The default home's `.env` (and the Python home's), read once, so that `redact` without a
/// context still knows the values; and the OAuth tokens of its `auth.json` and `mcp-auth.json`,
/// so a process that never logged in itself still masks them (in a log it tails, for instance).
fn load_default_env() {
    DEFAULT_ENV_LOADED.call_once(|| {
        let paths = clite_core::Paths::resolve(None);
        register_env_entries(&paths.load_secrets());
        clite_core::credentials::register_oauth_file(&paths.home.join("auth.json"));
        clite_core::credentials::register_mcp_oauth_file(&paths.home.join("mcp-auth.json"));
    });
}

/// Every environment variable known to hold a credential: the names a loaded `.env` defined,
/// every provider and platform key, and the numbered variants (`NAME_2` .. `NAME_9`) present
/// in the environment.
pub fn secret_names() -> HashSet<String> {
    let mut names: HashSet<String> = known_secret_names().iter().map(|n| n.to_string()).collect();
    names.extend(loaded_secret_names());
    let numbered: Vec<String> =
        numbered_names(&names).into_iter().filter(|n| std::env::var_os(n).is_some()).collect();
    names.extend(numbered);
    names
}

static PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"\bsk-[A-Za-z0-9_\-]{16,}",
        r"\bgh[pousr]_[A-Za-z0-9]{20,}",
        r"\bxox[baprs]-[A-Za-z0-9\-]{10,}",
        r"\bAKIA[0-9A-Z]{16}\b",
        r"\bAIza[0-9A-Za-z_\-]{30,}",
        r"\b\d{8,10}:[A-Za-z0-9_\-]{35}\b",
        r"(?i)\b(bearer)\s+[A-Za-z0-9_\-\.=]{16,}",
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("redaction pattern"))
    .collect()
});

static WRAPPED_BASE64: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?:[A-Za-z0-9+/_-]{16,}={0,2}[ \t]*\r?\n)+[A-Za-z0-9+/_-]*={0,2}").expect("wrapped")
});

static FORMS_CACHE: Lazy<Mutex<HashMap<String, Vec<String>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn url_safe(run: &str) -> String {
    run.replace('+', "-").replace('/', "_")
}

/// The forms of `value` an encoding command prints: reversed, hex, and the base64 runs that do
/// not depend on the bytes around it, at each of the three offsets, in both alphabets.
pub fn encoded_forms(value: &str) -> Vec<String> {
    if let Some(cached) = FORMS_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(value) {
        return cached.clone();
    }
    let raw = value.as_bytes();
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let mut forms: BTreeSet<String> = BTreeSet::new();
    forms.insert(value.chars().rev().collect());
    forms.insert(hex.to_uppercase());
    forms.insert(hex);
    let reversed: Vec<u8> = raw.iter().rev().copied().collect();
    for data in [raw, reversed.as_slice()] {
        for offset in 0..3usize {
            let mut padded = vec![0u8; offset];
            padded.extend_from_slice(data);
            let encoded = STANDARD.encode(&padded);
            let start = if offset > 0 { 4 } else { 0 };
            let end = 4 * ((offset + data.len()) / 3);
            if end > start && end <= encoded.len() {
                let run = &encoded[start..end];
                forms.insert(run.to_string());
                forms.insert(url_safe(run));
            }
        }
    }
    let mut out: Vec<String> =
        forms.into_iter().filter(|f| f.chars().count() >= MIN_ENCODED_LENGTH).collect();
    out.sort_by_key(|f| std::cmp::Reverse(f.len()));
    let mut cache = FORMS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() > 512 {
        cache.clear();
    }
    cache.insert(value.to_string(), out.clone());
    out
}

/// Wrapped base64 blocks that encode a secret, replaced whole.
fn mask_wrapped_base64(text: &str, forms: &[String]) -> String {
    WRAPPED_BASE64
        .replace_all(text, |caps: &regex::Captures| {
            let block = &caps[0];
            let joined: String = block.chars().filter(|c| !c.is_whitespace()).collect();
            if forms.iter().any(|f| joined.contains(f.as_str())) {
                format!("{REDACTED}{}", if block.ends_with('\n') { "\n" } else { "" })
            } else {
                block.to_string()
            }
        })
        .into_owned()
}

/// Every credential value known now.
fn known_values() -> HashSet<String> {
    load_default_env();
    let mut values: HashSet<String> = secret_names()
        .into_iter()
        .filter_map(|n| std::env::var(&n).ok())
        .filter(|v| v.chars().count() >= MIN_SECRET_LENGTH)
        .collect();
    values.extend(credential_values());
    values
}

/// `text` with known secret values (also reversed, hex- or base64-encoded) and key-shaped
/// strings replaced.
pub fn redact(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let values = known_values();
    let mut sorted: Vec<&String> = values.iter().collect();
    sorted.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut text = text.to_string();
    for value in &sorted {
        if text.contains(value.as_str()) {
            text = text.replace(value.as_str(), REDACTED);
        }
    }
    let mut forms: Vec<String> =
        values.iter().flat_map(|v| encoded_forms(v)).collect::<BTreeSet<String>>().into_iter().collect();
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    if !forms.is_empty() && text.contains('\n') {
        text = mask_wrapped_base64(&text, &forms);
    }
    for form in &forms {
        if text.contains(form.as_str()) {
            text = text.replace(form.as_str(), REDACTED);
        }
    }
    for pattern in PATTERNS.iter() {
        if pattern.is_match(&text) {
            text = pattern
                .replace_all(&text, |caps: &regex::Captures| match caps.get(1) {
                    Some(word) => format!("{} {REDACTED}", word.as_str()),
                    None => REDACTED.to_string(),
                })
                .into_owned();
        }
    }
    text
}
