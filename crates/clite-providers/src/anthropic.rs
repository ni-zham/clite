//! Anthropic Messages API (mirrors `transports/anthropic_messages.py`).
//!
//! Differences from the internal (OpenAI-style) format that this transport bridges:
//!
//! * the system prompt is a top-level field, not a message;
//! * tool results are `tool_result` blocks inside a *user* message;
//! * roles must strictly alternate, so adjacent same-role messages are merged;
//! * thinking blocks carry a signature and must be replayed byte-for-byte on the next request,
//!   so the raw blocks are kept in `provider_data` and reused verbatim.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use clite_core::{
    ChatRequest, ChunkFn, FinishReason, NormalizedResponse, ProviderError, StreamChunk, ToolCall, ToolSchema,
    Usage,
};

use crate::endpoint::Endpoint;
use crate::errors::{http_error, parse_json};
use crate::http::{Accumulator, HttpRequest};
use crate::wire::{apply_cache_markers, internal_messages, py_dumps};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_MAX_TOKENS: u64 = 8192;
pub const MIN_THINKING_BUDGET: u64 = 1024;
pub const REPLAY_KEY: &str = "anthropic_blocks";
const EMPTY_PLACEHOLDER: &str = "(no content)";
const DROPPED_BEFORE_FALLBACK: &[&str] = &["thinking", "redacted_thinking", "connector_text", "tool_use"];

fn stop_reason(raw: &str) -> FinishReason {
    match raw {
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

// ── outgoing conversion ──────────────────────────────────────────────────────────────────

fn text_block(text: &str, marker: Option<&Value>) -> Value {
    let mut b = json!({"type": "text", "text": text});
    if let Some(m) = marker {
        b["cache_control"] = m.clone();
    }
    b
}

/// Tool ids must match `^[a-zA-Z0-9_-]+$`; another provider's ids may not.
fn tool_id(raw: &Value) -> Value {
    match raw.as_str() {
        Some(s) => json!(
            s.chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
                .collect::<String>()
        ),
        None => raw.clone(),
    }
}

fn convert_part(part: &Value) -> Option<Value> {
    match part {
        Value::String(s) => (!s.is_empty()).then(|| text_block(s, None)),
        Value::Object(p) => match p.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = p.get("text").and_then(Value::as_str).unwrap_or("");
                (!text.is_empty()).then(|| text_block(text, p.get("cache_control").filter(|m| !m.is_null())))
            }
            Some("image_url") => {
                let url = part.pointer("/image_url/url").and_then(Value::as_str).unwrap_or("");
                let source = if let Some(rest) = url.strip_prefix("data:") {
                    let (header, data) = rest.split_once(',').unwrap_or((rest, ""));
                    let media = header.split(';').next().filter(|m| !m.is_empty()).unwrap_or("image/png");
                    json!({"type": "base64", "media_type": media, "data": data})
                } else {
                    json!({"type": "url", "url": url})
                };
                let mut block = json!({"type": "image", "source": source});
                if let Some(m) = p.get("cache_control").filter(|m| !m.is_null()) {
                    block["cache_control"] = m.clone();
                }
                Some(block)
            }
            _ => Some(part.clone()), // already an Anthropic-native block
        },
        _ => None,
    }
}

fn content_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) if !s.is_empty() => vec![text_block(s, None)],
        Value::Array(parts) => parts.iter().filter_map(convert_part).collect(),
        _ => Vec::new(),
    }
}

fn mark_last(blocks: &mut [Value], marker: Option<&Value>) {
    if let (Some(m), Some(last)) = (marker, blocks.last_mut()) {
        last["cache_control"] = m.clone();
    }
}

fn parse_arguments(raw: &Value) -> Value {
    match raw {
        Value::Object(_) => raw.clone(),
        Value::String(s) => match serde_json::from_str::<Value>(if s.is_empty() { "{}" } else { s }) {
            Ok(v @ Value::Object(_)) => v,
            _ => json!({}),
        },
        _ => json!({}),
    }
}

