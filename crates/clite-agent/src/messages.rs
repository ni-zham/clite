//! Message hygiene (port of `agent/messages.py`): keep the transcript in a shape every
//! provider accepts, and tell the user's words apart from the notes the agent writes itself.

use std::collections::HashSet;

use clite_core::{Message, Role};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::compress::SUMMARY_PREFIX;
use crate::memory::strip_turn_context;

pub fn interrupted_result() -> String {
    json!({"error": "interrupted before this tool ran"}).to_string()
}

pub fn cancelled_result() -> String {
    json!({"error": "cancelled: the user interrupted before this tool ran"}).to_string()
}

/// For a call the process died on: nothing tells how far the tool got.
pub fn lost_result() -> String {
    json!({"error": "no result: C-lite stopped while this tool ran. It may have done its work, or part of it; check before running it again"})
        .to_string()
}

pub const CUT_OFF_ERROR: &str = "This call was cut off by the output limit before its arguments were complete, so it was not \
run. Send it again, and split a long argument (a large file, say) across several smaller calls.";

pub const CONTINUE_REQUEST: &str = "[Your reply was cut off by the output limit. Continue from exactly where it stopped. \
Do not repeat or summarise what you already wrote.]";

pub const WRAP_UP_REQUEST: &str = "[You have reached the limit for this turn ({reason}). Do not call any tools. Tell the user what you \
accomplished, what is left, and what blocked you, if anything.]";

pub const WRAP_UP_FALLBACK: &str = "I reached the limit for this turn ({reason}) before finishing. Ask me to continue and I will pick up where I stopped.";

pub const STEER_PREFIX: &str = "[The user adds, while you work: ";
pub const BUDGET_PREFIX: &str = "[BUDGET: ";
pub const BACKGROUND_PREFIX: &str = "[Background delegation finished]";

/// Prefixes of the user-role messages the agent writes itself. They are part of the
/// conversation the model sees, but not something the user said: transcripts hide them and
/// undo looks past them. (Python marks them with `display_kind: internal`; the Rust message
/// type has no extra fields, so the text itself is the mark.)
const INTERNAL_PREFIXES: &[&str] = &[
    "[Your reply was cut off by the output limit.",
    "[You have reached the limit for this turn (",
    STEER_PREFIX,
    BUDGET_PREFIX,
    BACKGROUND_PREFIX,
    crate::goal::GOAL_PREFIX,
    "[Plan mode is on.",
    "[The user switched to ",
];

/// What the user added while a turn ran, as the model reads it.
pub fn steer_note(text: &str) -> String {
    format!("{STEER_PREFIX}{text}]")
}

pub fn internal_user_message(text: impl Into<String>) -> Message {
    Message::user(text)
}

pub fn is_internal(message: &Message) -> bool {
    message.role == Role::User && INTERNAL_PREFIXES.iter().any(|p| message.text().starts_with(p))
}

pub fn is_summary(message: &Message) -> bool {
    message.text().contains(SUMMARY_PREFIX)
}

/// The text of a user message as the user wrote it (no recalled context, no nudge).
pub fn user_visible_text(message: &Message) -> String {
    if message.role == Role::User { strip_turn_context(message.text()) } else { message.text().to_string() }
}

/// `content` with `addition` appended after a blank line.
pub fn append_text(content: &str, addition: &str) -> String {
    if addition.is_empty() {
        return content.to_string();
    }
    if content.is_empty() {
        return addition.to_string();
    }
    format!("{content}\n\n{addition}")
}

