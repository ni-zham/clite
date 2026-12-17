//! The `artex_*` tools: thin HTTP wrappers that let the agent call the user's own ARTEX
//! executor over its HTTP API.
//!
//! - [`config`]: the `artex` section (base URL, token env, per-endpoint paths); the toolset is
//!   off until enabled with `toolsets: [..., artex]`.
//! - [`tool`]: one [`Tool`](clite_core::Tool) per operation, named `artex_<op>`.
//!
//! Each tool is a plain HTTP request: reads (`artex_health`, `artex_list_tasks`,
//! `artex_get_task`) run without asking; the writes (`artex_create_task`, `artex_retest`) go
//! through the approval gate like any other change, and are refused in plan mode. The token
//! never enters a result, an error or a log. The endpoint paths and request shapes are
//! assumptions about the ARTEX API, all configurable, so the user can match the real service.

pub mod config;
mod tool;

#[cfg(test)]
mod tests;

use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};

pub use config::ArtexConfig;
pub use tool::{ArtexTool, artex_tools};

/// The largest reply body read.
pub const MAX_BODY_BYTES: usize = 8 << 20;

/// One ARTEX operation. Each becomes a tool named `artex_<name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtexOp {
    Health,
    ListTasks,
    GetTask,
    CreateTask,
    Retest,
}

impl ArtexOp {
    pub const ALL: [ArtexOp; 5] =
        [ArtexOp::Health, ArtexOp::ListTasks, ArtexOp::GetTask, ArtexOp::CreateTask, ArtexOp::Retest];

    /// The suffix after `artex_` in the tool name.
    pub fn slug(&self) -> &'static str {
        match self {
            ArtexOp::Health => "health",
            ArtexOp::ListTasks => "list_tasks",
            ArtexOp::GetTask => "get_task",
            ArtexOp::CreateTask => "create_task",
            ArtexOp::Retest => "retest",
        }
    }

    /// The full tool name, `artex_<slug>`.
    pub fn tool_name(&self) -> String {
        format!("artex_{}", self.slug())
    }

    pub fn method(&self) -> Method {
        match self {
            ArtexOp::Health | ArtexOp::ListTasks | ArtexOp::GetTask => Method::GET,
            ArtexOp::CreateTask | ArtexOp::Retest => Method::POST,
        }
    }

    /// Reads run without asking; writes go through the approval gate.
    pub fn read_only(&self) -> bool {
        matches!(self, ArtexOp::Health | ArtexOp::ListTasks | ArtexOp::GetTask)
    }

    pub fn is_write(&self) -> bool {
        !self.read_only()
    }

    /// Whether the path takes a task id.
    pub fn needs_id(&self) -> bool {
        matches!(self, ArtexOp::GetTask | ArtexOp::Retest)
    }

    /// The approval-gate key for a write (remembered by session/always).
    pub fn danger_key(&self) -> &'static str {
        match self {
            ArtexOp::CreateTask => "artex_create_task",
            ArtexOp::Retest => "artex_retest",
            _ => "artex",
        }
    }
}

/// A failure to reach ARTEX or to talk to it. Never holds the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtexError(pub String);

impl ArtexError {
    pub fn new(message: impl Into<String>) -> Self {
        ArtexError(message.into())
    }
}

impl std::fmt::Display for ArtexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ArtexError {}

/// Replace every occurrence of `secret` in `text`.
pub fn scrub(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_string() } else { text.replace(secret, "[REDACTED]") }
}

/// Percent-encode one path segment (an id), keeping the unreserved set.
fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A planned ARTEX request. `path` is already `{id}`-substituted and starts with `/`.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtexRequest {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
}

/// Build the request for `op` from its arguments. `id` is required for the operations that
/// take one; `body` is the payload for `create_task`; `query` is appended for `list_tasks`.
pub fn plan(
    cfg: &ArtexConfig,
    op: ArtexOp,
    id: Option<&str>,
    body: Option<Value>,
    query: Vec<(String, String)>,
) -> Result<ArtexRequest, ArtexError> {
    let template = cfg.paths.for_op(op);
    let path = if template.contains("{id}") {
        let id = id.ok_or_else(|| ArtexError::new("id is required"))?;
        template.replace("{id}", &encode_segment(id))
    } else {
        template.to_string()
    };
    let path = if path.starts_with('/') { path } else { format!("/{path}") };
    Ok(ArtexRequest { method: op.method(), path, query, body })
}

/// What a request returned.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtexOutcome {
    pub status: u16,
    pub ok: bool,
    /// The parsed JSON body, or a string when the reply was not JSON.
    pub body: Value,
}

async fn client(timeout: Duration) -> Result<reqwest::Client, ArtexError> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("clite-rust/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| ArtexError::new(format!("could not set up the HTTP client: {e}")))
}

/// Send one request to ARTEX and read the reply. The token, when set, goes in the configured
/// header; the whole exchange is bounded by `cfg.timeout`.
pub async fn send(
    cfg: &ArtexConfig,
    token: Option<&str>,
    request: &ArtexRequest,
) -> Result<ArtexOutcome, ArtexError> {
    let url = format!("{}{}", cfg.base_url, request.path);
    let client = client(cfg.timeout).await?;
    let mut builder =
        client.request(request.method.clone(), &url).header(reqwest::header::ACCEPT, "application/json");
    if !request.query.is_empty() {
        builder = builder.query(&request.query);
    }
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        let value = if cfg.token_scheme.is_empty() {
            token.to_string()
        } else {
            format!("{} {token}", cfg.token_scheme)
        };
        builder = builder.header(cfg.token_header.as_str(), value);
    }
    if let Some(body) = &request.body {
        builder = builder.json(body);
    }
    let response = builder.send().await.map_err(|e| {
        let e = e.without_url();
        ArtexError::new(format!("the request to ARTEX failed: {e}"))
    })?;
    let status = response.status();
    let bytes = read_capped(response).await?;
    let body = if bytes.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => value,
            Err(_) => Value::String(String::from_utf8_lossy(&bytes).into_owned()),
        }
    };
    Ok(ArtexOutcome { status: status.as_u16(), ok: status.is_success(), body })
}

async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, ArtexError> {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ArtexError::new(format!("could not read ARTEX's reply: {}", e.without_url())))?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BODY_BYTES {
            return Err(ArtexError::new(format!("ARTEX's reply is larger than {MAX_BODY_BYTES} bytes")));
        }
    }
    Ok(bytes)
}

/// Pull a short error message out of a JSON body, falling back to `HTTP <status>`.
pub fn error_message(status: u16, body: &Value) -> String {
    if let Value::Object(map) = body {
        for key in ["error", "message", "detail"] {
            if let Some(Value::String(s)) = map.get(key)
                && !s.trim().is_empty()
            {
                return s.clone();
            }
        }
    }
    if let Value::String(s) = body
        && !s.trim().is_empty()
    {
        return s.clone();
    }
    format!("HTTP {status}")
}

/// A result payload for a finished request.
pub fn result_payload(op: ArtexOp, outcome: &ArtexOutcome) -> Value {
    json!({
        "tool": op.tool_name(),
        "status": outcome.status,
        "result": outcome.body,
    })
}
