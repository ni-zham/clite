//! Streamable HTTP transport for the MCP client (port of `tools/mcp/http.py`).
//!
//! * the first `initialize` POST gets an `Mcp-Session-Id` response header, which every later
//!   request echoes back;
//! * a POST whose body is a request returns either a plain `application/json` body or a
//!   `text/event-stream` whose first `data:` line holds the reply;
//! * a POST whose body is only a notification is answered with `202 Accepted` and no body.
//!
//! `${NAME}` (or `$NAME`) in a header value is read from the environment or `.env`, and the
//! resolved value is registered as a credential, so it is redacted from what the model reads.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clite_core::Paths;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use super::client::McpError;

static REFERENCE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());
pub const DEFAULT_HTTP_TIMEOUT_SECONDS: f64 = 60.0;

/// Expand `${NAME}` references in a header value. A missing variable is an error, not an
/// empty header: a bare 401 would send the user hunting for the wrong problem.
pub fn resolve_header_value(
    paths: &Paths,
    value: &str,
    header: &str,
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
            "mcp server '{server}': header '{header}' references {}, which is not set in .env. \
             Add it to .env, or write the value literally.",
            missing.join(", ")
        )));
    }
    Ok(resolved.into_owned())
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
}

impl HttpTransport {
    pub(crate) fn start(
        name: &str,
        spec: &Value,
        paths: &Paths,
        timeout: Duration,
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
        })
    }

    /// Post one message; the reply object, or None for a notification (202, no body).
    pub(crate) async fn send(&self, message: &Value) -> Result<Option<Value>, McpError> {
        let name = &self.name;
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError(format!("mcp server '{name}' is not connected")));
        }
        let mut request = self.client.post(&self.url).timeout(self.timeout);
        for (header, value) in build_headers(&self.paths, &self.spec, name, true)? {
            request = request.header(header, value);
        }
        if let Some(id) = self.session_id.lock().unwrap().clone() {
            request = request.header("mcp-session-id", id);
        }
        if let Some(version) = self.protocol_version.lock().unwrap().clone() {
            request = request.header("mcp-protocol-version", version);
        }
        let body = serde_json::to_vec(message).unwrap_or_default();
        let response = match request.body(body).send().await {
            Ok(r) => r,
            Err(e) => {
                self.reachable.store(false, Ordering::SeqCst);
                return Err(McpError(format!("mcp server '{name}' is unreachable: {e}")));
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
            return Ok(None);
        }
        let content_type =
            response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let raw = match response.text().await {
            Ok(t) => t,
            Err(e) => {
                self.reachable.store(false, Ordering::SeqCst);
                return Err(McpError(format!("mcp server '{name}' is unreachable: {e}")));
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
            return Ok(None);
        }
        if content_type.contains("text/event-stream") {
            return self.parse_sse(&raw);
        }
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => Ok(Some(v)),
            Ok(_) => Ok(None),
            Err(_) => {
                Err(McpError(format!("mcp server '{name}' sent a non-JSON reply: {}", clip(&raw, 200))))
            }
        }
    }

    /// The first `data:` payload of an event-stream body.
    fn parse_sse(&self, raw: &str) -> Result<Option<Value>, McpError> {
        for line in raw.lines() {
            let line = line.trim();
            let Some(payload) = line.strip_prefix("data:") else { continue };
            let payload = payload.trim();
            if payload.is_empty() {
                continue;
            }
            return match serde_json::from_str::<Value>(payload) {
                Ok(v) if v.is_object() => Ok(Some(v)),
                Ok(_) => Ok(None),
                Err(_) => Err(McpError(format!(
                    "mcp server '{}' sent a non-JSON event: {}",
                    self.name,
                    clip(payload, 200)
                ))),
            };
        }
        Ok(None)
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// HTTP has no process to watch: alive until a request fails at the transport level.
    pub(crate) fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.reachable.load(Ordering::SeqCst)
    }
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
