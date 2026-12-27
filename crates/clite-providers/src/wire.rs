//! Shared conversions: core messages to the internal OpenAI-style JSON every transport starts
//! from, prompt-cache breakpoints, Python-compatible JSON text, and tool-call id hygiene.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use clite_core::{Message, NormalizedResponse, Role, ToolSchema};

/// One message in the internal (OpenAI chat) shape. `provider_data` rides along as an internal
/// key that only the transport that wrote it reads; the chat wire drops it.
///
/// Content: `parts` (when non-empty) become a content-part list; if they hold no text part, the
/// `content` text goes first as one. Otherwise `content` is the string (or null).
pub fn internal_message(m: &Message) -> Value {
    let mut out = Map::new();
    out.insert("role".into(), json!(m.role.as_str()));
    let content = match (&m.parts, &m.content) {
        (Some(parts), text) if !parts.is_empty() => {
            let mut list = Vec::new();
            let has_text = parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("text"));
            if !has_text && let Some(t) = text.as_deref().filter(|t| !t.is_empty()) {
                list.push(json!({"type": "text", "text": t}));
            }
            list.extend(parts.iter().cloned());
            Value::Array(list)
        }
        (_, Some(text)) => Value::String(text.clone()),
        _ => Value::Null,
    };
    out.insert("content".into(), content);
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": {"name": c.name, "arguments": if c.arguments.is_empty() { "{}" } else { c.arguments.as_str() }},
                })
            })
            .collect();
        out.insert("tool_calls".into(), Value::Array(calls));
    }
    if let Some(id) = &m.tool_call_id {
        out.insert("tool_call_id".into(), json!(id));
    }
    if m.role == Role::Tool
        && let Some(name) = &m.name
    {
        out.insert("name".into(), json!(name));
    }
    if let Some(data) = &m.provider_data
        && !data.is_null()
    {
        out.insert("provider_data".into(), data.clone());
    }
    Value::Object(out)
}

pub fn internal_messages(messages: &[Message]) -> Vec<Value> {
    messages.iter().map(internal_message).collect()
}

/// Tools in the OpenAI function shape.
pub fn chat_tools(tools: &[ToolSchema]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
        .collect()
}

/// Plain text of a content value (string, or the text of its parts joined with spaces).
pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p.is_object())
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

// ── prompt-cache breakpoints (agent/prompt/caching.py) ──────────────────────────────────

pub const MAX_BREAKPOINTS: usize = 4;

pub fn cache_marker(ttl: &str) -> Value {
    if ttl == "1h" { json!({"type": "ephemeral", "ttl": "1h"}) } else { json!({"type": "ephemeral"}) }
}

fn mark(message: &mut Value, marker: &Value) {
    let is_tool = message["role"] == "tool";
    let content = message.get("content").cloned().unwrap_or(Value::Null);
    match content {
        _ if is_tool => {
            message["cache_control"] = marker.clone();
        }
        Value::Null => message["cache_control"] = marker.clone(),
        Value::String(s) if s.is_empty() => message["cache_control"] = marker.clone(),
        Value::String(s) => {
            message["content"] = json!([{"type": "text", "text": s, "cache_control": marker}])
        }
        Value::Array(mut parts) if !parts.is_empty() => {
            if let Some(Value::Object(last)) = parts.last_mut() {
                last.insert("cache_control".into(), marker.clone());
                message["content"] = Value::Array(parts);
            } else {
                message["cache_control"] = marker.clone();
            }
        }
        _ => {}
    }
}

/// Indexes where requests in this conversation ended, newest first.
pub fn request_ends(messages: &[Value]) -> Vec<usize> {
    if messages.is_empty() {
        return Vec::new();
    }
    let mut ends = Vec::new();
    if messages[messages.len() - 1]["role"] != "system" {
        ends.push(messages.len() - 1);
    }
    for index in (1..messages.len()).rev() {
        let before = index - 1;
        if messages[index]["role"] == "assistant"
            && messages[before]["role"] != "system"
            && !ends.contains(&before)
        {
            ends.push(before);
        }
    }
    ends
}

/// Up to four breakpoints: the system prompt and the ends of the latest requests.
pub fn apply_cache_markers(messages: &mut [Value], ttl: &str) {
    let marker = cache_marker(ttl);
    let mut used = 0;
    if messages.first().is_some_and(|m| m["role"] == "system") {
        mark(&mut messages[0], &marker);
        used += 1;
    }
    let ends: Vec<usize> = request_ends(messages).into_iter().take(MAX_BREAKPOINTS - used).collect();
    for index in ends {
        mark(&mut messages[index], &marker);
    }
}

// ── Python-compatible JSON text (json.dumps defaults) ───────────────────────────────────

/// `json.dumps(value)` as Python writes it: `", "` and `": "` separators, ASCII only.
pub fn py_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_py(value, &mut out);
    out
}

fn write_py(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => py_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_str(k, out);
                out.push_str(": ");
                write_py(v, out);
            }
            out.push('}');
        }
    }
}

fn py_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A Python `repr()` of a string, for messages that quote one.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ── tool-call ids ────────────────────────────────────────────────────────────────────────

