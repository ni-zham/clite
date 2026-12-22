//! Sampling: an MCP server asks this client's model for a completion
//! (`sampling/createMessage`, MCP 2025-06-18).
//!
//! C-lite (Python) answers every sampling request with "not supported"; clite-rust answers it
//! with the conversation's model, after asking the user. A server only gets to ask when the
//! client advertised the `sampling` capability, which happens only when sampling is enabled for
//! that server. Per-server settings:
//!
//! ```yaml
//! mcp_servers:
//!   notes:
//!     command: notes-mcp
//!     sampling:
//!       enabled: true           # false (or `sampling: false`): not advertised, requests refused
//!       require_approval: true  # ask before each request (the gate's rules and modes apply)
//!       provider: main          # main/empty: the conversation's provider
//!       model: ""               # empty: the conversation's model
//!       max_tokens: 4096        # the server's maxTokens is capped at this
//!       max_requests: 25        # requests answered per connection
//! ```
//!
//! The request is put to the user through the same gate as a classified tool action (key
//! `mcp_sampling_<server>`): bypass mode lets it through, auto mode hands it to the reviewer,
//! "session" and "always" are remembered, and an unattended run (cron, batch, api) has no one
//! to ask, so the request is refused unless approval is switched off for that server. Plan mode
//! does not refuse it outright: answering changes nothing on the machine, so it is asked as in
//! normal mode. `includeContext` is not honoured (no conversation text is added) and
//! `modelPreferences` hints are ignored in favour of the configured model.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clite_core::{
    CancellationToken, ChatRequest, FinishReason, Message, PermissionMode, Provider, RequestParams,
    StreamChunk, ToolContext,
};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::{py_str, truthy};

pub const DEFAULT_SAMPLING_MAX_TOKENS: u64 = 4096;
pub const DEFAULT_SAMPLING_MAX_REQUESTS: u32 = 25;
/// The JSON-RPC error code the MCP specification uses for a request the user declined.
pub const USER_REJECTED: i64 = -1;
const INVALID_PARAMS: i64 = -32602;
pub(super) const INTERNAL_ERROR: i64 = -32603;
/// How much of each message the approval card shows.
const CARD_CHARS: usize = 600;

/// A server's `sampling:` settings.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingSettings {
    pub enabled: bool,
    pub require_approval: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub max_tokens: u64,
    pub max_requests: u32,
}

impl Default for SamplingSettings {
    fn default() -> Self {
        SamplingSettings {
            enabled: true,
            require_approval: true,
            provider: None,
            model: None,
            max_tokens: DEFAULT_SAMPLING_MAX_TOKENS,
            max_requests: DEFAULT_SAMPLING_MAX_REQUESTS,
        }
    }
}

impl SamplingSettings {
    /// Read `spec.sampling`: a bool switches it on or off, a map sets the details.
    pub fn from_spec(spec: &Value) -> Self {
        let mut settings = SamplingSettings::default();
        match spec.get("sampling") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(on)) => settings.enabled = *on,
            Some(Value::Object(map)) => {
                let flag = |k: &str, default: bool| match map.get(k) {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => {
                        !matches!(s.trim().to_lowercase().as_str(), "false" | "no" | "off" | "0")
                    }
                    Some(other) => truthy(other),
                    None => default,
                };
                let text = |k: &str| {
                    map.get(k)
                        .map(py_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && s != "None")
                };
                let number = |k: &str| {
                    map.get(k)
                        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                };
                settings.enabled = flag("enabled", true);
                settings.require_approval = flag("require_approval", true);
                settings.provider = text("provider");
                settings.model = text("model");
                if let Some(n) = number("max_tokens").filter(|n| *n > 0) {
                    settings.max_tokens = n;
                }
                if let Some(n) = number("max_requests") {
                    settings.max_requests = n.min(u32::MAX as u64) as u32;
                }
            }
            Some(other) => settings.enabled = truthy(other),
        }
        settings
    }
}

/// What answers sampling requests: a live session of a home, registered by the agent runtime.
pub trait SamplingHost: Send + Sync {
    /// The id of the session; None once it is over.
    fn session(&self) -> Option<String>;
    /// The model and provider to use. `provider`/`model` are the server's overrides; None keeps
    /// the conversation's own.
    fn model(&self, provider: Option<&str>, model: Option<&str>) -> Option<(String, Arc<dyn Provider>)>;
    /// A tool context for the approval gate (approver, permission mode, platform, session state).
    fn context(&self) -> Option<ToolContext>;
}

/// The tool call of ours the server is working on when it asks: its session's approver and
/// permission mode decide.
pub type Caller = Arc<ToolContext>;