/// `(system_blocks, messages)` in Anthropic's shape, from internal messages.
pub fn convert_messages(messages: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut system = Vec::new();
    let mut converted: Vec<Value> = Vec::new();
    let push = |role: &str, blocks: Vec<Value>, converted: &mut Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = converted.last_mut().filter(|l| l["role"] == role) {
            last["content"].as_array_mut().unwrap().extend(blocks);
        } else {
            converted.push(json!({"role": role, "content": blocks}));
        }
    };
    for message in messages {
        let role = message["role"].as_str().unwrap_or("");
        let marker = message.get("cache_control").filter(|m| !m.is_null());
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        match role {
            "system" => {
                let mut blocks = content_blocks(&content);
                mark_last(&mut blocks, marker);
                system.extend(blocks);
            }
            "user" => {
                let mut blocks = content_blocks(&content);
                if blocks.is_empty() {
                    blocks.push(text_block(EMPTY_PLACEHOLDER, None));
                }
                mark_last(&mut blocks, marker);
                push("user", blocks, &mut converted);
            }
            "assistant" => {
                let replay =
                    message.pointer(&format!("/provider_data/{REPLAY_KEY}")).and_then(Value::as_array);
                let mut blocks = match replay {
                    Some(r) if !r.is_empty() => r.clone(),
                    _ => {
                        let mut blocks = content_blocks(&content);
                        for call in message.get("tool_calls").and_then(Value::as_array).into_iter().flatten()
                        {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tool_id(&call["id"]),
                                "name": call.pointer("/function/name").cloned().unwrap_or(Value::Null),
                                "input": parse_arguments(call.pointer("/function/arguments").unwrap_or(&Value::Null)),
                            }));
                        }
                        blocks
                    }
                };
                mark_last(&mut blocks, marker);
                push("assistant", blocks, &mut converted);
            }
            "tool" => {
                // A result may hold text and image blocks; one with nothing left in it (only
                // empty text) is sent as empty text, as a plain empty result is.
                let result = match &content {
                    Value::String(s) => Value::String(s.clone()),
                    other => match content_blocks(other) {
                        blocks if blocks.is_empty() => Value::String(String::new()),
                        blocks => Value::Array(blocks),
                    },
                };
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_id(message.get("tool_call_id").unwrap_or(&Value::Null)),
                    "content": result,
                });
                if let Some(m) = marker {
                    block["cache_control"] = m.clone();
                }
                push("user", vec![block], &mut converted);
            }
            _ => {}
        }
    }
    if converted.first().is_some_and(|m| m["role"] != "user") {
        converted
            .insert(0, json!({"role": "user", "content": [text_block("(conversation continues)", None)]}));
    }
    (system, converted)
}

pub fn convert_tools(tools: &[ToolSchema]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let schema = if t.parameters.is_object() {
                t.parameters.clone()
            } else {
                json!({"type": "object", "properties": {}})
            };
            json!({"name": t.name, "description": t.description, "input_schema": schema})
        })
        .collect()
}

/// Keep a manual thinking budget below `max_tokens`, which it counts toward.
pub fn fit_thinking_budget(body: &mut Map<String, Value>) {
    let Some(thinking) = body.get("thinking").cloned() else { return };
    if thinking["type"] != "enabled" {
        return;
    }
    let max_tokens = body.get("max_tokens").and_then(Value::as_u64).unwrap_or(0);
    if thinking["budget_tokens"].as_u64().unwrap_or(0) < max_tokens {
        return;
    }
    let budget = MIN_THINKING_BUDGET.max(max_tokens / 2);
    if budget < max_tokens {
        let mut t = thinking;
        t["budget_tokens"] = json!(budget);
        body.insert("thinking".into(), t);
    } else {
        body.remove("thinking");
    }
}

/// Add `extra` to `headers`; beta flags join the ones already there.
fn add_headers(headers: &mut Vec<(String, String)>, extra: Vec<(String, String)>) {
    for (name, value) in extra {
        if let Some(existing) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&name)) {
            if name.eq_ignore_ascii_case("anthropic-beta") && !existing.1.is_empty() {
                let mut flags: Vec<String> = Vec::new();
                for f in
                    format!("{},{}", existing.1, value).split(',').map(str::trim).filter(|f| !f.is_empty())
                {
                    if !flags.iter().any(|x| x == f) {
                        flags.push(f.to_string());
                    }
                }
                existing.1 = flags.join(",");
            } else {
                existing.1 = value;
            }
        } else {
            headers.push((name, value));
        }
    }
}

pub fn messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") { format!("{base}/messages") } else { format!("{base}/v1/messages") }
}