/// A fresh tool-call id.
pub fn new_call_id() -> String {
    format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

/// Every tool-call id the conversation already uses.
pub fn history_ids(messages: &[Message]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for m in messages {
        for c in &m.tool_calls {
            ids.insert(c.id.clone());
        }
        if let Some(id) = &m.tool_call_id {
            ids.insert(id.clone());
        }
    }
    ids
}

/// Give every call an id that is unique in this response and in the whole conversation.
/// Providers that omit ids, or number them per response (`call_0`, `0`), would otherwise make
/// a later turn's results answer an earlier turn's calls. Ids in Anthropic and Responses replays are
/// renamed with them so the replayed `tool_use` still matches its result.
pub fn ensure_unique_ids(response: &mut NormalizedResponse, taken: &mut HashSet<String>) {
    let mut renames: Vec<(String, String)> = Vec::new();
    for call in &mut response.tool_calls {
        if call.id.trim().is_empty() || taken.contains(&call.id) {
            let fresh = new_call_id();
            if !call.id.is_empty() {
                renames.push((call.id.clone(), fresh.clone()));
            }
            call.id = fresh;
        }
        taken.insert(call.id.clone());
    }
    if renames.is_empty() {
        return;
    }
    if let Some(Value::Array(items)) =
        response.provider_data.as_mut().and_then(|d| d.get_mut(crate::responses::REPLAY_KEY))
    {
        for (old, new) in &renames {
            if let Some(item) =
                items.iter_mut().find(|i| i["type"] == "function_call" && i["call_id"] == old.as_str())
            {
                item["call_id"] = json!(new);
            }
        }
    }
    if let Some(Value::Array(blocks)) =
        response.provider_data.as_mut().and_then(|d| d.get_mut(crate::anthropic::REPLAY_KEY))
    {
        for (old, new) in &renames {
            if let Some(block) =
                blocks.iter_mut().find(|b| b["type"] == "tool_use" && b["id"] == old.as_str())
            {
                block["id"] = json!(new);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::ToolCall;

    #[test]
    fn message_to_internal_json() {
        let mut m = Message::assistant("");
        m.content = None;
        m.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "terminal".into(),
            arguments: String::new(),
            cut_off: false,
        }];
        m.reasoning = Some("hidden".into());
        let v = internal_message(&m);
        assert_eq!(
            v,
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "terminal", "arguments": "{}"}}]})
        );
        let mut img = Message::user("what is this?");
        img.parts =
            Some(vec![json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}})]);
        let v = internal_message(&img);
        assert_eq!(v["content"][0], json!({"type": "text", "text": "what is this?"}));
        assert_eq!(v["content"][1]["type"], "image_url");
        let t = internal_message(&Message::tool_result("c1", "terminal", "ok"));
        assert_eq!(t, json!({"role": "tool", "content": "ok", "tool_call_id": "c1", "name": "terminal"}));
    }

    #[test]
    fn a_tool_result_with_pictures_keeps_its_parts_and_takes_markers_whole() {
        let mut t = Message::tool_result("c1", "screenshot", "shot");
        t.parts = Some(vec![
            json!({"type": "text", "text": "shot"}),
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}),
        ]);
        let mut ms = vec![internal_message(&Message::user("look")), internal_message(&t)];
        assert_eq!(ms[1]["content"][0], json!({"type": "text", "text": "shot"}));
        assert_eq!(ms[1]["content"][1]["type"], "image_url");
        assert_eq!(
            (ms[1]["tool_call_id"].as_str(), ms[1]["name"].as_str()),
            (Some("c1"), Some("screenshot"))
        );
        assert_eq!(text_of(&ms[1]["content"]), "shot ");
        apply_cache_markers(&mut ms, "5m");
        // A tool message's marker stays on the message; each transport places it.
        assert_eq!(ms[1]["cache_control"], json!({"type": "ephemeral"}));
        assert!(ms[1]["content"].as_array().unwrap().iter().all(|p| p.get("cache_control").is_none()));
    }

    #[test]
    fn python_json_text() {
        let v: Value =
            serde_json::from_str(r#"{"command": "ls -la", "n": [1, 2.5, true, null], "u": "é😀\n"}"#)
                .unwrap();
        assert_eq!(
            py_dumps(&v),
            r#"{"command": "ls -la", "n": [1, 2.5, true, null], "u": "\u00e9\ud83d\ude00\n"}"#
        );
        assert_eq!(py_repr("foo"), "'foo'");
        assert_eq!(py_repr("it's"), "\"it's\"");
    }

    #[test]
    fn cache_markers_on_system_and_request_ends() {
        let mut ms = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "content": null, "tool_calls": []}),
            json!({"role": "tool", "content": "r", "tool_call_id": "c"}),
            json!({"role": "assistant", "content": "a"}),
            json!({"role": "user", "content": "q2"}),
        ];
        apply_cache_markers(&mut ms, "5m");
        assert_eq!(ms[0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(ms[5]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(ms[3]["cache_control"], json!({"type": "ephemeral"})); // before the 2nd assistant
        assert_eq!(ms[1]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert!(ms[2].get("cache_control").is_none() && ms[4]["content"].is_string());
    }

    #[test]
    fn ids_are_unique_in_the_response_and_the_conversation() {
        let mut taken: HashSet<String> = ["call_0".to_string()].into();
        let call =
            |id: &str| ToolCall { id: id.into(), name: "t".into(), arguments: "{}".into(), cut_off: false };
        let mut r = NormalizedResponse {
            tool_calls: vec![call("call_0"), call(""), call("x"), call("x")],
            ..Default::default()
        };
        ensure_unique_ids(&mut r, &mut taken);
        let ids: Vec<&str> = r.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_ne!(ids[0], "call_0");
        assert!(ids[1].starts_with("call_") && ids[1].len() > 10);
        assert_eq!(ids[2], "x");
        assert_ne!(ids[3], "x");
        let set: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(set.len(), 4);
    }
}