type Hosts = HashMap<PathBuf, Vec<Arc<dyn SamplingHost>>>;
static HOSTS: Lazy<Mutex<Hosts>> = Lazy::new(Default::default);

/// Let `host` answer the sampling requests its session's calls lead to, and, as the newest
/// session of `home`, those no call explains.
pub fn set_sampling_host(home: &Path, host: Arc<dyn SamplingHost>) {
    let mut hosts = HOSTS.lock().unwrap();
    let hosts = hosts.entry(home.to_path_buf()).or_default();
    hosts.retain(|h| h.session().is_some());
    hosts.push(host);
}

pub fn clear_sampling_host(home: &Path) {
    HOSTS.lock().unwrap().remove(home);
}

fn host_of(home: &Path, session: Option<&str>) -> Option<Arc<dyn SamplingHost>> {
    let hosts = HOSTS.lock().unwrap().get(home).cloned().unwrap_or_default();
    let own = session.and_then(|s| hosts.iter().rfind(|h| h.session().as_deref() == Some(s)));
    own.or_else(|| hosts.iter().rfind(|h| h.session().is_some())).cloned()
}

/// A JSON-RPC error: `(code, message)`.
pub type SamplingError = (i64, String);

/// Answer one `sampling/createMessage` request: its `result`, or a JSON-RPC error.
pub async fn create_message(
    home: &Path,
    server: &str,
    settings: &SamplingSettings,
    caller: Option<&ToolContext>,
    params: &Value,
    cancel: &CancellationToken,
) -> Result<Value, SamplingError> {
    let messages = convert_messages(params)?;
    let system = params.get("systemPrompt").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let asked = params.get("maxTokens").and_then(Value::as_u64).filter(|n| *n > 0);
    let max_tokens = asked.unwrap_or(settings.max_tokens).min(settings.max_tokens);
    let temperature = params.get("temperature").and_then(Value::as_f64);

    let Some(host) = host_of(home, caller.map(|c| c.session_id.as_str())) else {
        return Err((INTERNAL_ERROR, "no clite-rust session is open to answer sampling requests".into()));
    };
    let Some((model, provider)) = host.model(settings.provider.as_deref(), settings.model.as_deref()) else {
        return Err((INTERNAL_ERROR, "no model is available for sampling".into()));
    };
    if settings.require_approval {
        let Some(mut ctx) = caller.cloned().or_else(|| host.context()) else {
            return Err((
                INTERNAL_ERROR,
                "no clite-rust session is open to approve sampling requests".into(),
            ));
        };
        if ctx.mode == PermissionMode::Plan {
            ctx.mode = PermissionMode::Normal; // answering changes nothing; ask as normal mode does
        }
        let action = approval_text(server, &model, max_tokens, system, params);
        let matches = vec![clite_tools::gate::DangerMatch {
            key: format!("mcp_sampling_{}", super::safe_name(server)),
            description: format!("MCP server '{server}' asks to send a prompt to your model"),
        }];
        let decision =
            clite_tools::gate::check_tool_action(&action, "mcp_sampling", matches, false, &ctx).await;
        if !decision.approved {
            return Err((USER_REJECTED, format!("User rejected sampling request: {}", decision.reason)));
        }
    }

    let mut history = Vec::with_capacity(messages.len() + 1);
    if let Some(system) = system {
        history.push(Message::system(system));
    }
    history.extend(messages);
    let request = ChatRequest {
        model: model.clone(),
        messages: history,
        tools: Vec::new(),
        params: RequestParams { max_tokens: Some(max_tokens), temperature, ..Default::default() },
    };
    let noop = |_c: StreamChunk| {};
    let response = provider
        .complete(&request, &noop, cancel)
        .await
        .map_err(|e| (INTERNAL_ERROR, format!("the model could not answer: {e}")))?;
    let text = response.content.clone().unwrap_or_default();
    let stop = match response.finish_reason {
        FinishReason::Length => "maxTokens",
        _ => "endTurn",
    };
    let model = if response.model.is_empty() { model } else { response.model.clone() };
    Ok(json!({
        "role": "assistant",
        "content": {"type": "text", "text": text},
        "model": model,
        "stopReason": stop,
    }))
}

