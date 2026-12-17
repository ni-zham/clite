//! OAuth for Streamable HTTP MCP servers (the MCP 2025-06-18 authorization flow). C-lite
//! (Python) only sends the bearer header the user configured; this is clite-rust's own.
//!
//! `clite-rust mcp login <name>`:
//!
//! 1. posts an unauthenticated request; the server answers 401 with a `WWW-Authenticate:
//!    Bearer resource_metadata="..."` header (RFC 9728). Without that parameter the well-known
//!    locations under the server's origin are tried;
//! 2. reads the protected resource metadata for its `authorization_servers`, then the
//!    authorization server's metadata (RFC 8414, with the OpenID Connect location as fallback);
//! 3. uses `oauth.client_id` from the server's config, or registers a client dynamically
//!    (RFC 7591) when the authorization server offers a `registration_endpoint`;
//! 4. runs the authorization code flow with PKCE (S256), a random `state` and the `resource`
//!    parameter (RFC 8707), the redirect landing on a one-shot listener on 127.0.0.1;
//! 5. stores the tokens in `<home>/mcp-auth.json` (owner-only, mode 0600, like `auth.json`).
//!
//! Requests to the server then carry `Authorization: Bearer <token>` (unless the config sets an
//! `Authorization` header itself, or `oauth: false`). A token about to expire is refreshed
//! before the request, and a 401 triggers one refresh and one retry. Tokens are only ever sent
//! to the URL they were issued for: a server whose `url` changed needs a new login. Every token
//! and client secret read or written here is registered for redaction.
//!
//! ```yaml
//! mcp_servers:
//!   remote:
//!     url: https://mcp.example.com/mcp
//!     oauth:
//!       client_id: ""            # empty: dynamic client registration
//!       client_secret: ${VAR}    # only for a confidential client
//!       scope: ""                # empty: what the server's 401 or metadata asks for
//!       callback_port: 0         # 0: any free port (a pre-registered client needs a fixed one)
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clite_core::Paths;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::client::McpError;
use super::{PROTOCOL_VERSION, py_str, truthy};

pub const MCP_AUTH_FILE: &str = "mcp-auth.json";
const STORE_VERSION: u64 = 1;
pub const DEFAULT_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// A token this close to its expiry is refreshed before it is used.
const REFRESH_LEEWAY_SECS: f64 = 60.0;
const CALLBACK_PATH: &str = "/callback";

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn fail(message: impl Into<String>) -> McpError {
    McpError(clite_core::credentials::scrub(&message.into()))
}

// ── settings ─────────────────────────────────────────────────────────────────────────────

/// A server's `oauth:` settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuthSettings {
    /// `oauth: false`: never send a stored token.
    pub disabled: bool,
    pub client_id: String,
    /// The configured value, `${VAR}` references unresolved.
    pub client_secret: String,
    pub scope: String,
    pub callback_port: u16,
}

impl OAuthSettings {
    pub fn from_spec(spec: &Value) -> Self {
        match spec.get("oauth") {
            Some(Value::Bool(false)) => OAuthSettings { disabled: true, ..Default::default() },
            Some(Value::Object(map)) => {
                let text = |k: &str| {
                    map.get(k)
                        .map(py_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && s != "None")
                };
                OAuthSettings {
                    disabled: map.get("enabled").is_some_and(|v| !truthy(v)),
                    client_id: text("client_id").unwrap_or_default(),
                    client_secret: text("client_secret").unwrap_or_default(),
                    scope: text("scope").unwrap_or_default(),
                    callback_port: map
                        .get("callback_port")
                        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                        .and_then(|p| u16::try_from(p).ok())
                        .unwrap_or(0),
                }
            }
            _ => OAuthSettings::default(),
        }
    }
}

/// Whether the server's config sets its own `Authorization` header.
pub fn has_own_authorization(spec: &Value) -> bool {
    spec.get("headers")
        .and_then(Value::as_object)
        .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization")))
}