/// A copy safe to send: every tool call has a result directly after its assistant message,
/// no result lacks its call, and system messages inside the history are dropped.
/// Deterministic, so each request repeats the previous one and adds to its end.
pub fn sanitize_for_api(messages: &[Message]) -> Vec<Message> {
    let call_ids: HashSet<&str> =
        messages.iter().flat_map(|m| m.tool_calls.iter().map(|c| c.id.as_str())).collect();
    let answered: HashSet<&str> =
        messages.iter().filter(|m| m.role == Role::Tool).filter_map(|m| m.tool_call_id.as_deref()).collect();
    let mut result: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending: Vec<Message> = Vec::new();
    for message in messages {
        match message.role {
            Role::System => continue,
            Role::Tool if !message.tool_call_id.as_deref().is_some_and(|id| call_ids.contains(id)) => {
                continue;
            }
            _ => {}
        }
        if message.role != Role::Tool && !pending.is_empty() {
            result.append(&mut pending);
        }
        result.push(message.clone());
        if message.role == Role::Assistant {
            pending = message
                .tool_calls
                .iter()
                .filter(|c| !answered.contains(c.id.as_str()))
                .map(|c| Message::tool_result(c.id.clone(), c.name.clone(), interrupted_result()))
                .collect();
        }
    }
    result.append(&mut pending);
    result
}

/// Drop results whose call is gone and add a stub for a call whose result is gone. Every
/// provider rejects a transcript where the two do not pair up.
pub fn repair_tool_pairs(messages: Vec<Message>) -> Vec<Message> {
    let call_ids: HashSet<String> =
        messages.iter().flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone())).collect();
    let repaired: Vec<Message> = messages
        .into_iter()
        .filter(|m| m.role != Role::Tool || m.tool_call_id.as_ref().is_some_and(|id| call_ids.contains(id)))
        .collect();
    let answered: HashSet<String> =
        repaired.iter().filter(|m| m.role == Role::Tool).filter_map(|m| m.tool_call_id.clone()).collect();
    let mut out = Vec::with_capacity(repaired.len());
    for m in repaired {
        let missing: Vec<Message> = m
            .tool_calls
            .iter()
            .filter(|c| !answered.contains(&c.id))
            .map(|c| {
                Message::tool_result(
                    c.id.clone(),
                    c.name.clone(),
                    json!({"error": "result unavailable (removed during context compression)"}).to_string(),
                )
            })
            .collect();
        out.push(m);
        out.extend(missing);
    }
    out
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => (!s.contains('\n')).then(|| s.clone()),
        Value::Null | Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        Value::Array(a) if a.is_empty() => Some("[]".into()),
        Value::Array(a) if !a.iter().all(|i| i.as_str().is_some_and(|s| !s.contains('\n'))) => {
            Some(value.to_string())
        }
        Value::Object(_) => Some(value.to_string()),
        _ => None,
    }
}

/// A tool call's result as its message. Pictures the call attached
/// ([`clite_core::ToolContext::attach_image`]) go in `parts` after the text, so a provider
/// that takes parts on a tool message sends both; `content` keeps the text either way. With
/// no pictures it is the plain text message it always was.
pub fn tool_message(call_id: String, name: String, text: String, images: Vec<Value>) -> Message {
    let mut message = Message::tool_result(call_id, name, text);
    if !images.is_empty() {
        let mut parts = vec![json!({"type": "text", "text": message.text()})];
        parts.extend(images);
        message.parts = Some(parts);
    }
    message
}

/// Give a tool message new text: `content`, and the text part that carries the same words
/// when the message has pictures, so the two never tell the model different things.
pub fn set_tool_text(message: &mut Message, text: String) {
    let old = message.content.take().unwrap_or_default();
    if let Some(parts) = message.parts.as_mut() {
        for part in parts.iter_mut() {
            if part.get("type").and_then(Value::as_str) == Some("text")
                && part.get("text").and_then(Value::as_str) == Some(old.as_str())
            {
                part["text"] = Value::String(text.clone());
            }
        }
    }
    message.content = Some(text);
}

