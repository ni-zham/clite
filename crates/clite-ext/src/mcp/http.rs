//! Streamable HTTP transport for the MCP client (port of `tools/mcp/http.py`).
//!
//! * the first `initialize` POST gets an `Mcp-Session-Id` response header, which every later
//!   request echoes back;
//! * a POST whose body is a request returns either a plain `application/json` body or a
//!   `text/event-stream`, read event by event as it arrives: the server may send requests of
//!   its own (a ping, a sampling request) before the reply, and waits for their answers;
//! * a POST whose body is only a notification is answered with `202 Accepted` and no body.
//!
//! `${NAME}` (or `$NAME`) in a header value is read from the environment or `.env`, and the
//! resolved value is registered as a credential, so it is redacted from what the model reads.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::Paths;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use super::client::McpError;
use super::oauth::{self, OAuthSettings};

static REFERENCE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());
pub const DEFAULT_HTTP_TIMEOUT_SECONDS: f64 = 60.0;

/// Whether `value` holds a `${NAME}` or `$NAME` reference that [`resolve_references`] expands.
pub fn value_has_reference(value: &str) -> bool {
    REFERENCE.is_match(value)
}

/// Expand `${NAME}` / `$NAME` references in `value` from the environment or `.env`. `field`
/// names where the value came from, for the error message (e.g. `header 'Authorization'`). A
/// missing variable is an error, not an empty value: a bare 401 or an unauthenticated call
/// would send the user hunting for the wrong problem. When `register`, each resolved value is
/// registered as a credential so it is redacted from what the model reads.
fn resolve_references(
    paths: &Paths,
    value: &str,
    field: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    let mut missing: Vec<String> = Vec::new();
    let resolved = REFERENCE.replace_all(value, |caps: &regex::Captures| {
        let name = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or_default();
        match paths.secret(name) {
            Some(secret) => {
                if register {
                    clite_tools::gate::register_credential_value(&secret);
                }
                secret
            }
            None => {
                missing.push(name.to_string());
                String::new()
            }
        }
    });
    if !missing.is_empty() {
        return Err(McpError(format!(
            "mcp server '{server}': {field} references {}, which is not set in .env. \
             Add it to .env, or write the value literally.",
            missing.join(", ")
        )));
    }
    Ok(resolved.into_owned())
}

/// Expand `${NAME}` references in a header value. See [`resolve_references`].
pub fn resolve_header_value(
    paths: &Paths,
    value: &str,
    header: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    resolve_references(paths, value, &format!("header '{header}'"), server, register)
}

/// Expand `${NAME}` references in a stdio server's `env` value. See [`resolve_references`].
pub fn resolve_env_value(
    paths: &Paths,
    value: &str,
    var: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    resolve_references(paths, value, &format!("env var '{var}'"), server, register)
}

/// Request headers from `spec.headers`, with `.env` references resolved.
pub fn build_headers(
    paths: &Paths,
    spec: &Value,
    name: &str,
    register: bool,
) -> Result<Vec<(String, String)>, McpError> {
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json, text/event-stream".to_string()),
    ];
    if let Some(map) = spec.get("headers").and_then(Value::as_object) {
        for (header, value) in map {
            let text = super::py_str(value);
            headers.push((header.clone(), resolve_header_value(paths, &text, header, name, register)?));
        }
    }
    Ok(headers)
}

/// JSON-RPC over one Streamable HTTP endpoint.
pub(crate) struct HttpTransport {
    name: String,
    spec: Value,
    paths: Paths,
    url: String,
    timeout: Duration,
    client: reqwest::Client,
    session_id: Mutex<Option<String>>,
    pub(crate) protocol_version: Mutex<Option<String>>,
    closed: AtomicBool,
    reachable: AtomicBool,
    /// Sampling requests the client is answering: a stream that waits on one is not timed out.
    sampling_in_flight: Arc<AtomicUsize>,
}

