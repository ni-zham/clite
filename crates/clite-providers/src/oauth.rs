//! OAuth 2.0 logins for model providers: PKCE with a loopback callback, and the device
//! authorization grant (mirrors `clite/providers/oauth.py`).
//!
//! Tokens live in `<home>/auth.json` (owner-only, mode 0600):
//! `{"version": 1, "providers": {"<name>": {"access_token", "token_type", "scope", "updated_at",
//! "flow", "refresh_token"?, "expires_at"?}}}`. A token is refreshed shortly before it expires,
//! right before the request that needs it. Nothing here opens a browser: the caller is handed
//! the URL (or the device code) and decides.
//!
//! Every token read from or written to the store is registered as a credential
//! (`clite_core::credentials`), so redaction masks it in transcripts, logs and error messages;
//! a logout unregisters it. Error messages built here are scrubbed of registered values.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clite_core::InstanceLock;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use crate::registry::Profile;

pub const AUTH_STORE_VERSION: u64 = 1;
pub const DEFAULT_PKCE_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_DEVICE_TIMEOUT: Duration = Duration::from_secs(300);
pub const REFRESH_LEEWAY_SECS: f64 = 60.0;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// How a provider's OAuth endpoints expect to be spoken to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OAuthStyle {
    /// RFC 6749/7636/8628 as written.
    #[default]
    Standard,
    /// OpenRouter: `callback_url` instead of `redirect_uri`, no `state`, and a JSON exchange that
    /// answers with an API key.
    OpenRouter,
}

/// A provider's OAuth settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuthConfig {
    /// "pkce" or "device_code".
    pub flow: String,
    pub client_id: String,
    pub client_secret: String,
    /// The variable (environment or `.env`) holding the client secret, for config providers.
    pub client_secret_env: String,
    pub authorize_url: String,
    pub token_url: String,
    pub device_code_url: String,
    pub scopes: Vec<String>,
    pub redirect_path: String,
    /// 0: any free port.
    pub callback_port: u16,
    pub audience: String,
    pub style: OAuthStyle,
    /// More query parameters for the authorization URL (Google wants `access_type=offline`
    /// and `prompt=consent` before it hands out a refresh token).
    pub extra_auth_params: Vec<(String, String)>,
}

impl OAuthConfig {
    pub fn usable(&self) -> bool {
        !self.authorize_url.is_empty() || !self.device_code_url.is_empty()
    }
}

/// Why a login, a refresh or a token lookup failed. `code` is the machine-readable reason
/// (`timeout`, `state_mismatch`, `access_denied`, `token_revoked`, ...).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct AuthError {
    pub message: String,
    pub code: String,
}