/// The server URL as tokens are bound to it: scheme and host lowercased, no fragment, no
/// trailing slash.
pub fn canonical_resource(url: &str) -> String {
    match reqwest::Url::parse(url.trim()) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string().trim_end_matches('/').to_string()
        }
        Err(_) => url.trim().trim_end_matches('/').to_string(),
    }
}

/// HTTPS, or plain HTTP to this machine: what an OAuth endpoint may be.
pub fn secure_endpoint(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    match u.scheme() {
        "https" => true,
        "http" => matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1")),
        _ => false,
    }
}

// ── the token store ──────────────────────────────────────────────────────────────────────

pub fn auth_file(home: &Path) -> PathBuf {
    home.join(MCP_AUTH_FILE)
}

static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// One refresh at a time: a rotating refresh token is good for one use.
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn read_store(home: &Path) -> Map<String, Value> {
    let parsed = std::fs::read_to_string(auth_file(home))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| match v {
            Value::Object(m) if m.get("version").and_then(Value::as_u64) == Some(STORE_VERSION) => Some(m),
            _ => None,
        });
    let mut store = parsed.unwrap_or_default();
    clite_core::credentials::register_mcp_oauth_store(&Value::Object(store.clone()));
    store.insert("version".into(), json!(STORE_VERSION));
    if !store.get("servers").is_some_and(Value::is_object) {
        store.insert("servers".into(), json!({}));
    }
    store
}

fn write_store(home: &Path, store: &Map<String, Value>) -> Result<(), McpError> {
    let path = auth_file(home);
    let text = serde_json::to_string_pretty(store).map_err(|e| fail(e.to_string()))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let io = |e: std::io::Error| fail(format!("could not write {}: {e}", path.display()));
    std::fs::create_dir_all(dir).map_err(io)?;
    let tmp = dir.join(format!(".{MCP_AUTH_FILE}.{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let _ = std::fs::remove_file(&tmp);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp).map_err(io)?;
        f.write_all(text.as_bytes()).map_err(io)?;
        f.sync_all().map_err(io)?;
    }
    std::fs::rename(&tmp, &path)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
    }
    Ok(())
}

/// The stored record of server `name` (tokens, client, endpoints).
pub fn server_record(home: &Path, name: &str) -> Option<Map<String, Value>> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read_store(home)["servers"].get(name).and_then(Value::as_object).cloned()
}

fn save_record(home: &Path, name: &str, record: Map<String, Value>) -> Result<(), McpError> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = read_store(home);
    clite_core::credentials::register_mcp_oauth_store(&json!({"servers": {name: record.clone()}}));
    store["servers"][name] = Value::Object(record);
    write_store(home, &store)
}

/// Forget server `name`'s tokens. True when there were any.
pub fn delete_server_tokens(home: &Path, name: &str) -> Result<bool, McpError> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = read_store(home);
    let removed = store["servers"].as_object_mut().and_then(|s| s.remove(name));
    if let Some(Value::Object(old)) = &removed {
        for field in ["access_token", "refresh_token", "client_secret"] {
            if let Some(v) = old.get(field).and_then(Value::as_str) {
                clite_core::credentials::unregister(v);
                clite_tools::gate::unregister_credential_value(v);
            }
        }
    }
    let removed = removed.is_some();
    if removed {
        write_store(home, &store)?;
    }
    Ok(removed)
}

/// For listings: whether `name` is logged in for `url`, and whether the token expired.
pub fn login_status(home: &Path, name: &str, url: &str) -> Option<Value> {
    let record = server_record(home, name)?;
    let resource = record.get("resource").and_then(Value::as_str).unwrap_or("");
    let expires_at = record.get("expires_at").and_then(Value::as_f64);
    Some(json!({
        "logged_in": resource == canonical_resource(url),
        "expired": expires_at.is_some_and(|e| now() >= e),
        "has_refresh_token": record.get("refresh_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty()),
        "issuer": record.get("issuer").cloned().unwrap_or(json!("")),
    }))
}

fn usable_record(home: &Path, name: &str, url: &str) -> Option<Map<String, Value>> {
    let record = server_record(home, name)?;
    // A token goes only to the server it was issued for.
    (record.get("resource").and_then(Value::as_str) == Some(canonical_resource(url).as_str()))
        .then_some(record)
}

fn access_token(record: &Map<String, Value>) -> Option<String> {
    record.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string)
}