/// A tool's JSON-object result as the model reads it: `key: value` lines, then at most one
/// multi-line block written out as is. Falls back to the JSON when that is not shorter.
pub fn compact_tool_result(text: &str) -> String {
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(text) else { return text.to_string() };
    if data.is_empty() {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut block: Option<(String, String)> = None;
    for (key, value) in &data {
        if key.is_empty() || key.contains('\n') || key.contains(':') {
            return text.to_string();
        }
        if let Some(s) = scalar_text(value) {
            lines.push(format!("{key}: {s}"));
            continue;
        }
        if block.is_some() {
            return text.to_string();
        }
        let body = match value {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(|i| i.as_str()).collect::<Vec<_>>().join("\n"),
            _ => return text.to_string(),
        };
        block = Some((key.clone(), body));
    }
    if let Some((k, b)) = block {
        lines.push(format!("{k}:\n{b}"));
    }
    let rendered = lines.join("\n");
    if rendered.len() < text.len() { rendered } else { text.to_string() }
}

static FENCE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^```(?:json)?\s*|\s*```$").unwrap());
static TRAILING_COMMA: Lazy<Regex> = Lazy::new(|| Regex::new(r",\s*([}\]])").unwrap());

/// `(arguments, error)`. Repairs a code fence, a trailing comma, empty input and
/// double-encoded JSON; anything else goes back to the model as an error result.
pub fn parse_tool_arguments(raw: &str) -> Result<Map<String, Value>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Map::new());
    }
    let unfenced = FENCE.replace_all(text, "").trim().to_string();
    let no_comma = TRAILING_COMMA.replace_all(&unfenced, "$1").to_string();
    for candidate in [text.to_string(), unfenced, no_comma] {
        let Ok(parsed) = serde_json::from_str::<Value>(&candidate) else { continue };
        match parsed {
            Value::Object(m) => return Ok(m),
            Value::String(inner) => {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&inner) {
                    return Ok(m);
                }
                break;
            }
            _ => break,
        }
    }
    let head: String = text.chars().take(200).collect();
    Err(format!("Invalid tool arguments: expected a JSON object, got: {head}"))
}

/// One-line clip with whitespace collapsed.
pub fn clip(text: &str, width: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= width {
        return text;
    }
    let cut: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "t".into(), arguments: "{}".into(), cut_off: false }
    }

    #[test]
    fn parses_and_repairs_arguments() {
        assert!(parse_tool_arguments("").unwrap().is_empty());
        assert_eq!(parse_tool_arguments(r#"{"a":1}"#).unwrap()["a"], 1);
        assert_eq!(parse_tool_arguments("```json\n{\"a\":1}\n```").unwrap()["a"], 1);
        assert_eq!(parse_tool_arguments(r#"{"a":[1,2,],}"#).unwrap()["a"][1], 2);
        assert_eq!(parse_tool_arguments(r#""{\"a\":3}""#).unwrap()["a"], 3);
        assert!(parse_tool_arguments("[1]").unwrap_err().starts_with("Invalid tool arguments"));
        assert!(parse_tool_arguments("{oops").is_err());
    }

    #[test]
    fn sanitize_stubs_missing_and_drops_orphans() {
        let mut a = Message::assistant("");
        a.tool_calls = vec![call("1"), call("2")];
        let history = vec![
            Message::user("hi"),
            Message::tool_result("zzz", "t", "orphan"),
            a,
            Message::tool_result("1", "t", "ok"),
            Message::user("next"),
        ];
        let out = sanitize_for_api(&history);
        let roles: Vec<_> = out.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::Tool, Role::User]);
        assert_eq!(out[3].tool_call_id.as_deref(), Some("2"));
    }

    #[test]
    fn compact_result_renders_block() {
        let text = json!({"path": "a.rs", "content": "line1\nline2\n\"quoted\""}).to_string();
        let out = compact_tool_result(&text);
        assert_eq!(out, "path: a.rs\ncontent:\nline1\nline2\n\"quoted\"");
        assert_eq!(compact_tool_result("not json"), "not json");
    }

    #[test]
    fn internal_detection() {
        assert!(is_internal(&internal_user_message(CONTINUE_REQUEST)));
        assert!(!is_internal(&Message::user("[hello]")));
    }
}