/// Receives each message a reply carries.
pub(crate) type OnMessage<'a> = &'a (dyn Fn(Value) + Send + Sync);

impl HttpTransport {
    pub(crate) fn start(
        name: &str,
        spec: &Value,
        paths: &Paths,
        timeout: Duration,
        sampling_in_flight: Arc<AtomicUsize>,
    ) -> Result<Self, McpError> {
        let url = spec.get("url").map(super::py_str).unwrap_or_default();
        let url = url.trim_end_matches('/').to_string();
        if url.is_empty() {
            return Err(McpError(format!("mcp server '{name}' has a url/command entry that is empty")));
        }
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| McpError(format!("mcp server '{name}': could not build an HTTP client: {e}")))?;
        Ok(HttpTransport {
            name: name.to_string(),
            spec: spec.clone(),
            paths: paths.clone(),
            url,
            timeout,
            client,
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(None),
            closed: AtomicBool::new(false),
            reachable: AtomicBool::new(true),
            sampling_in_flight,
        })
    }

    /// Post one message. Every message the reply carries (a JSON body, or each event of a
    /// `text/event-stream`, read as it arrives) goes to `on_message`; a notification's 202
    /// carries none.
    pub(crate) async fn send(&self, message: &Value, on_message: OnMessage<'_>) -> Result<(), McpError> {
        let name = &self.name;
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError(format!("mcp server '{name}' is not connected")));
        }
        let body = serde_json::to_vec(message).unwrap_or_default();
        let unreachable = |e: String| {
            self.reachable.store(false, Ordering::SeqCst);
            McpError(format!("mcp server '{name}' is unreachable: {e}"))
        };
        // An OAuth login (`clite-rust mcp login`) supplies the bearer token, unless the config
        // sends its own Authorization header or switched OAuth off.
        let use_oauth =
            !OAuthSettings::from_spec(&self.spec).disabled && !oauth::has_own_authorization(&self.spec);
        let mut token =
            if use_oauth { oauth::bearer(&self.paths, &self.spec, name, &self.url).await } else { None };
        let mut refreshed = false;
        let mut response = loop {
            let mut request = self.client.post(&self.url);
            for (header, value) in build_headers(&self.paths, &self.spec, name, true)? {
                request = request.header(header, value);
            }
            if let Some(token) = &token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            if let Some(id) = self.session_id.lock().unwrap().clone() {
                request = request.header("mcp-session-id", id);
            }
            if let Some(version) = self.protocol_version.lock().unwrap().clone() {
                request = request.header("mcp-protocol-version", version);
            }
            let response = match tokio::time::timeout(self.timeout, request.body(body.clone()).send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(unreachable(e.to_string())),
                Err(_) => {
                    return Err(unreachable(format!("no answer within {:.0}s", self.timeout.as_secs_f64())));
                }
            };
            if response.status().as_u16() != 401 || !use_oauth {
                break response;
            }
            self.reachable.store(true, Ordering::SeqCst);
            let asks_for_bearer = response
                .headers()
                .get_all("www-authenticate")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .any(|v| v.trim().to_ascii_lowercase().starts_with("bearer"));
            match (&token, refreshed) {
                // The token was refused: refresh it once and try again.
                (Some(old), false) => {
                    token = Some(oauth::refresh(&self.paths, &self.spec, name, &self.url, Some(old)).await?);
                    refreshed = true;
                }
                (None, _) if asks_for_bearer => {
                    return Err(McpError(format!(
                        "mcp server '{name}' needs a login (OAuth): run `clite-rust mcp login {name}`"
                    )));
                }
                _ => break response,
            }
        };
        if let Some(id) = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok())
            && !id.is_empty()
        {
            *self.session_id.lock().unwrap() = Some(id.to_string());
        }
        let status = response.status();
        // An answer of any status means the endpoint is up.
        self.reachable.store(true, Ordering::SeqCst);
        if status.as_u16() == 202 {
            return Ok(());
        }
        let content_type =
            response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if status.is_success() && content_type.contains("text/event-stream") {
            return self.read_stream(&mut response, on_message).await;
        }
        let raw = match tokio::time::timeout(self.timeout, response.text()).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err(unreachable(e.to_string())),
            Err(_) => {
                return Err(unreachable(format!("no answer within {:.0}s", self.timeout.as_secs_f64())));
            }
        };
        if !status.is_success() {
            let detail = raw.trim();
            let hint = if detail.is_empty() { String::new() } else { format!(": {}", clip(detail, 300)) };
            let code = status.as_u16();
            if code == 401 || code == 403 {
                return Err(McpError(format!(
                    "mcp server '{name}' rejected the request ({code}){hint}. Check the headers and the token in .env."
                )));
            }
            return Err(McpError(format!("mcp server '{name}' returned HTTP {code}{hint}")));
        }
        if raw.trim().is_empty() {
            return Ok(());
        }
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => {
                on_message(v);
                Ok(())
            }
            Ok(Value::Array(batch)) => {
                batch.into_iter().filter(Value::is_object).for_each(on_message);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(_) => {
                Err(McpError(format!("mcp server '{name}' sent a non-JSON reply: {}", clip(&raw, 200))))
            }
        }
    }

    /// Read an event stream to its end, handing over each event's JSON as it completes. A
    /// silence longer than the timeout ends it, unless the server is waiting on a sampling
    /// answer of ours.
    async fn read_stream(
        &self,
        response: &mut reqwest::Response,
        on_message: OnMessage<'_>,
    ) -> Result<(), McpError> {
        let mut buffer = String::new();
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            let chunk = match tokio::time::timeout(self.timeout, response.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    self.reachable.store(false, Ordering::SeqCst);
                    return Err(McpError(format!("mcp server '{}' is unreachable: {e}", self.name)));
                }
                Err(_) if self.sampling_in_flight.load(Ordering::SeqCst) > 0 => continue,
                Err(_) => {
                    return Err(McpError(format!(
                        "mcp server '{}' sent nothing for {:.0}s",
                        self.name,
                        self.timeout.as_secs_f64()
                    )));
                }
            };
            bytes.extend_from_slice(&chunk);
            // Keep an incomplete UTF-8 sequence for the next chunk.
            let valid = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(e) => e.valid_up_to(),
            };
            buffer.push_str(&String::from_utf8_lossy(&bytes[..valid]));
            bytes.drain(..valid);
            while let Some((event, rest)) = split_event(&buffer) {
                self.dispatch_event(&event, on_message)?;
                buffer = rest;
            }
        }
        if !buffer.trim().is_empty() {
            self.dispatch_event(&buffer, on_message)?;
        }
        Ok(())
    }

    /// One event's `data:` lines, joined, as JSON.
    fn dispatch_event(&self, event: &str, on_message: OnMessage<'_>) -> Result<(), McpError> {
        let data: Vec<&str> = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|d| d.strip_prefix(' ').unwrap_or(d))
            .collect();
        let payload = data.join("\n");
        let payload = payload.trim();
        if payload.is_empty() {
            return Ok(());
        }
        match serde_json::from_str::<Value>(payload) {
            Ok(v) if v.is_object() => {
                on_message(v);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(_) => Err(McpError(format!(
                "mcp server '{}' sent a non-JSON event: {}",
                self.name,
                clip(payload, 200)
            ))),
        }
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// HTTP has no process to watch: alive until a request fails at the transport level.
    pub(crate) fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.reachable.load(Ordering::SeqCst)
    }
}

/// The first complete event of an event-stream buffer and what follows it.
fn split_event(buffer: &str) -> Option<(String, String)> {
    let normalized = if buffer.contains('\r') { buffer.replace("\r\n", "\n") } else { buffer.to_string() };
    let at = normalized.find("\n\n")?;
    Some((normalized[..at].to_string(), normalized[at + 2..].to_string()))
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