impl AuthError {
    fn new(message: impl Into<String>, code: &str) -> Self {
        AuthError { message: clite_core::credentials::scrub(&message.into()), code: code.to_string() }
    }
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ── the token store ──────────────────────────────────────────────────────────────────────

pub fn auth_file(home: &Path) -> PathBuf {
    home.join("auth.json")
}

/// This build's store: one of another version counts as empty.
fn tidy(store: &mut Map<String, Value>) {
    if store.get("version").and_then(Value::as_u64) != Some(AUTH_STORE_VERSION) {
        store.clear();
    }
    clite_core::credentials::register_oauth_store(&Value::Object(store.clone()));
    store.insert("version".into(), json!(AUTH_STORE_VERSION));
    if !store.get("providers").is_some_and(Value::is_object) {
        store.insert("providers".into(), json!({}));
    }
}

fn read_store(home: &Path) -> Map<String, Value> {
    let mut store: Map<String, Value> = clite_core::io::read_json(&auth_file(home))
        .unwrap_or_else(|e| {
            tracing::warn!("the stored logins could not be read: {e}");
            None
        })
        .unwrap_or_default();
    tidy(&mut store);
    store
}

/// Change the store, one process at a time; `change` says what it did and whether to write.
fn change_store<R>(
    home: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> (R, bool),
) -> std::io::Result<R> {
    clite_core::io::update_json(
        &auth_file(home),
        &home.join(".auth.json.lock"),
        |store: &mut Map<String, Value>| {
            tidy(store);
            change(store)
        },
    )
}

/// Stored tokens and metadata for `provider`.
pub fn provider_tokens(home: &Path, provider: &str) -> Option<Map<String, Value>> {
    read_store(home)["providers"].get(provider).and_then(Value::as_object).cloned()
}

/// The refresh token of a stored login.
fn refresh_token_of(login: Option<&Value>) -> Option<&str> {
    login?.get("refresh_token").and_then(Value::as_str).filter(|t| !t.is_empty())
}

fn register(data: &Map<String, Value>) {
    for token in clite_core::credentials::oauth_tokens(data) {
        clite_core::credentials::register(&token);
    }
}

pub fn save_provider_tokens(home: &Path, provider: &str, data: Map<String, Value>) -> std::io::Result<()> {
    register(&data);
    change_store(home, |store| {
        store["providers"][provider] = Value::Object(data);
        ((), true)
    })
}

/// Forget `provider`'s tokens. True when there were any.
pub fn delete_provider_tokens(home: &Path, provider: &str) -> std::io::Result<bool> {
    forget(home, provider, |_| true)
}

/// Forget `provider`'s tokens when `which` says so of the login that is stored.
fn forget(home: &Path, provider: &str, which: impl FnOnce(&Value) -> bool) -> std::io::Result<bool> {
    let removed = change_store(home, |store| {
        let providers = store["providers"].as_object_mut();
        let removed =
            providers.filter(|p| p.get(provider).is_some_and(which)).and_then(|p| p.remove(provider));
        let changed = removed.is_some();
        (removed, changed)
    })?;
    if let Some(Value::Object(old)) = &removed {
        for token in clite_core::credentials::oauth_tokens(old) {
            clite_core::credentials::unregister(&token);
        }
    }
    Ok(removed.is_some())
}

/// Every logged-in provider: whether its token expired, whether it can be refreshed.
pub fn list_auth_statuses(home: &Path) -> BTreeMap<String, Value> {
    let store = read_store(home);
    let now = now();
    let mut out = BTreeMap::new();
    for (name, data) in store["providers"].as_object().into_iter().flatten() {
        let Value::Object(data) = data else { continue };
        let expires_at = data.get("expires_at").and_then(Value::as_f64);
        out.insert(
            name.clone(),
            json!({
                "logged_in": true,
                "expired": expires_at.is_some_and(|e| now >= e),
                "expires_at": expires_at,
                "has_refresh_token": data.get("refresh_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty()),
                "scope": data.get("scope").cloned().unwrap_or(json!("")),
                "token_type": data.get("token_type").cloned().unwrap_or(json!("Bearer")),
            }),
        );
    }
    out
}

fn access_token(data: &Map<String, Value>) -> Option<String> {
    data.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string)
}

/// The stored access token when it can be used now or after a refresh, without touching the
/// network: `(token, needs_refresh)`.
pub fn stored_token(home: &Path, provider: &str) -> Option<(String, bool)> {
    let data = provider_tokens(home, provider)?;
    let token = access_token(&data)?;
    let expires_at = data.get("expires_at").and_then(Value::as_f64);
    let refreshable = data.get("refresh_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    let now = now();
    match expires_at {
        Some(e) if now >= e - REFRESH_LEEWAY_SECS => refreshable.then_some((token, true)),
        _ => Some((token, false)),
    }
}

/// A usable access token for `profile`, refreshed first when it is about to expire. None when
/// there is no token, or it expired and cannot be refreshed.
pub async fn valid_token(home: &Path, profile: &Profile) -> Option<String> {
    let (token, needs_refresh) = stored_token(home, &profile.name)?;
    if !needs_refresh {
        return Some(token);
    }
    match refresh_alone(home, profile, true).await {
        Ok(fresh) => Some(fresh),
        Err(e) => {
            tracing::warn!("could not refresh the OAuth token for {}: {e}", profile.name);
            None
        }
    }
}

// ── HTTP ─────────────────────────────────────────────────────────────────────────────────

enum Body {
    Form(Vec<(String, String)>),
    Json(Value),
}

/// POST to an OAuth endpoint. The JSON answer, with `status_code` added when it is an error;
/// a transport failure is an error.
async fn post(url: &str, body: Body) -> Result<Map<String, Value>, AuthError> {
    let client = crate::http::build_client(url).map_err(|e| AuthError::new(e.to_string(), "http"))?;
    let builder = client.post(url).header("Accept", "application/json").timeout(HTTP_TIMEOUT);
    let builder = match body {
        Body::Form(pairs) => builder.form(&pairs),
        Body::Json(v) => builder.json(&v),
    };
    let response = builder
        .send()
        .await
        .map_err(|e| AuthError::new(format!("OAuth request failed to {url}: {e}"), "http"))?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let mut out = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        _ if status >= 400 => {
            let mut m = Map::new();
            m.insert("error".into(), json!(format!("HTTP {status}")));
            m.insert("message".into(), json!(text));
            m
        }
        _ => {
            let mut m = Map::new();
            m.insert("raw".into(), json!(text));
            m
        }
    };
    if status >= 400 {
        out.insert("status_code".into(), json!(status));
    }
    Ok(out)
}

fn status_of(response: &Map<String, Value>) -> u64 {
    response.get("status_code").and_then(Value::as_u64).unwrap_or(200)
}

/// `(code, description)` when an endpoint answered with an error.
fn failure(response: &Map<String, Value>, default_code: &str) -> Option<(String, String)> {
    if !response.contains_key("error") && status_of(response) < 400 {
        return None;
    }
    let s = |k: &str| match response.get(k) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(o)) => o.get("message").and_then(Value::as_str).map(str::to_string),
        _ => None,
    };
    let code = s("error").unwrap_or_else(|| default_code.to_string());
    let desc = s("error_description").or_else(|| s("message")).unwrap_or_else(|| code.clone());
    Some((code, desc))
}