/// The access token to send to server `name` at `url`: None when there is no login. One about
/// to expire is refreshed first (and sent as it is when the refresh fails; the server decides).
pub async fn bearer(paths: &Paths, spec: &Value, name: &str, url: &str) -> Option<String> {
    let record = usable_record(&paths.home, name, url)?;
    let token = access_token(&record)?;
    let expiring =
        record.get("expires_at").and_then(Value::as_f64).is_some_and(|at| now() + REFRESH_LEEWAY_SECS >= at);
    if expiring && record.get("refresh_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) {
        return Some(refresh(paths, spec, name, url, Some(&token)).await.unwrap_or(token));
    }
    Some(token)
}

/// Trade the refresh token for a new access token. `failed` is the token the server just
/// refused: when another task already replaced it, that newer token is returned instead.
pub async fn refresh(
    paths: &Paths,
    spec: &Value,
    name: &str,
    url: &str,
    failed: Option<&str>,
) -> Result<String, McpError> {
    let _turn = REFRESH_LOCK.lock().await;
    let relogin =
        || fail(format!("the login for mcp server '{name}' expired: run `clite-rust mcp login {name}`"));
    let Some(mut record) = usable_record(&paths.home, name, url) else { return Err(relogin()) };
    if let (Some(current), Some(failed)) = (access_token(&record), failed)
        && current != failed
    {
        return Ok(current);
    }
    let Some(refresh_token) = record.get("refresh_token").and_then(Value::as_str).filter(|t| !t.is_empty())
    else {
        return Err(relogin());
    };
    let token_endpoint = record.get("token_endpoint").and_then(Value::as_str).unwrap_or("").to_string();
    if !secure_endpoint(&token_endpoint) {
        return Err(relogin());
    }
    let settings = OAuthSettings::from_spec(spec);
    let client = Client::of(&record, &settings, paths, name)?;
    let mut form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".into(), refresh_token.to_string()),
        ("resource".into(), canonical_resource(url)),
    ];
    if let Some(scope) = record.get("scope").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        form.push(("scope".into(), scope.to_string()));
    }
    let response = client.token_request(&token_endpoint, form).await?;
    if let Some(error) = response.get("error") {
        tracing::warn!("mcp server {name}: token refresh refused: {}", py_str(error));
        return Err(relogin());
    }
    let token = apply_tokens(&mut record, &response).ok_or_else(relogin)?;
    save_record(&paths.home, name, record)?;
    Ok(token)
}

/// Copy a token response into the record; the new access token.
fn apply_tokens(record: &mut Map<String, Value>, response: &Map<String, Value>) -> Option<String> {
    let token = response.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty())?.to_string();
    record.insert("access_token".into(), json!(token));
    if let Some(refresh) = response.get("refresh_token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        record.insert("refresh_token".into(), json!(refresh));
    }
    record.insert(
        "token_type".into(),
        response.get("token_type").cloned().filter(truthy).unwrap_or_else(|| json!("Bearer")),
    );
    match response
        .get("expires_in")
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    {
        Some(seconds) => record.insert("expires_at".into(), json!(now() + seconds)),
        None => record.remove("expires_at"),
    };
    if let Some(scope) = response.get("scope").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        record.insert("scope".into(), json!(scope));
    }
    record.insert("updated_at".into(), json!(now()));
    Some(token)
}

// ── HTTP ─────────────────────────────────────────────────────────────────────────────────

fn http() -> Result<reqwest::Client, McpError> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        // Metadata and token answers are read where they are; a redirect could carry the
        // request (and its secrets) elsewhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| fail(format!("could not build an HTTP client: {e}")))
}