pub fn build_request(
    ep: &Endpoint,
    request: &ChatRequest,
    stream: bool,
) -> Result<HttpRequest, ProviderError> {
    let model = request.model.as_str();
    let profile = &ep.profile;
    let params = &request.params;
    let mut internal = internal_messages(&request.messages);
    if profile.wants_cache_markers(model) {
        apply_cache_markers(&mut internal, &ep.cache_ttl);
    }
    let (system, converted) = convert_messages(&internal);
    let max_tokens = params
        .max_tokens
        .or(ep.config_max_tokens)
        .or_else(|| profile.max_tokens(model))
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("messages".into(), Value::Array(converted));
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    let tools = convert_tools(&request.tools);
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    let extras =
        profile.extra_body(model, &params.reasoning_effort, params.show_reasoning, ep.progress_updates);
    // Thinking fixes the sampling temperature server-side; sending one is an error.
    if let Some(t) = profile.resolve_temperature(model, params.temperature)
        && !extras.contains_key("thinking")
    {
        body.insert("temperature".into(), json!(t));
    }
    if stream {
        body.insert("stream".into(), json!(true));
    }
    body.extend(extras);
    if ep.refusal_fallback {
        body.extend(profile.refusal_fallback_fields(model, &ep.base_url));
    }
    body.extend(params.extra_body.clone());
    fit_thinking_budget(&mut body);
    let body = Value::Object(body);
    let mut headers = profile.headers(&ep.api_key);
    add_headers(&mut headers, vec![("anthropic-version".into(), ANTHROPIC_VERSION.into())]);
    headers.push(("Accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()));
    add_headers(&mut headers, profile.request_headers(&body));
    Ok(HttpRequest { url: messages_url(&ep.base_url), headers, body })
}

// ── incoming conversion ──────────────────────────────────────────────────────────────────

pub fn parse_usage(raw: &Value) -> Option<Usage> {
    let raw = raw.as_object()?;
    let n = |k: &str| raw.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(Usage {
        input_tokens: n("input_tokens"),
        output_tokens: n("output_tokens"),
        cache_read_tokens: n("cache_read_input_tokens"),
        cache_write_tokens: n("cache_creation_input_tokens"),
        reasoning_tokens: raw
            .get("output_tokens_details")
            .and_then(|d| d.get("thinking_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// What a model that declined wrote before the last `fallback` block is not part of the answer,
/// except its text, which the next model continued.
fn after_fallback(blocks: Vec<Value>) -> Vec<Value> {
    let boundary = blocks.iter().rposition(|b| b["type"] == "fallback");
    blocks
        .into_iter()
        .enumerate()
        .filter(|(i, b)| {
            boundary.is_none_or(|bound| *i >= bound)
                || !DROPPED_BEFORE_FALLBACK.contains(&b["type"].as_str().unwrap_or(""))
        })
        .map(|(_, b)| b)
        .collect()
}

fn declined_because(details: &Value) -> String {
    let explanation = details.get("explanation").and_then(Value::as_str).unwrap_or("").trim();
    if !explanation.is_empty() {
        return explanation.to_string();
    }
    let category = details.get("category").and_then(Value::as_str).unwrap_or("").trim();
    if category.is_empty() { String::new() } else { format!("Refusal category: {category}.") }
}

pub fn response_from_blocks(
    blocks: Vec<Value>,
    stop: &str,
    usage: Option<Usage>,
    model: &str,
    iterations: &Value,
    stop_details: &Value,
) -> NormalizedResponse {
    // With a server-side fallback, the attempt that produced the message is the
    // `fallback_message` iteration: its counts and model are the response's own.
    let served =
        iterations.as_array().and_then(|it| it.iter().rev().find(|e| e["type"] == "fallback_message"));
    let (usage, mut served_by) = match served {
        Some(entry) => {
            (parse_usage(entry).or(Some(Usage::default())), entry["model"].as_str().unwrap_or("").to_string())
        }
        None => (usage, String::new()),
    };
    let has_switch = blocks.iter().any(|b| b["type"] == "fallback");
    let blocks = if has_switch {
        if served_by.is_empty() {
            served_by = blocks
                .iter()
                .rev()
                .find(|b| b["type"] == "fallback")
                .and_then(|b| b.pointer("/to/model"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        after_fallback(blocks)
    } else {
        blocks
    };
    let model = if served_by.is_empty() { model.to_string() } else { served_by };
    if stop == "refusal" {
        return NormalizedResponse {
            content: None,
            finish_reason: FinishReason::ContentFilter,
            usage,
            model,
            refusal: declined_because(stop_details),
            ..Default::default()
        };
    }
    let text: String =
        blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
    let thinking: Vec<&str> = blocks
        .iter()
        .filter(|b| b["type"] == "thinking")
        .filter_map(|b| b["thinking"].as_str())
        .filter(|t| !t.is_empty())
        .collect();
    let mut calls: Vec<ToolCall> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| {
            let input = match &b["input"] {
                Value::Null => json!({}),
                Value::Object(m) if m.is_empty() => json!({}),
                other => other.clone(),
            };
            ToolCall {
                id: b["id"].as_str().map(str::to_string).unwrap_or_else(|| b["id"].to_string()),
                name: b["name"].as_str().map(str::to_string).unwrap_or_else(|| b["name"].to_string()),
                arguments: py_dumps(&input),
                cut_off: false,
            }
        })
        .collect();
    if stop_reason(stop) == FinishReason::Length
        && blocks.last().is_some_and(|b| b["type"] == "tool_use")
        && let Some(last) = calls.last_mut()
    {
        last.cut_off = true;
    }
    let needs_replay =
        has_switch || blocks.iter().any(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking");
    NormalizedResponse {
        content: Some(text).filter(|t| !t.is_empty()),
        finish_reason: if calls.is_empty() { stop_reason(stop) } else { FinishReason::ToolCalls },
        tool_calls: calls,
        reasoning: Some(thinking.join("\n\n")).filter(|t| !t.is_empty()),
        usage,
        model,
        refusal: String::new(),
        provider_data: needs_replay.then(|| json!({REPLAY_KEY: blocks})),
    }
}

pub fn parse_response(payload: &Value) -> NormalizedResponse {
    response_from_blocks(
        payload["content"].as_array().cloned().unwrap_or_default(),
        payload["stop_reason"].as_str().unwrap_or(""),
        parse_usage(&payload["usage"]),
        payload["model"].as_str().unwrap_or(""),
        payload.pointer("/usage/iterations").unwrap_or(&Value::Null),
        &payload["stop_details"],
    )
}

pub struct AnthropicAccumulator {
    blocks: BTreeMap<usize, Value>,
    partial_json: HashMap<usize, String>,
    stop_reason: String,
    stop_details: Value,
    iterations: Value,
    thinking_index: Option<usize>,
    usage: Usage,
    model: String,
    tool_count: usize,
    done: bool,
}

impl AnthropicAccumulator {
    pub fn new(model: &str) -> Self {
        AnthropicAccumulator {
            blocks: BTreeMap::new(),
            partial_json: HashMap::new(),
            stop_reason: String::new(),
            stop_details: Value::Null,
            iterations: Value::Null,
            thinking_index: None,
            usage: Usage::default(),
            model: model.to_string(),
            tool_count: 0,
            done: false,
        }
    }

    fn apply_delta(&mut self, index: usize, delta: &Value, on_chunk: ChunkFn<'_>) {
        let block = self.blocks.entry(index).or_insert_with(|| json!({}));
        let append = |block: &mut Value, key: &str, text: &str| {
            let current = block[key].as_str().unwrap_or("").to_string();
            block[key] = json!(current + text);
        };
        match delta["type"].as_str().unwrap_or("") {
            "text_delta" => {
                let text = delta["text"].as_str().unwrap_or("");
                append(block, "text", text);
                if !text.is_empty() {
                    on_chunk(StreamChunk::Text(text.to_string()));
                }
            }
            "thinking_delta" => {
                let text = delta["thinking"].as_str().unwrap_or("");
                append(block, "thinking", text);
                let mut shown = text.to_string();
                if !text.is_empty() && self.thinking_index != Some(index) {
                    if self.thinking_index.is_some() {
                        shown = format!("\n\n{text}"); // as in the finished response
                    }
                    self.thinking_index = Some(index);
                }
                if !shown.is_empty() {
                    on_chunk(StreamChunk::Reasoning(shown));
                }
            }
            "signature_delta" => append(block, "signature", delta["signature"].as_str().unwrap_or("")),
            "input_json_delta" => {
                self.partial_json
                    .entry(index)
                    .or_default()
                    .push_str(delta["partial_json"].as_str().unwrap_or(""));
            }
            _ => {}
        }
    }

    fn close_block(&mut self, index: usize) {
        if let Some(partial) = self.partial_json.remove(&index) {
            let input = serde_json::from_str::<Value>(if partial.is_empty() { "{}" } else { &partial })
                .unwrap_or(json!({}));
            if let Some(block) = self.blocks.get_mut(&index) {
                block["input"] = input;
            }
        }
    }
}

impl Accumulator for AnthropicAccumulator {
    fn feed(&mut self, event: &str, data: &str, on_chunk: ChunkFn<'_>) -> Result<bool, ProviderError> {
        let Some(payload) = parse_json(data) else { return Ok(true) };
        let kind = payload["type"].as_str().unwrap_or(event).to_string();
        let index = payload["index"].as_u64().unwrap_or(0) as usize;
        match kind.as_str() {
            "message_start" => {
                let message = &payload["message"];
                if let Some(m) = message["model"].as_str().filter(|m| !m.is_empty()) {
                    self.model = m.to_string();
                }
                self.usage = parse_usage(&message["usage"]).unwrap_or_default();
            }
            "content_block_start" => {
                let block =
                    payload.get("content_block").cloned().filter(Value::is_object).unwrap_or(json!({}));
                if block["type"] == "tool_use" {
                    on_chunk(StreamChunk::ToolCallStart {
                        index: self.tool_count,
                        id: block["id"].as_str().unwrap_or("").to_string(),
                        name: block["name"].as_str().unwrap_or("").to_string(),
                    });
                    self.tool_count += 1;
                }
                self.blocks.insert(index, block);
            }
            "content_block_delta" => self.apply_delta(index, &payload["delta"], on_chunk),
            "content_block_stop" => self.close_block(index),
            "message_delta" => {
                if let Some(r) =
                    payload.pointer("/delta/stop_reason").and_then(Value::as_str).filter(|r| !r.is_empty())
                {
                    self.stop_reason = r.to_string();
                }
                if let Some(d) = payload.pointer("/delta/stop_details").filter(|d| !d.is_null()) {
                    self.stop_details = d.clone();
                }
                let usage = &payload["usage"];
                let n = |k: &str| usage[k].as_u64().filter(|v| *v > 0);
                if let Some(v) = n("output_tokens") {
                    self.usage.output_tokens = v;
                }
                // Cumulative counts: some compatible servers report input only here.
                if let Some(v) = n("input_tokens") {
                    self.usage.input_tokens = v;
                }
                if let Some(v) = n("cache_read_input_tokens") {
                    self.usage.cache_read_tokens = v;
                }
                if let Some(v) = n("cache_creation_input_tokens") {
                    self.usage.cache_write_tokens = v;
                }
                if usage["iterations"].as_array().is_some_and(|a| !a.is_empty()) {
                    self.iterations = usage["iterations"].clone();
                }
            }
            "message_stop" => {
                self.done = true;
                return Ok(false);
            }
            "error" => {
                let status = match payload.pointer("/error/type").and_then(Value::as_str).unwrap_or("") {
                    "overloaded_error" => 529,
                    "rate_limit_error" => 429,
                    "api_error" => 500,
                    _ => 400,
                };
                return Err(http_error(status, data, None));
            }
            _ => {}
        }
        Ok(true)
    }

    fn finish(&mut self, ended_cleanly: bool) -> Result<NormalizedResponse, ProviderError> {
        if !ended_cleanly && !self.done && self.stop_reason.is_empty() {
            return Err(ProviderError::Connection(
                "the stream ended before the response was complete".into(),
            ));
        }
        let indexes: Vec<usize> = self.partial_json.keys().copied().collect();
        for index in indexes {
            self.close_block(index);
        }
        let blocks: Vec<Value> = std::mem::take(&mut self.blocks).into_values().collect();
        Ok(response_from_blocks(
            blocks,
            &self.stop_reason,
            Some(self.usage),
            &self.model,
            &self.iterations,
            &self.stop_details,
        ))
    }

    fn parse_whole(
        &mut self,
        payload: &Value,
        on_chunk: ChunkFn<'_>,
    ) -> Result<NormalizedResponse, ProviderError> {
        let response = parse_response(payload);
        if let Some(r) = &response.reasoning {
            on_chunk(StreamChunk::Reasoning(r.clone()));
        }
        if let Some(t) = &response.content {
            on_chunk(StreamChunk::Text(t.clone()));
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::get_profile;
    use clite_core::{Config, Message, RequestParams};
    use std::sync::Mutex;

    fn call() -> Value {
        json!({"id": "call_1", "type": "function", "function": {"name": "terminal", "arguments": "{\"command\": \"ls\"}"}})
    }

    fn history() -> Vec<Value> {
        vec![
            json!({"role": "system", "content": "You are helpful."}),
            json!({"role": "user", "content": "list files"}),
            json!({"role": "assistant", "content": null, "tool_calls": [call()]}),
            json!({"role": "tool", "tool_call_id": "call_1", "name": "terminal", "content": "{\"output\": \"a.txt\"}"}),
        ]
    }

    #[test]
    fn system_moves_out_and_tool_results_are_wrapped() {
        let (system, messages) = convert_messages(&history());
        assert_eq!(system, vec![json!({"type": "text", "text": "You are helpful."})]);
        assert_eq!(
            messages,
            vec![
                json!({"role": "user", "content": [{"type": "text", "text": "list files"}]}),
                json!({"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "terminal", "input": {"command": "ls"}}]}),
                json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "{\"output\": \"a.txt\"}"}]}),
            ]
        );
    }

    #[test]
    fn adjacent_roles_merge_and_a_user_turn_leads() {
        let mut second = call();
        second["id"] = json!("call.2");
        let (_, messages) = convert_messages(&[
            json!({"role": "assistant", "content": null, "tool_calls": [call(), second]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "one"}),
            json!({"role": "tool", "tool_call_id": "call.2", "content": "two"}),
            json!({"role": "user", "content": "and now?"}),
        ]);
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        let kinds: Vec<&str> =
            messages[2]["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["tool_result", "tool_result", "text"]);
        // An id another provider wrote with a character Anthropic refuses is made valid, both sides.
        assert_eq!(messages[1]["content"][1]["id"], "call_2");
        assert_eq!(messages[2]["content"][1]["tool_use_id"], "call_2");
    }

    #[test]
    fn signed_thinking_is_replayed_verbatim_and_images_convert() {
        let blocks = json!([{"type": "thinking", "thinking": "plan", "signature": "sig=="},
                            {"type": "tool_use", "id": "call_1", "name": "terminal", "input": {"command": "ls"}}]);
        let (_, messages) = convert_messages(&[
            json!({"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]}),
            json!({"role": "assistant", "content": null, "tool_calls": [call()], "provider_data": {REPLAY_KEY: blocks.clone()}}),
            json!({"role": "user", "content": ""}),
        ]);
        assert_eq!(
            messages[0]["content"][1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
        );
        assert_eq!(messages[1]["content"], blocks);
        assert_eq!(messages[2]["content"][0]["text"], EMPTY_PLACEHOLDER);
    }

    #[test]
    fn tool_results_with_pictures_hold_text_and_image_blocks() {
        let picture = json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUFB"}});
        let mut tool = Message::tool_result("call_1", "screenshot", "shot taken");
        tool.parts = Some(vec![json!({"type": "text", "text": "shot taken"}), picture.clone()]);
        let mut bare = Message::tool_result("call.2", "screenshot", "");
        bare.parts = Some(vec![json!({"type": "text", "text": ""}), picture]);
        let mut empty = Message::tool_result("call_3", "screenshot", "");
        empty.parts = Some(vec![json!({"type": "text", "text": ""})]);
        let mut second = call();
        second["id"] = json!("call.2");
        let mut internal =
            vec![json!({"role": "assistant", "content": null, "tool_calls": [call(), second]})];
        internal.extend(crate::wire::internal_messages(&[tool, bare, empty, Message::user("and now?")]));
        let (_, messages) = convert_messages(&internal);
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "QUFB"}});
        let blocks = messages[2]["content"].as_array().unwrap();
        assert_eq!(
            blocks[0],
            json!({"type": "tool_result", "tool_use_id": "call_1",
                   "content": [{"type": "text", "text": "shot taken"}, image.clone()]})
        );
        // No empty text block: only the picture is left.
        assert_eq!(blocks[1]["tool_use_id"], "call_2");
        assert_eq!(blocks[1]["content"], json!([image]));
        // Nothing left at all: empty text, as an empty plain result is sent.
        assert_eq!(blocks[2]["content"], "");
        // The user's next message joins the same turn, after the results.
        assert_eq!(blocks[3], json!({"type": "text", "text": "and now?"}));
        assert_eq!(blocks.len(), 4);
    }

    #[test]
    fn cache_markers_land_on_blocks() {
        let marker = json!({"type": "ephemeral", "ttl": "1h"});
        let (system, messages) = convert_messages(&[
            json!({"role": "system", "content": [{"type": "text", "text": "sys", "cache_control": marker}]}),
            json!({"role": "user", "content": "q"}),
            json!({"role": "assistant", "content": null, "tool_calls": [call()], "cache_control": marker}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "r", "cache_control": marker}),
        ]);
        assert_eq!(system[0]["cache_control"], marker);
        assert_eq!(messages[1]["content"][0]["cache_control"], marker);
        assert_eq!(messages[2]["content"][0]["cache_control"], marker);
    }

    fn endpoint(model: &str) -> Endpoint {
        let profile = get_profile("anthropic", &Config::default()).unwrap();
        let mut ep = Endpoint::new(profile, model, "https://api.anthropic.com", "test-key");
        ep.model = model.into();
        ep
    }

    fn request(model: &str, params: RequestParams) -> ChatRequest {
        let mut assistant = Message::assistant("");
        assistant.content = None;
        assistant.tool_calls = vec![clite_core::ToolCall {
            id: "call_1".into(),
            name: "terminal".into(),
            arguments: "{\"command\": \"ls\"}".into(),
            cut_off: false,
        }];
        ChatRequest {
            model: model.into(),
            messages: vec![
                Message::system("You are helpful."),
                Message::user("list files"),
                assistant,
                Message::tool_result("call_1", "terminal", "a.txt"),
            ],
            tools: vec![ToolSchema {
                name: "terminal".into(),
                description: "run".into(),
                parameters: json!({"type": "object"}),
            }],
            params,
        }
    }

    #[test]
    fn request_shape_headers_and_cache_markers() {
        let r = build_request(
            &endpoint("claude-opus-5-5"),
            &request("claude-opus-5-5", RequestParams::default()),
            true,
        )
        .unwrap();
        assert_eq!(r.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(r.header("x-api-key"), Some("test-key"));
        assert_eq!(r.header("anthropic-version"), Some(ANTHROPIC_VERSION));
        assert_eq!(
            r.header("anthropic-beta"),
            Some("thinking-display-updates-2026-08-18,server-side-fallback-2026-07-01")
        );
        assert_eq!(r.body["max_tokens"], 64_000);
        assert_eq!(r.body["stream"], true);
        assert_eq!(r.body["fallbacks"], "default");
        assert_eq!(r.body["thinking"], json!({"type": "adaptive", "display": "updates"}));
        assert_eq!(r.body["system"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(r.body["tools"][0]["input_schema"], json!({"type": "object"}));
        // the last message (the tool result) and the message before the assistant reply
        assert_eq!(r.body["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(r.body["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert!(r.body.get("temperature").is_none());

        let old = build_request(
            &endpoint("claude-3-5-sonnet"),
            &request("claude-3-5-sonnet", RequestParams { temperature: Some(0.3), ..Default::default() }),
            true,
        )
        .unwrap();
        assert_eq!(old.body["temperature"], 0.3);
        assert_eq!(old.body["max_tokens"], 32_000);
        assert!(old.header("anthropic-beta").is_none());
    }

    #[test]
    fn a_thinking_budget_stays_under_a_lowered_max_tokens() {
        for (max, expected) in
            [(None, Some(16384)), (Some(8192), Some(4096)), (Some(1500), Some(1024)), (Some(1024), None)]
        {
            let params =
                RequestParams { reasoning_effort: "high".into(), max_tokens: max, ..Default::default() };
            let r =
                build_request(&endpoint("claude-sonnet-4-5"), &request("claude-sonnet-4-5", params), true)
                    .unwrap();
            assert_eq!(
                r.body.pointer("/thinking/budget_tokens").and_then(Value::as_u64),
                expected,
                "{max:?}"
            );
        }
    }

    fn sse(acc: &mut AnthropicAccumulator, events: &[Value]) -> (Vec<String>, Vec<String>) {
        let seen = Mutex::new((Vec::new(), Vec::new()));
        let f = |c: StreamChunk| match c {
            StreamChunk::Text(t) => seen.lock().unwrap().0.push(t),
            StreamChunk::Reasoning(t) => seen.lock().unwrap().1.push(t),
            _ => {}
        };
        for e in events {
            let more = acc.feed(e["type"].as_str().unwrap(), &e.to_string(), &f).unwrap();
            assert_eq!(more, e["type"] != "message_stop");
        }
        seen.into_inner().unwrap()
    }

    #[test]
    fn stream_assembles_thinking_text_and_tool_input() {
        let mut acc = AnthropicAccumulator::new("m");
        let (text, thoughts) = sse(
            &mut acc,
            &[
                json!({"type": "message_start", "message": {"model": "claude-x", "usage": {"input_tokens": 7, "cache_read_input_tokens": 3}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "ping"}),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "thinking", "thinking": ""}}),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "thinking_delta", "thinking": "more"}}),
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "text_delta", "text": "On it"}}),
                json!({"type": "content_block_stop", "index": 2}),
                json!({"type": "content_block_start", "index": 3, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "terminal", "input": {}}}),
                json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": "{\"command\""}}),
                json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": ": \"ls\"}"}}),
                json!({"type": "content_block_stop", "index": 3}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
                json!({"type": "message_stop"}),
            ],
        );
        let r = acc.finish(true).unwrap();
        assert_eq!(text, vec!["On it"]);
        assert_eq!(thoughts, vec!["plan", "\n\nmore"]);
        assert_eq!(r.content.as_deref(), Some("On it"));
        assert_eq!(r.reasoning.as_deref(), Some("plan\n\nmore"));
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"ls\"}");
        assert_eq!(
            r.provider_data.as_ref().unwrap()[REPLAY_KEY][0],
            json!({"type": "thinking", "thinking": "plan", "signature": "sig"})
        );
        let u = r.usage.unwrap();
        assert_eq!((u.prompt_tokens(), u.output_tokens), (10, 42));
        assert_eq!(r.model, "claude-x");
    }

    #[test]
    fn a_tool_call_cut_off_by_the_output_limit_is_marked() {
        let mut acc = AnthropicAccumulator::new("m");
        sse(
            &mut acc,
            &[
                json!({"type": "message_start", "message": {"model": "claude-x", "usage": {"input_tokens": 1}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {}}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"content\": \"aaa"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}}),
                json!({"type": "message_stop"}),
            ],
        );
        let r = acc.finish(true).unwrap();
        assert!(r.tool_calls[0].cut_off);
        assert_eq!(r.tool_calls[0].arguments, "{}");
    }

    #[test]
    fn refusals_keep_nothing_and_say_why() {
        let r = parse_response(
            &json!({"model": "claude-x", "content": [{"type": "text", "text": "partial"}],
            "stop_reason": "refusal", "stop_details": {"category": "cyber"}, "usage": {"input_tokens": 5, "output_tokens": 1}}),
        );
        assert_eq!(r.finish_reason, FinishReason::ContentFilter);
        assert!(r.content.is_none() && r.tool_calls.is_empty() && r.provider_data.is_none());
        assert_eq!(r.refusal, "Refusal category: cyber.");
    }

    #[test]
    fn a_fallback_answer_names_the_model_that_answered() {
        let r = parse_response(&json!({
            "model": "claude-opus-4-8",
            "content": [
                {"type": "thinking", "thinking": "x", "signature": "s"},
                {"type": "fallback", "from": {"model": "claude-fable-5"}, "to": {"model": "claude-opus-4-8"}, "trigger": {"type": "refusal", "category": "cyber"}},
                {"type": "text", "text": "Hi!"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 412, "output_tokens": 264, "iterations": [
                {"type": "message", "model": "claude-fable-5", "input_tokens": 535, "output_tokens": 0},
                {"type": "fallback_message", "model": "claude-opus-4-8", "input_tokens": 412, "output_tokens": 264}]}
        }));
        assert_eq!((r.content.as_deref(), r.model.as_str()), (Some("Hi!"), "claude-opus-4-8"));
        let kept: Vec<&str> = r.provider_data.as_ref().unwrap()[REPLAY_KEY]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(kept, vec!["fallback", "text"]);
        assert!(r.reasoning.is_none());
    }

    #[test]
    fn stream_errors_and_premature_ends() {
        let f = |_: StreamChunk| {};
        let mut acc = AnthropicAccumulator::new("m");
        let err = acc
            .feed(
                "error",
                r#"{"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}"#,
                &f,
            )
            .unwrap_err();
        assert!(matches!(err, ProviderError::Http { status: 529, retryable: true, .. }));
        let mut acc = AnthropicAccumulator::new("m");
        acc.feed("message_start", r#"{"type": "message_start", "message": {"usage": {}}}"#, &f).unwrap();
        assert!(matches!(acc.finish(false), Err(ProviderError::Connection(_))));
    }
}