fn client_secret(config: &OAuthConfig, home: &Path) -> String {
    if !config.client_secret.is_empty() || config.client_secret_env.is_empty() {
        return config.client_secret.clone();
    }
    clite_core::Paths::at(home).secret(&config.client_secret_env).unwrap_or_default()
}

fn scopes(config: &OAuthConfig) -> Option<String> {
    (!config.scopes.is_empty()).then(|| config.scopes.join(" "))
}

// ── PKCE ─────────────────────────────────────────────────────────────────────────────────

/// `(code_verifier, code_challenge)` for the S256 method.
pub fn pkce_pair() -> (String, String) {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    (verifier.clone(), code_challenge(&verifier))
}

pub fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_state() -> String {
    URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes())
}

/// The authorization URL the user opens.
pub fn authorize_url(config: &OAuthConfig, redirect_uri: &str, challenge: &str, state: &str) -> String {
    let mut url = match reqwest::Url::parse(&config.authorize_url) {
        Ok(u) => u,
        Err(_) => return config.authorize_url.clone(),
    };
    {
        let mut q = url.query_pairs_mut();
        match config.style {
            OAuthStyle::OpenRouter => {
                q.append_pair("callback_url", redirect_uri)
                    .append_pair("code_challenge", challenge)
                    .append_pair("code_challenge_method", "S256");
            }
            OAuthStyle::Standard => {
                q.append_pair("response_type", "code")
                    .append_pair("client_id", &config.client_id)
                    .append_pair("redirect_uri", redirect_uri)
                    .append_pair("code_challenge", challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("state", state);
                if let Some(scope) = scopes(config) {
                    q.append_pair("scope", &scope);
                }
                if !config.audience.is_empty() {
                    q.append_pair("audience", &config.audience);
                }
                for (key, value) in &config.extra_auth_params {
                    q.append_pair(key, value);
                }
            }
        }
    }
    url.to_string()
}

async fn exchange_code(
    home: &Path,
    config: &OAuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Map<String, Value>, AuthError> {
    match config.style {
        OAuthStyle::OpenRouter => {
            let resp = post(
                &config.token_url,
                Body::Json(json!({"code": code, "code_verifier": verifier, "code_challenge_method": "S256"})),
            )
            .await?;
            if let Some((code, desc)) = failure(&resp, "token_exchange_failed") {
                return Err(AuthError::new(format!("OAuth code exchange failed: {desc}"), &code));
            }
            let key =
                resp.get("key").or_else(|| resp.get("access_token")).and_then(Value::as_str).unwrap_or("");
            let mut out = Map::new();
            out.insert("access_token".into(), json!(key));
            out.insert("token_type".into(), json!("Bearer"));
            Ok(out)
        }
        OAuthStyle::Standard => {
            let mut form = vec![
                ("grant_type".to_string(), "authorization_code".to_string()),
                ("client_id".into(), config.client_id.clone()),
                ("code".into(), code.to_string()),
                ("redirect_uri".into(), redirect_uri.to_string()),
                ("code_verifier".into(), verifier.to_string()),
            ];
            let secret = client_secret(config, home);
            if !secret.is_empty() {
                form.push(("client_secret".into(), secret));
            }
            post(&config.token_url, Body::Form(form)).await
        }
    }
}

/// Knobs for a login.
pub struct LoginOptions<'a> {
    pub timeout: Option<Duration>,
    /// Overrides the profile's callback port (0: any free port).
    pub callback_port: Option<u16>,
    /// Shown the authorization URL (PKCE). The caller may open a browser with it.
    pub on_auth_url: &'a (dyn Fn(&str) + Send + Sync),
    /// Shown `(verification_uri, user_code, verification_uri_complete)` (device code).
    pub on_device_prompt: &'a (dyn Fn(&str, &str, &str) + Send + Sync),
    /// The shortest wait between device-code polls, and what `slow_down` adds to it.
    pub min_poll_interval: Duration,
    pub slow_down_step: Duration,
}

impl Default for LoginOptions<'_> {
    fn default() -> Self {
        LoginOptions {
            timeout: None,
            callback_port: None,
            on_auth_url: &|_| {},
            on_device_prompt: &|_, _, _| {},
            min_poll_interval: Duration::from_millis(500),
            slow_down_step: Duration::from_secs(5),
        }
    }
}