async fn get_json(url: &str) -> Option<Map<String, Value>> {
    let response = http().ok()?.get(url).header("Accept", "application/json").send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    match response.json::<Value>().await.ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// The client a login or a refresh speaks as.
struct Client {
    id: String,
    secret: String,
    /// `client_secret_basic` or `client_secret_post` (with a secret), else `none`.
    auth_method: String,
}

impl Client {
    fn of(
        record: &Map<String, Value>,
        settings: &OAuthSettings,
        paths: &Paths,
        name: &str,
    ) -> Result<Self, McpError> {
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let configured = !settings.client_id.is_empty() && settings.client_id == text("client_id");
        let secret = if configured && !settings.client_secret.is_empty() {
            super::http::resolve_header_value(
                paths,
                &settings.client_secret,
                "oauth.client_secret",
                name,
                true,
            )?
        } else {
            text("client_secret")
        };
        Ok(Client { id: text("client_id"), secret, auth_method: text("token_endpoint_auth_method") })
    }

    async fn token_request(
        &self,
        url: &str,
        mut form: Vec<(String, String)>,
    ) -> Result<Map<String, Value>, McpError> {
        let mut request = http()?.post(url).header("Accept", "application/json");
        if !self.secret.is_empty() && self.auth_method == "client_secret_basic" {
            request = request.basic_auth(&self.id, Some(&self.secret));
        } else {
            form.push(("client_id".into(), self.id.clone()));
            if !self.secret.is_empty() {
                form.push(("client_secret".into(), self.secret.clone()));
            }
        }
        let response = request
            .form(&form)
            .send()
            .await
            .map_err(|e| fail(format!("the token request to {url} failed: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let mut out = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        if status >= 400 && !out.contains_key("error") {
            out.insert("error".into(), json!(format!("HTTP {status}")));
        }
        Ok(out)
    }
}

// ── discovery ────────────────────────────────────────────────────────────────────────────

/// What the server's 401 says: the metadata URL and the scope it wants.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Challenge {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
}

/// Read a `WWW-Authenticate: Bearer k="v", ...` header.
pub fn parse_challenge(header: &str) -> Challenge {
    let rest = header.trim();
    let rest = match rest.get(..6) {
        Some(prefix) if prefix.eq_ignore_ascii_case("bearer") => &rest[6..],
        _ => return Challenge::default(),
    };
    let mut challenge = Challenge::default();
    let mut chars = rest.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let key: String = std::iter::from_fn(|| chars.next_if(|c| *c != '=' && !c.is_whitespace())).collect();
        if key.is_empty() {
            break;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next_if_eq(&'=').is_none() {
            continue;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let value: String = if chars.next_if_eq(&'"').is_some() {
            let mut v = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => v.extend(chars.next()),
                    '"' => break,
                    c => v.push(c),
                }
            }
            v
        } else {
            std::iter::from_fn(|| chars.next_if(|c| *c != ',')).collect::<String>().trim().to_string()
        };
        match key.to_ascii_lowercase().as_str() {
            "resource_metadata" => challenge.resource_metadata = Some(value),
            "scope" => challenge.scope = Some(value),
            _ => {}
        }
    }
    challenge
}

/// Ask the server without a token; its 401 challenge. Any other answer means no login is needed.
async fn probe(url: &str) -> Result<Challenge, McpError> {
    let body = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                   "clientInfo": {"name": "clite", "version": clite_core::VERSION}},
    });
    let response = http()?
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL_VERSION)
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| fail(format!("{url} is unreachable: {e}")))?;
    if response.status().as_u16() != 401 {
        return Err(fail(format!(
            "{url} answered {} without a login, so it does not use OAuth",
            response.status().as_u16()
        )));
    }
    let header = response
        .headers()
        .get_all("www-authenticate")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.trim().to_ascii_lowercase().starts_with("bearer"))
        .unwrap_or("");
    Ok(parse_challenge(header))
}

/// Where the protected resource metadata may be: the challenge's URL, else the well-known
/// locations under the server's origin (path-specific first).
fn metadata_candidates(url: &str, challenge: &Challenge) -> Vec<String> {
    if let Some(explicit) = &challenge.resource_metadata {
        return vec![explicit.clone()];
    }
    let Ok(u) = reqwest::Url::parse(url) else { return Vec::new() };
    let origin = u.origin().ascii_serialization();
    let path = u.path().trim_end_matches('/');
    let mut out = Vec::new();
    if !path.is_empty() {
        out.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
    }
    out.push(format!("{origin}/.well-known/oauth-protected-resource"));
    out
}