/// The request's messages as chat messages. Text and images are carried; audio is refused.
fn convert_messages(params: &Value) -> Result<Vec<Message>, SamplingError> {
    let Some(list) = params.get("messages").and_then(Value::as_array).filter(|l| !l.is_empty()) else {
        return Err((INVALID_PARAMS, "sampling/createMessage needs a non-empty messages list".into()));
    };
    let mut out = Vec::with_capacity(list.len());
    for message in list {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let blocks: Vec<&Value> = match message.get("content") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(block @ Value::Object(_)) => vec![block],
            _ => return Err((INVALID_PARAMS, "a sampling message has no content".into())),
        };
        let mut text = Vec::new();
        let mut images = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => text.push(block.get("text").map(py_str).unwrap_or_default()),
                Some("image") => {
                    let data = block.get("data").and_then(Value::as_str).unwrap_or("");
                    let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                    if data.is_empty() || !mime.starts_with("image/") {
                        return Err((
                            INVALID_PARAMS,
                            "an image block needs base64 data and an image type".into(),
                        ));
                    }
                    images.push(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}}));
                }
                Some(kind) => {
                    return Err((
                        INVALID_PARAMS,
                        format!("{kind} content is not supported in sampling requests"),
                    ));
                }
                None => return Err((INVALID_PARAMS, "a content block has no type".into())),
            }
        }
        let joined = text.join("\n");
        let mut chat = match role {
            "user" => Message::user(joined.clone()),
            "assistant" => Message::assistant(joined.clone()),
            other => return Err((INVALID_PARAMS, format!("unknown sampling role '{other}'"))),
        };
        if !images.is_empty() {
            if role != "user" {
                return Err((INVALID_PARAMS, "only user messages may carry images".into()));
            }
            let mut parts = Vec::new();
            if !joined.is_empty() {
                parts.push(json!({"type": "text", "text": joined}));
            }
            parts.extend(images);
            chat.parts = Some(parts);
        }
        out.push(chat);
    }
    Ok(out)
}

/// What the approval card shows: who asks, which model, and the prompt itself (clipped).
fn approval_text(server: &str, model: &str, max_tokens: u64, system: Option<&str>, params: &Value) -> String {
    let clip = |t: &str| {
        let t = t.trim();
        if t.chars().count() > CARD_CHARS {
            format!("{}...", t.chars().take(CARD_CHARS).collect::<String>())
        } else {
            t.to_string()
        }
    };
    let mut lines = vec![format!("MCP server '{server}' asks {model} for up to {max_tokens} tokens:")];
    if let Some(system) = system {
        lines.push(format!("[system] {}", clip(system)));
    }
    for message in params.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("?");
        let blocks: Vec<&Value> = match message.get("content") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(block) => vec![block],
            None => vec![],
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => lines.push(format!(
                    "[{role}] {}",
                    clip(block.get("text").and_then(Value::as_str).unwrap_or(""))
                )),
                Some(kind) => lines.push(format!("[{role}] ({kind})")),
                None => {}
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_read_bools_maps_and_defaults() {
        assert_eq!(SamplingSettings::from_spec(&json!({})), SamplingSettings::default());
        assert!(!SamplingSettings::from_spec(&json!({"sampling": false})).enabled);
        let s = SamplingSettings::from_spec(&json!({"sampling": {
            "enabled": "yes", "require_approval": false, "model": "small-model", "provider": "main",
            "max_tokens": "512", "max_requests": 3,
        }}));
        assert!(s.enabled && !s.require_approval);
        assert_eq!((s.model.as_deref(), s.provider.as_deref()), (Some("small-model"), Some("main")));
        assert_eq!((s.max_tokens, s.max_requests), (512, 3));
        assert!(!SamplingSettings::from_spec(&json!({"sampling": {"enabled": "off"}})).enabled);
    }

    #[test]
    fn messages_convert_text_and_images_and_refuse_audio() {
        let params = json!({"messages": [
            {"role": "user", "content": {"type": "text", "text": "describe"}},
            {"role": "assistant", "content": {"type": "text", "text": "sure"}},
            {"role": "user", "content": {"type": "image", "data": "AAAA", "mimeType": "image/png"}},
        ]});
        let messages = convert_messages(&params).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content.as_deref(), Some("describe"));
        assert_eq!(messages[1].role, clite_core::Role::Assistant);
        let parts = messages[2].parts.as_ref().unwrap();
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
        let audio = json!({"messages": [{"role": "user", "content": {"type": "audio", "data": "AAAA"}}]});
        assert_eq!(convert_messages(&audio).unwrap_err().0, INVALID_PARAMS);
        assert_eq!(convert_messages(&json!({"messages": []})).unwrap_err().0, INVALID_PARAMS);
        let text = approval_text("notes", "m", 100, Some("be brief"), &params);
        assert!(
            text.contains("[system] be brief")
                && text.contains("[user] describe")
                && text.contains("(image)")
        );
    }
}