/// Log in with PKCE: a one-shot server on 127.0.0.1 takes the redirect.
pub async fn login_pkce(
    home: &Path,
    profile: &Profile,
    options: &LoginOptions<'_>,
) -> Result<Map<String, Value>, AuthError> {
    let config = oauth_of(profile)?;
    if config.authorize_url.is_empty() || config.token_url.is_empty() {
        return Err(AuthError::new(
            format!("Provider '{}' has no OAuth authorization URL.", profile.name),
            "unsupported",
        ));
    }
    let (verifier, challenge) = pkce_pair();
    let state = random_state();
    let port = options.callback_port.unwrap_or(config.callback_port);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| AuthError::new(format!("could not listen for the OAuth callback: {e}"), "callback"))?;
    let port = listener.local_addr().map_err(|e| AuthError::new(e.to_string(), "callback"))?.port();
    let path =
        if config.redirect_path.is_empty() { "/callback".to_string() } else { config.redirect_path.clone() };
    let redirect_uri = format!("http://127.0.0.1:{port}{path}");
    (options.on_auth_url)(&authorize_url(&config, &redirect_uri, &challenge, &state));

    let timeout = options.timeout.unwrap_or(DEFAULT_PKCE_TIMEOUT);
    let signed_in = "You can close this tab and go back to the terminal.";
    let Some(redirect) = crate::loopback::redirect(listener, &path, signed_in, timeout).await else {
        return Err(AuthError::new(
            format!("OAuth authorization timed out for {}.", profile.name),
            "timeout",
        ));
    };
    if let Some(error) = redirect.get("error") {
        return Err(AuthError::new(format!("OAuth authorization error: {error}"), "authorization_error"));
    }
    if redirect.get("state").is_some_and(|s| s != state) {
        return Err(AuthError::new("OAuth state parameter mismatch.", "state_mismatch"));
    }
    let code = redirect.get("code").unwrap_or_default();
    let response = exchange_code(home, &config, code, &verifier, &redirect_uri).await?;
    if let Some((code, desc)) = failure(&response, "token_exchange_failed") {
        return Err(AuthError::new(format!("OAuth code exchange failed: {desc}"), &code));
    }
    let Some(token) = access_token(&response)
        .or_else(|| response.get("key").and_then(Value::as_str).map(str::to_string))
        .filter(|t| !t.is_empty())
    else {
        return Err(AuthError::new(
            format!("OAuth token response from {} missing access token.", profile.name),
            "missing_access_token",
        ));
    };
    store_tokens(home, &profile.name, &response, &token, "pkce")
}