/// Where an issuer's metadata may be (RFC 8414 section 3, then OpenID Connect).
fn issuer_candidates(issuer: &str) -> Vec<String> {
    let Ok(u) = reqwest::Url::parse(issuer) else { return Vec::new() };
    let origin = u.origin().ascii_serialization();
    let path = u.path().trim_end_matches('/');
    if path.is_empty() {
        return vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ];
    }
    vec![
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
        format!("{origin}{path}/.well-known/openid-configuration"),
    ]
}

/// Whether metadata for `resource` covers the server at `url` (same origin, path within).
fn resource_covers(resource: &str, url: &str) -> bool {
    let (resource, url) = (canonical_resource(resource), canonical_resource(url));
    url == resource || url.starts_with(&format!("{resource}/"))
}

/// The authorization server's endpoints.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scopes_supported: Vec<String>,
}

/// Steps 1 and 2: the server's challenge and its authorization server's endpoints.
pub async fn discover(url: &str) -> Result<(Challenge, ServerMetadata), McpError> {
    let challenge = probe(url).await?;
    let mut resource_meta = None;
    for candidate in metadata_candidates(url, &challenge) {
        if !secure_endpoint(&candidate) {
            return Err(fail(format!("refusing the resource metadata at {candidate}: it is not HTTPS")));
        }
        if let Some(found) = get_json(&candidate).await {
            resource_meta = Some(found);
            break;
        }
    }
    let Some(resource_meta) = resource_meta else {
        return Err(fail(format!("{url} asks for a login but publishes no OAuth resource metadata")));
    };
    if let Some(resource) = resource_meta.get("resource").and_then(Value::as_str)
        && !resource_covers(resource, url)
    {
        return Err(fail(format!("the resource metadata names {resource}, not {url}; refusing it")));
    }
    let scopes_supported: Vec<String> = resource_meta
        .get("scopes_supported")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let issuers: Vec<String> = resource_meta
        .get("authorization_servers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let Some(issuer) = issuers.first() else {
        return Err(fail(format!("the resource metadata of {url} names no authorization server")));
    };
    if !secure_endpoint(issuer) {
        return Err(fail(format!("refusing the authorization server {issuer}: it is not HTTPS")));
    }
    let mut found = None;
    for candidate in issuer_candidates(issuer) {
        if let Some(meta) = get_json(&candidate).await {
            found = Some(meta);
            break;
        }
    }
    let Some(meta) = found else {
        return Err(fail(format!("the authorization server {issuer} publishes no metadata")));
    };
    let text = |k: &str| meta.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(named) = text("issuer")
        && named.trim_end_matches('/') != issuer.trim_end_matches('/')
    {
        return Err(fail(format!("the metadata of {issuer} names another issuer ({named}); refusing it")));
    }
    if let Some(methods) = meta.get("code_challenge_methods_supported").and_then(Value::as_array)
        && !methods.iter().any(|m| m.as_str() == Some("S256"))
    {
        return Err(fail(format!("the authorization server {issuer} does not support PKCE with S256")));
    }
    let (Some(authorization_endpoint), Some(token_endpoint)) =
        (text("authorization_endpoint"), text("token_endpoint"))
    else {
        return Err(fail(format!("the metadata of {issuer} lacks an authorization or token endpoint")));
    };
    let registration_endpoint = text("registration_endpoint");
    for endpoint in [Some(&authorization_endpoint), Some(&token_endpoint), registration_endpoint.as_ref()]
        .into_iter()
        .flatten()
    {
        if !secure_endpoint(endpoint) {
            return Err(fail(format!("refusing the OAuth endpoint {endpoint}: it is not HTTPS")));
        }
    }
    let scopes_supported = if scopes_supported.is_empty() {
        meta.get("scopes_supported")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    } else {
        scopes_supported
    };
    Ok((
        challenge,
        ServerMetadata {
            issuer: issuer.clone(),
            authorization_endpoint,
            token_endpoint,
            registration_endpoint,
            scopes_supported,
        },
    ))
}

// ── login ────────────────────────────────────────────────────────────────────────────────

/// `(code_verifier, code_challenge)` for S256.
pub fn pkce_pair() -> (String, String) {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// Knobs for a login.
pub struct LoginOptions<'a> {
    /// Shown the authorization URL; the caller may open a browser with it.
    pub on_auth_url: &'a (dyn Fn(&str) + Send + Sync),
    pub timeout: Duration,
}

impl Default for LoginOptions<'_> {
    fn default() -> Self {
        LoginOptions { on_auth_url: &|_| {}, timeout: DEFAULT_LOGIN_TIMEOUT }
    }
}

const CALLBACK_PAGE: &str = "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Signed in</title>\
<style>body{font-family:system-ui,sans-serif;margin:4rem auto;max-width:32rem;padding:0 1rem;\
background:#f4f1ea;color:#2b2a27}h2{font-weight:600}</style></head><body>\
<h2>Signed in</h2><p>The MCP server is connected. You can close this tab and go back to the terminal.</p>\
</body></html>";

/// One request on the loopback listener: its path and query parameters.
async fn read_callback(sock: &mut tokio::net::TcpStream) -> Option<(String, Vec<(String, String)>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp)).await.ok()?.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let target = head.lines().next()?.split(' ').nth(1)?.to_string();
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    let pairs = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    Some((url.path().to_string(), pairs))
}