// ── device code ──────────────────────────────────────────────────────────────────────────

/// Log in with the device authorization grant: the user enters a code on another device.
pub async fn login_device_code(
    home: &Path,
    profile: &Profile,
    options: &LoginOptions<'_>,
) -> Result<Map<String, Value>, AuthError> {
    let config = oauth_of(profile)?;
    if config.device_code_url.is_empty() {
        return Err(AuthError::new(
            format!("Provider '{}' does not have an OAuth device code URL configured.", profile.name),
            "unsupported",
        ));
    }
    let mut form = vec![("client_id".to_string(), config.client_id.clone())];
    if let Some(scope) = scopes(&config) {
        form.push(("scope".into(), scope));
    }
    let resp = post(&config.device_code_url, Body::Form(form)).await?;
    if let Some((_, desc)) = failure(&resp, "device_request_failed") {
        return Err(AuthError::new(
            format!("Failed to request device code from {}: {desc}", profile.name),
            "device_request_failed",
        ));
    }
    let s = |k: &str| resp.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let n = |k: &str, default: f64| resp.get(k).and_then(Value::as_f64).unwrap_or(default);
    let device_code = s("device_code");
    let user_code = s("user_code");
    let complete = s("verification_uri_complete");
    let verification_uri = [s("verification_uri"), s("verification_url"), complete.clone()]
        .into_iter()
        .find(|u| !u.is_empty())
        .unwrap_or_default();
    if device_code.is_empty() || user_code.is_empty() || verification_uri.is_empty() {
        return Err(AuthError::new(
            format!("Incomplete device code response from {}.", profile.name),
            "invalid_response",
        ));
    }
    (options.on_device_prompt)(&verification_uri, &user_code, &complete);
    let timeout =
        options.timeout.unwrap_or(DEFAULT_DEVICE_TIMEOUT).as_secs_f64().min(n("expires_in", 300.0).max(0.0));
    let deadline = tokio::time::Instant::now() + clite_core::seconds(timeout);
    let mut interval = clite_core::seconds(n("interval", 5.0)).max(options.min_poll_interval);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        let mut form = vec![
            ("grant_type".to_string(), "urn:ietf:params:oauth:grant-type:device_code".to_string()),
            ("client_id".into(), config.client_id.clone()),
            ("device_code".into(), device_code.clone()),
        ];
        // A confidential client (Google's "TVs and Limited Input devices") authenticates here.
        let secret = client_secret(&config, home);
        if !secret.is_empty() {
            form.push(("client_secret".into(), secret));
        }
        let token = post(&config.token_url, Body::Form(form)).await?;
        if status_of(&token) == 200
            && let Some(access) = access_token(&token)
        {
            return store_tokens(home, &profile.name, &token, &access, "device_code");
        }
        let error = token.get("error").and_then(Value::as_str).unwrap_or("");
        match error {
            "authorization_pending" => continue,
            "slow_down" => {
                interval += options.slow_down_step;
                continue;
            }
            "expired_token" | "access_denied" => {
                return Err(AuthError::new(format!("Device code authorization rejected: {error}"), error));
            }
            _ => {}
        }
        if let Some((code, desc)) = failure(&token, "device_token_failed") {
            return Err(AuthError::new(format!("Device code token exchange failed: {desc}"), &code));
        }
    }
    Err(AuthError::new(format!("Device code login timed out for {}.", profile.name), "timeout"))
}