/// Wait for the redirect; `(code, state)`.
async fn wait_for_code(listener: TcpListener, timeout: Duration) -> Result<(String, String), McpError> {
    let wait = async {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { continue };
            let Some((path, params)) = read_callback(&mut sock).await else { continue };
            if path != CALLBACK_PATH {
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                continue;
            }
            let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            let (page, status) = match get("error") {
                Some(_) => (
                    "<!DOCTYPE html><title>Not signed in</title><p>The sign-in did not complete.</p>",
                    "400 Bad Request",
                ),
                None => (CALLBACK_PAGE, "200 OK"),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
            let _ = sock.shutdown().await;
            if let Some(error) = get("error") {
                let detail = get("error_description").map(|d| format!(": {d}")).unwrap_or_default();
                return Err(fail(format!("the authorization server refused the login ({error}){detail}")));
            }
            if let Some(code) = get("code") {
                return Ok((code, get("state").unwrap_or_default()));
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| fail(format!("no sign-in arrived within {:.0}s", timeout.as_secs_f64())))?
}

/// Register a client dynamically (RFC 7591) for `redirect_uri`.
async fn register_client(
    endpoint: &str,
    redirect_uri: &str,
    scope: Option<&str>,
) -> Result<Map<String, Value>, McpError> {
    let mut body = json!({
        "client_name": "clite-rust",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = scope {
        body["scope"] = json!(scope);
    }
    let response = http()?
        .post(endpoint)
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| fail(format!("client registration at {endpoint} failed: {e}")))?;
    let status = response.status().as_u16();
    let answer: Value = response.json().await.unwrap_or(Value::Null);
    let client_id = answer.get("client_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    match (status, client_id) {
        (200..=299, Some(_)) => Ok(answer.as_object().cloned().unwrap_or_default()),
        _ => {
            let why = answer
                .get("error_description")
                .or(answer.get("error"))
                .map(py_str)
                .unwrap_or(format!("HTTP {status}"));
            Err(fail(format!("client registration at {endpoint} failed: {why}")))
        }
    }
}

/// Log in to server `name` (its config `spec`) and store the tokens.
pub async fn login(
    paths: &Paths,
    name: &str,
    spec: &Value,
    options: &LoginOptions<'_>,
) -> Result<(), McpError> {
    let url = spec.get("url").map(py_str).unwrap_or_default();
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() || spec.get("command").is_some_and(truthy) {
        return Err(fail(format!("mcp server '{name}' is not an HTTP server; only those log in with OAuth")));
    }
    let settings = OAuthSettings::from_spec(spec);
    if settings.disabled {
        return Err(fail(format!("OAuth is switched off for mcp server '{name}' (oauth: false)")));
    }
    let (challenge, meta) = discover(&url).await?;
    let scope = Some(settings.scope.clone())
        .filter(|s| !s.is_empty())
        .or(challenge.scope.clone().filter(|s| !s.is_empty()))
        .or_else(|| (!meta.scopes_supported.is_empty()).then(|| meta.scopes_supported.join(" ")));

    let listener = TcpListener::bind(("127.0.0.1", settings.callback_port))
        .await
        .map_err(|e| fail(format!("could not listen for the sign-in redirect: {e}")))?;
    let port = listener.local_addr().map_err(|e| fail(e.to_string()))?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

    // The client: configured, or one registered earlier for this issuer and redirect, or new.
    let mut record = Map::new();
    if !settings.client_id.is_empty() {
        record.insert("client_id".into(), json!(settings.client_id));
        if !settings.client_secret.is_empty() {
            record.insert("token_endpoint_auth_method".into(), json!("client_secret_post"));
        }
    } else {
        let earlier = server_record(&paths.home, name).filter(|r| {
            r.get("issuer").and_then(Value::as_str) == Some(meta.issuer.as_str())
                && r.get("redirect_uri").and_then(Value::as_str) == Some(redirect_uri.as_str())
                && r.get("client_registered").and_then(Value::as_bool) == Some(true)
        });
        let registered = match earlier {
            Some(r) => r,
            None => {
                let Some(endpoint) = &meta.registration_endpoint else {
                    return Err(fail(format!(
                        "the authorization server {} does not register clients itself; set \
                         mcp_servers.{name}.oauth.client_id to a client registered there",
                        meta.issuer
                    )));
                };
                register_client(endpoint, &redirect_uri, scope.as_deref()).await?
            }
        };
        for field in ["client_id", "client_secret", "token_endpoint_auth_method"] {
            if let Some(v) = registered.get(field).filter(|v| truthy(v)) {
                record.insert(field.into(), v.clone());
            }
        }
        record.insert("client_registered".into(), json!(true));
    }
    let client = Client::of(&record, &settings, paths, name)?;

    let (verifier, code_challenge) = pkce_pair();
    let state = URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes());
    let resource = canonical_resource(&url);
    let mut authorize = reqwest::Url::parse(&meta.authorization_endpoint)
        .map_err(|e| fail(format!("bad authorization endpoint {}: {e}", meta.authorization_endpoint)))?;
    {
        let mut q = authorize.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &resource);
        if let Some(scope) = &scope {
            q.append_pair("scope", scope);
        }
    }
    (options.on_auth_url)(authorize.as_str());
    let (code, got_state) = wait_for_code(listener, options.timeout).await?;
    if got_state != state {
        return Err(fail("the sign-in redirect carried the wrong state; it was not used"));
    }
    let form = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".into(), code),
        ("redirect_uri".into(), redirect_uri.clone()),
        ("code_verifier".into(), verifier),
        ("resource".into(), resource.clone()),
    ];
    let response = client.token_request(&meta.token_endpoint, form).await?;
    if let Some(error) = response.get("error") {
        let why = response.get("error_description").map(py_str).unwrap_or_else(|| py_str(error));
        return Err(fail(format!("the authorization server did not issue a token: {why}")));
    }
    for (k, v) in [
        ("url", json!(url)),
        ("resource", json!(resource)),
        ("issuer", json!(meta.issuer)),
        ("token_endpoint", json!(meta.token_endpoint)),
        ("redirect_uri", json!(redirect_uri)),
    ] {
        record.insert(k.into(), v);
    }
    if let Some(scope) = &scope {
        record.insert("scope".into(), json!(scope));
    }
    if apply_tokens(&mut record, &response).is_none() {
        return Err(fail("the token answer holds no access token"));
    }
    save_record(&paths.home, name, record)
}