/// Log in with the profile's flow, or `flow` ("pkce", "device_code" or "device-code").
pub async fn login(
    home: &Path,
    profile: &Profile,
    flow: Option<&str>,
    options: &LoginOptions<'_>,
) -> Result<Map<String, Value>, AuthError> {
    let config = oauth_of(profile)?;
    let chosen = flow
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| if config.flow.is_empty() { "pkce".into() } else { config.flow.clone() })
        .replace('-', "_");
    match chosen.as_str() {
        "device_code" => login_device_code(home, profile, options).await,
        "pkce" => login_pkce(home, profile, options).await,
        other => Err(AuthError::new(
            format!("Unknown OAuth flow '{other}' (use pkce or device_code)."),
            "unsupported",
        )),
    }
}

fn oauth_of(profile: &Profile) -> Result<OAuthConfig, AuthError> {
    profile.oauth.clone().filter(OAuthConfig::usable).ok_or_else(|| {
        AuthError::new(format!("Provider '{}' does not support OAuth login.", profile.name), "unsupported")
    })
}

/// Save what a successful token response granted.
fn store_tokens(
    home: &Path,
    provider: &str,
    response: &Map<String, Value>,
    access: &str,
    flow: &str,
) -> Result<Map<String, Value>, AuthError> {
    let mut data = Map::new();
    data.insert("access_token".into(), json!(access));
    data.insert("token_type".into(), response.get("token_type").cloned().unwrap_or(json!("Bearer")));
    data.insert("scope".into(), response.get("scope").cloned().unwrap_or(json!("")));
    data.insert("updated_at".into(), json!(now()));
    data.insert("flow".into(), json!(flow));
    if let Some(refresh) = response.get("refresh_token") {
        data.insert("refresh_token".into(), refresh.clone());
    }
    if let Some(expires_in) = response.get("expires_in").and_then(Value::as_f64) {
        data.insert("expires_at".into(), json!(now() + expires_in));
    }
    save_provider_tokens(home, provider, data.clone())
        .map_err(|e| AuthError::new(format!("could not save {}: {e}", auth_file(home).display()), "store"))?;
    Ok(data)
}

/// Trade the stored refresh token for a new access token. A refused refresh forgets the
/// tokens: the user has to log in again.
pub async fn refresh_token(home: &Path, profile: &Profile) -> Result<String, AuthError> {
    refresh_alone(home, profile, false).await
}

/// How long to wait for another refresh: longer than its request may take.
const REFRESH_WAIT: Duration = Duration::from_secs(HTTP_TIMEOUT.as_secs() + 5);

/// Refresh, one at a time over every process, and `only_if_due` when nobody else did it
/// meanwhile. A refresh token is often good for one use: a second one sent at the same time is
/// refused, which looks just like a login that was revoked. On a task of its own, because a
/// request given up halfway (the user stops the turn) has used the token up all the same, and
/// the next one must be stored.
async fn refresh_alone(home: &Path, profile: &Profile, only_if_due: bool) -> Result<String, AuthError> {
    let (home, profile) = (home.to_path_buf(), profile.clone());
    let task = tokio::spawn(async move {
        // Without the lock (somebody hangs on to it) the refresh still goes ahead.
        let _alone = InstanceLock::acquire_within(&home.join(".auth-refresh.lock"), REFRESH_WAIT).await;
        if only_if_due && let Some((token, false)) = stored_token(&home, &profile.name) {
            return Ok(token);
        }
        trade_refresh_token(&home, &profile).await
    });
    let ended = |e| AuthError::new(format!("the token refresh did not finish: {e}"), "refresh_failed");
    task.await.unwrap_or_else(|e| Err(ended(e)))
}

async fn trade_refresh_token(home: &Path, profile: &Profile) -> Result<String, AuthError> {
    let config = oauth_of(profile)?;
    let name = &profile.name;
    let data = Value::Object(provider_tokens(home, name).unwrap_or_default());
    let Some(refresh) = refresh_token_of(Some(&data)) else {
        return Err(AuthError::new(
            format!(
                "No refresh token available for {name}. Run `clite-rust auth login {name}` to log in again."
            ),
            "missing_refresh_token",
        ));
    };
    let mut form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("client_id".into(), config.client_id.clone()),
        ("refresh_token".into(), refresh.to_string()),
    ];
    let secret = client_secret(&config, home);
    if !secret.is_empty() {
        form.push(("client_secret".into(), secret));
    }
    let resp = post(&config.token_url, Body::Form(form)).await?;
    if let Some((_, desc)) = failure(&resp, "refresh_failed") {
        // Down or busy is no word about the login: it stays, and the next request tries again.
        if matches!(status_of(&resp), 408 | 429 | 500..) {
            return Err(AuthError::new(
                format!("The OAuth token for {name} could not be refreshed now: {desc}."),
                "refresh_failed",
            ));
        }
        // Built (and scrubbed) while the tokens are still registered: a server may echo them.
        let error = AuthError::new(
            format!(
                "OAuth token refresh for {name} was revoked or expired: {desc}. Run `clite-rust auth login {name}`."
            ),
            "token_revoked",
        );
        // A login made meanwhile is not the one that was refused.
        let _ = forget(home, name, |login| refresh_token_of(Some(login)) == Some(refresh));
        return Err(error);
    }
    let Some(access) = access_token(&resp)
        .or_else(|| resp.get("key").and_then(Value::as_str).map(str::to_string))
        .filter(|t| !t.is_empty())
    else {
        return Err(AuthError::new(
            format!("OAuth refresh response from {name} did not contain an access token."),
            "invalid_refresh_response",
        ));
    };
    let mut updated = Map::new();
    updated.insert("access_token".into(), json!(access));
    updated.insert(
        "refresh_token".into(),
        resp.get("refresh_token")
            .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            .cloned()
            .unwrap_or(json!(refresh)),
    );
    let keep = |k: &str, default: Value| {
        resp.get(k)
            .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            .cloned()
            .or_else(|| data.get(k).cloned())
            .unwrap_or(default)
    };
    updated.insert("token_type".into(), keep("token_type", json!("Bearer")));
    updated.insert("scope".into(), keep("scope", json!("")));
    updated.insert("updated_at".into(), json!(now()));
    if let Some(flow) = data.get("flow") {
        updated.insert("flow".into(), flow.clone());
    }
    if let Some(expires_in) = resp.get("expires_in").and_then(Value::as_f64) {
        updated.insert("expires_at".into(), json!(now() + expires_in));
    } else if let Some(old) = data.get("expires_at") {
        updated.insert("expires_at".into(), old.clone());
    }
    register(&updated);
    let stored = change_store(home, |store| {
        // Logged out, or in again, meanwhile: that is what counts.
        let ours = refresh_token_of(store["providers"].get(name)) == Some(refresh);
        if ours {
            store["providers"][name] = Value::Object(updated);
        }
        (ours, ours)
    })
    .map_err(|e| AuthError::new(format!("could not save {}: {e}", auth_file(home).display()), "store"))?;
    if stored {
        return Ok(access);
    }
    stored_token(home, name).map(|(token, _)| token).ok_or_else(|| {
        AuthError::new(
            format!("The login for {name} was removed while its token was refreshed."),
            "logged_out",
        )
    })
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod tests;
