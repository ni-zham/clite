//! OpenAI Chat Completions: the protocol most providers speak (OpenAI, OpenRouter, DeepSeek,
//! Gemini's OpenAI endpoint, Ollama, vLLM, any custom base_url). Mirrors
//! `transports/chat_completions.py`, plus three repairs:
//!
//! * tool-call ids are unique per response and across the conversation (a provider that omits
//!   them, or numbers them per response, used to make later results answer earlier calls);
//! * a tool call the output limit cut off (`finish_reason: length`) is marked `cut_off`;
//! * a stream that breaks off before `[DONE]` or any finish reason is a connection error, not a
//!   silently truncated answer.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

use clite_core::{
    ChatRequest, ChunkFn, FinishReason, NormalizedResponse, ProviderError, StreamChunk, ToolCall, Usage,
};

use crate::endpoint::Endpoint;
use crate::errors::{http_error, parse_json};
use crate::http::{Accumulator, HttpRequest};
use crate::registry::Quirks;
use crate::wire::{apply_cache_markers, chat_tools, internal_messages, new_call_id};

/// Where Gemini's per-call `extra_content` (thought signatures) is kept for the next request.
pub const TOOL_EXTRA_KEY: &str = "chat_tool_extra";

/// Messages as they go on the wire: internal keys dropped, cache markers made portable.
pub fn wire_messages(messages: Vec<Value>, send_tool_extra: bool) -> Vec<Value> {
    messages
        .into_iter()
        .map(|message| {
            let Value::Object(mut clean) = message else { return message };
            let provider_data = clean.remove("provider_data");
            if let Some(marker) = clean.remove("cache_control") {
                match clean.get("content").cloned() {
                    Some(Value::String(s)) if !s.is_empty() => {
                        clean.insert(
                            "content".into(),
                            json!([{"type": "text", "text": s, "cache_control": marker}]),
                        );
                    }
                    Some(Value::Array(mut parts)) if !parts.is_empty() => {
                        if let Some(Value::Object(last)) = parts.last_mut() {
                            last.insert("cache_control".into(), marker);
                        }
                        clean.insert("content".into(), Value::Array(parts));
                    }
                    _ => {}
                }
            }
            let is_assistant = clean.get("role").and_then(Value::as_str) == Some("assistant");
            let has_calls = clean.get("tool_calls").and_then(Value::as_array).is_some_and(|c| !c.is_empty());
            if is_assistant && clean.get("content").is_none_or(Value::is_null) && !has_calls {
                clean.insert("content".into(), json!(""));
            }
            if send_tool_extra
                && has_calls
                && let Some(Value::Object(extras)) =
                    provider_data.as_ref().and_then(|d| d.get(TOOL_EXTRA_KEY))
                && let Some(Value::Array(calls)) = clean.get_mut("tool_calls")
            {
                for call in calls {
                    let id = call["id"].as_str().unwrap_or("").to_string();
                    if let Some(extra) = extras.get(&id) {
                        call["extra_content"] = extra.clone();
                    }
                }
            }
            Value::Object(clean)
        })
        .collect()
}

pub fn parse_usage(raw: &Value) -> Option<Usage> {
    let raw = raw.as_object()?;
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let details = raw.get("prompt_tokens_details");
    let prompt = n(raw.get("prompt_tokens"));
    let cached = {
        let c = n(details.and_then(|d| d.get("cached_tokens")));
        if c > 0 { c } else { n(raw.get("prompt_cache_hit_tokens")) }
    };
    let written = {
        let w = n(details.and_then(|d| d.get("cache_write_tokens")));
        if w > 0 { w } else { n(raw.get("cache_creation_input_tokens")) }
    };
    Some(Usage {
        input_tokens: prompt.saturating_sub(cached + written),
        output_tokens: n(raw.get("completion_tokens")),
        cache_read_tokens: cached,
        cache_write_tokens: written,
        reasoning_tokens: n(raw.get("completion_tokens_details").and_then(|d| d.get("reasoning_tokens"))),
    })
}

fn reasoning_text(source: &Value) -> String {
    for key in ["reasoning_content", "reasoning"] {
        if let Some(s) = source.get(key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    String::new()
}

fn finish_reason(raw: &str, has_calls: bool) -> FinishReason {
    if has_calls {
        return FinishReason::ToolCalls;
    }
    match raw {
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

fn arguments_text(raw: Option<&Value>) -> String {
    match raw {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => "{}".to_string(),
        Some(other) => other.to_string(),
    }
}

/// The request for one call.
pub fn build_request(
    ep: &Endpoint,
    request: &ChatRequest,
    stream: bool,
) -> Result<HttpRequest, ProviderError> {
    let model = request.model.as_str();
    let profile = &ep.profile;
    let mut messages = internal_messages(&request.messages);
    if profile.wants_cache_markers(model) {
        apply_cache_markers(&mut messages, &ep.cache_ttl);
    }
    let send_extra = ep.base_url.contains("generativelanguage.googleapis.com");
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("messages".into(), Value::Array(wire_messages(messages, send_extra)));
    if !request.tools.is_empty() {
        body.insert("tools".into(), Value::Array(chat_tools(&request.tools)));
    }
    let params = &request.params;
    if let Some(max) = params.max_tokens.or(ep.config_max_tokens).or_else(|| profile.max_tokens(model)) {
        body.insert(profile.max_tokens_param.clone(), json!(max));
    }
    if let Some(t) = profile.resolve_temperature(model, params.temperature) {
        body.insert("temperature".into(), json!(t));
    }
    if stream {
        body.insert("stream".into(), json!(true));
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    body.extend(profile.extra_body(
        model,
        &params.reasoning_effort,
        params.show_reasoning,
        ep.progress_updates,
    ));
    body.extend(params.extra_body.clone());
    let mut headers = profile.headers(&ep.api_key);
    headers.push(("Accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()));
    let mut url = format!("{}/chat/completions", ep.base_url.trim_end_matches('/'));
    if profile.quirks == Quirks::Azure {
        url = azure_url(&ep.base_url, model)?;
        body.remove("model");
    }
    Ok(HttpRequest { url, headers, body: Value::Object(body) })
}

/// Azure: `<resource>/openai/deployments/<deployment>/chat/completions?api-version=V`.
fn azure_url(base_url: &str, deployment: &str) -> Result<String, ProviderError> {
    let u = reqwest::Url::parse(base_url)
        .map_err(|e| ProviderError::Config(format!("Azure endpoint {base_url:?}: {e}")))?;
    if !matches!(u.path(), "" | "/") || u.fragment().is_some() || !u.username().is_empty() {
        return Err(ProviderError::Config(
            "Use the Azure resource root URL, optionally with ?api-version=VERSION.".into(),
        ));
    }
    let pairs: Vec<(String, String)> =
        u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    if pairs.iter().any(|(k, _)| k != "api-version") || pairs.len() > 1 {
        return Err(ProviderError::Config(
            "Use only one api-version parameter on the Azure resource URL.".into(),
        ));
    }
    let version = pairs.first().map(|(_, v)| v.clone()).unwrap_or_else(|| "2024-10-21".to_string());
    if version.is_empty() {
        return Err(ProviderError::Config("api-version cannot be empty.".into()));
    }
    let mut out = u.clone();
    out.set_query(None);
    out.path_segments_mut()
        .map_err(|_| ProviderError::Config("bad Azure endpoint".into()))?
        .clear()
        .extend(["openai", "deployments", deployment, "chat", "completions"]);
    out.query_pairs_mut().append_pair("api-version", &version);
    Ok(out.to_string())
}

#[derive(Debug, Default)]
struct Slot {
    provider_id: String,
    name: String,
    arguments: String,
    extra: Option<Value>,
    id: Option<String>,
}

/// Fed server-sent events one at a time.
pub struct ChatAccumulator {
    content: String,
    reasoning: String,
    calls: BTreeMap<usize, Slot>,
    finish_reason: String,
    usage: Option<Usage>,
    model: String,
    taken: HashSet<String>,
    done: bool,
}

impl ChatAccumulator {
    /// `taken`: tool-call ids the conversation already uses.
    pub fn new(model: &str, taken: HashSet<String>) -> Self {
        ChatAccumulator {
            content: String::new(),
            reasoning: String::new(),
            calls: BTreeMap::new(),
            finish_reason: String::new(),
            usage: None,
            model: model.to_string(),
            taken,
            done: false,
        }
    }

    fn assign_id(&mut self, provider_id: &str) -> String {
        let id = if provider_id.trim().is_empty() || self.taken.contains(provider_id) {
            new_call_id()
        } else {
            provider_id.to_string()
        };
        self.taken.insert(id.clone());
        id
    }

    fn slot_for(&mut self, call: &Value) -> usize {
        if let Some(i) = call.get("index").and_then(Value::as_u64) {
            return i as usize;
        }
        // No index (some servers send each call whole): match by id, else a new slot.
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        if !id.is_empty() {
            if let Some((i, _)) = self.calls.iter().find(|(_, s)| s.provider_id == id) {
                return *i;
            }
            return self.calls.keys().next_back().map_or(0, |k| k + 1);
        }
        self.calls.keys().next_back().copied().unwrap_or(0)
    }

    fn apply_call(&mut self, call: &Value, on_chunk: ChunkFn<'_>) {
        let index = self.slot_for(call);
        let slot = self.calls.entry(index).or_default();
        if let Some(id) = call.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            slot.provider_id = id.to_string();
        }
        let function = call.get("function").cloned().unwrap_or(Value::Null);
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            slot.name.push_str(name);
        }
        match function.get("arguments") {
            Some(Value::String(a)) => slot.arguments.push_str(a),
            Some(Value::Null) | None => {}
            Some(other) => slot.arguments.push_str(&other.to_string()),
        }
        if let Some(extra) = call.get("extra_content").filter(|e| !e.is_null()) {
            slot.extra = Some(extra.clone());
        }
        if slot.id.is_none() && !slot.name.is_empty() {
            let (provider_id, name) = (slot.provider_id.clone(), slot.name.clone());
            let id = self.assign_id(&provider_id);
            self.calls.get_mut(&index).unwrap().id = Some(id.clone());
            on_chunk(StreamChunk::ToolCallStart { index, id, name });
        }
    }

    fn response(&mut self) -> NormalizedResponse {
        let mut extras = Map::new();
        let mut calls = Vec::new();
        let slots: Vec<(usize, String, String, String, Option<Value>)> = self
            .calls
            .iter()
            .filter(|(_, s)| !s.name.is_empty())
            .map(|(i, s)| {
                (*i, s.id.clone().unwrap_or_default(), s.name.clone(), s.arguments.clone(), s.extra.clone())
            })
            .collect();
        for (_, id, name, arguments, extra) in slots {
            let id = if id.is_empty() { self.assign_id("") } else { id };
            if let Some(extra) = extra {
                extras.insert(id.clone(), extra);
            }
            calls.push(ToolCall {
                id,
                name,
                arguments: if arguments.is_empty() { "{}".into() } else { arguments },
                cut_off: false,
            });
        }
        if self.finish_reason == "length"
            && let Some(last) = calls.last_mut()
        {
            last.cut_off = true;
        }
        NormalizedResponse {
            content: Some(std::mem::take(&mut self.content)).filter(|s| !s.is_empty()),
            finish_reason: finish_reason(&self.finish_reason, !calls.is_empty()),
            tool_calls: calls,
            reasoning: Some(std::mem::take(&mut self.reasoning)).filter(|s| !s.is_empty()),
            usage: self.usage,
            model: self.model.clone(),
            refusal: String::new(),
            provider_data: (!extras.is_empty()).then(|| json!({TOOL_EXTRA_KEY: extras})),
        }
    }
}

fn stream_error(chunk: &Value, data: &str) -> ProviderError {
    let code = &chunk["error"]["code"];
    let status = match code {
        Value::Number(n) => n.as_u64().map(|n| n as u16),
        Value::String(s) => s.parse::<u16>().ok(),
        _ => None,
    }
    .filter(|s| (100..600).contains(s))
    .unwrap_or(500);
    http_error(status, data, None)
}

impl Accumulator for ChatAccumulator {
    fn feed(&mut self, _event: &str, data: &str, on_chunk: ChunkFn<'_>) -> Result<bool, ProviderError> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(false);
        }
        let Some(chunk) = parse_json(data) else { return Ok(true) }; // keep-alives and junk
        if chunk.get("error").is_some_and(Value::is_object) {
            return Err(stream_error(&chunk, data));
        }
        if let Some(m) = chunk.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            self.model = m.to_string();
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            self.usage = parse_usage(u);
        }
        for choice in chunk.get("choices").and_then(Value::as_array).cloned().unwrap_or_default() {
            let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
            if let Some(text) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                self.content.push_str(text);
                on_chunk(StreamChunk::Text(text.to_string()));
            }
            let thought = reasoning_text(&delta);
            if !thought.is_empty() {
                self.reasoning.push_str(&thought);
                on_chunk(StreamChunk::Reasoning(thought));
            }
            for call in delta.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default() {
                self.apply_call(&call, on_chunk);
            }
            if let Some(reason) =
                choice.get("finish_reason").and_then(Value::as_str).filter(|r| !r.is_empty())
            {
                self.finish_reason = reason.to_string();
            }
        }
        Ok(true)
    }

    fn finish(&mut self, ended_cleanly: bool) -> Result<NormalizedResponse, ProviderError> {
        if !ended_cleanly && !self.done && self.finish_reason.is_empty() {
            return Err(ProviderError::Connection(
                "the stream ended before the response was complete".into(),
            ));
        }
        Ok(self.response())
    }

    fn parse_whole(
        &mut self,
        payload: &Value,
        on_chunk: ChunkFn<'_>,
    ) -> Result<NormalizedResponse, ProviderError> {
        if let Some(m) = payload.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            self.model = m.to_string();
        }
        self.usage = payload.get("usage").and_then(parse_usage);
        let Some(choice) = payload.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
            return Ok(self.response());
        };
        let message = choice.get("message").cloned().unwrap_or(Value::Null);
        let content = match message.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => {
                parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect()
            }
            _ => String::new(),
        };
        let thought = reasoning_text(&message);
        if !thought.is_empty() {
            on_chunk(StreamChunk::Reasoning(thought.clone()));
            self.reasoning = thought;
        }
        if !content.is_empty() {
            on_chunk(StreamChunk::Text(content.clone()));
            self.content = content;
        }
        for (index, call) in message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let function = call.get("function").cloned().unwrap_or(Value::Null);
            let name = function.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let provider_id = call.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let id = self.assign_id(&provider_id);
            self.calls.insert(
                index,
                Slot {
                    provider_id,
                    name,
                    arguments: arguments_text(function.get("arguments")),
                    extra: call.get("extra_content").cloned().filter(|e| !e.is_null()),
                    id: Some(id),
                },
            );
        }
        self.finish_reason = choice.get("finish_reason").and_then(Value::as_str).unwrap_or("").to_string();
        Ok(self.response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn feed_all(acc: &mut ChatAccumulator, chunks: &[Value]) -> Vec<StreamChunk> {
        let seen = Mutex::new(Vec::new());
        let f = |c: StreamChunk| seen.lock().unwrap().push(c);
        for c in chunks {
            assert!(acc.feed("message", &c.to_string(), &f).unwrap());
        }
        assert!(!acc.feed("message", "[DONE]", &f).unwrap());
        seen.into_inner().unwrap()
    }

    #[test]
    fn stream_assembles_text_reasoning_and_fragmented_tool_calls() {
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        let chunks = vec![
            json!({"model": "model-x", "choices": [{"delta": {"role": "assistant", "reasoning": "let me "}}]}),
            json!({"choices": [{"delta": {"reasoning_content": "think"}}]}),
            json!({"choices": [{"delta": {"content": "Sure"}}]}),
            json!({"choices": [{"delta": {"content": ", listing."}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_a", "function": {"name": "terminal", "arguments": "{\"comm"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "and\": \"ls\"}"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "call_b", "function": {"name": "read_file", "arguments": "{}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 4, "prompt_tokens_details": {"cached_tokens": 5}}}),
        ];
        let seen = feed_all(&mut acc, &chunks);
        let r = acc.finish(true).unwrap();
        assert_eq!(
            seen,
            vec![
                StreamChunk::Reasoning("let me ".into()),
                StreamChunk::Reasoning("think".into()),
                StreamChunk::Text("Sure".into()),
                StreamChunk::Text(", listing.".into()),
                StreamChunk::ToolCallStart { index: 0, id: "call_a".into(), name: "terminal".into() },
                StreamChunk::ToolCallStart { index: 1, id: "call_b".into(), name: "read_file".into() },
            ]
        );
        assert_eq!(r.content.as_deref(), Some("Sure, listing."));
        assert_eq!(r.reasoning.as_deref(), Some("let me think"));
        assert_eq!(r.model, "model-x");
        let calls: Vec<(&str, &str, &str)> =
            r.tool_calls.iter().map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str())).collect();
        assert_eq!(
            calls,
            vec![("call_a", "terminal", "{\"command\": \"ls\"}"), ("call_b", "read_file", "{}")]
        );
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        let u = r.usage.unwrap();
        assert_eq!((u.input_tokens, u.cache_read_tokens, u.prompt_tokens()), (4, 5, 9));
    }

    #[test]
    fn missing_and_reused_ids_become_unique() {
        // A provider that numbers calls per response: `call_0` was used by an earlier turn.
        let taken: HashSet<String> = ["call_0".to_string()].into();
        let mut acc = ChatAccumulator::new("m", taken);
        feed_all(
            &mut acc,
            &[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_0", "function": {"name": "a", "arguments": "{}"}}]}}]}),
                json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "function": {"name": "b"}}]}}]}),
                json!({"choices": [{"delta": {"tool_calls": [{"index": 2, "id": "", "function": {"name": "c"}}]}}], "finish_reason": "tool_calls"}),
            ],
        );
        let r = acc.finish(true).unwrap();
        let ids: HashSet<&str> = r.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(!ids.contains("call_0"));
        assert!(ids.iter().all(|i| i.starts_with("call_")));
    }

    #[test]
    fn calls_without_an_index_are_kept_apart() {
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        feed_all(
            &mut acc,
            &[json!({"choices": [{"delta": {"tool_calls": [
                {"id": "g1", "function": {"name": "a", "arguments": "{\"x\": 1}"}, "extra_content": {"google": {"thought_signature": "s1"}}},
                {"id": "g2", "function": {"name": "b", "arguments": "{}"}}
            ]}, "finish_reason": "stop"}]})],
        );
        let r = acc.finish(true).unwrap();
        assert_eq!(r.tool_calls.len(), 2);
        assert_eq!(r.tool_calls[0].arguments, "{\"x\": 1}");
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        assert_eq!(r.provider_data.unwrap()[TOOL_EXTRA_KEY]["g1"]["google"]["thought_signature"], "s1");
    }

    #[test]
    fn a_call_cut_off_by_the_output_limit_is_marked() {
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        feed_all(
            &mut acc,
            &[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "write_file", "arguments": "{\"content\": \"aaa"}}]}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "length"}]}),
            ],
        );
        let r = acc.finish(true).unwrap();
        assert!(r.tool_calls[0].cut_off);
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        let mut plain = ChatAccumulator::new("m", HashSet::new());
        feed_all(
            &mut plain,
            &[json!({"choices": [{"delta": {"content": "abc"}, "finish_reason": "length"}]})],
        );
        assert_eq!(plain.finish(true).unwrap().finish_reason, FinishReason::Length);
    }

    #[test]
    fn junk_lines_errors_and_premature_ends() {
        let f = |_: StreamChunk| {};
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        assert!(acc.feed("message", "not json", &f).unwrap());
        assert!(acc.finish(true).unwrap().content.is_none());

        let mut acc = ChatAccumulator::new("m", HashSet::new());
        let err = acc
            .feed(
                "message",
                &json!({"error": {"message": "Rate limit exceeded", "code": 429}}).to_string(),
                &f,
            )
            .unwrap_err();
        assert!(matches!(err, ProviderError::Http { status: 429, retryable: true, .. }));

        let mut acc = ChatAccumulator::new("m", HashSet::new());
        acc.feed("message", &json!({"choices": [{"delta": {"content": "half"}}]}).to_string(), &f).unwrap();
        assert!(matches!(acc.finish(false), Err(ProviderError::Connection(_))));
    }

    #[test]
    fn a_lone_surrogate_is_repaired_before_any_callback() {
        let seen = Mutex::new(Vec::new());
        let f = |c: StreamChunk| seen.lock().unwrap().push(c);
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        acc.feed("message", r#"{"choices": [{"delta": {"content": "hi \ud83d there"}}]}"#, &f).unwrap();
        acc.feed("message", r#"{"choices": [{"delta": {"content": " 😀"}}]}"#, &f).unwrap();
        let r = acc.finish(true).unwrap();
        assert_eq!(r.content.as_deref(), Some("hi \u{fffd} there \u{1F600}"));
        assert_eq!(seen.lock().unwrap()[0], StreamChunk::Text("hi \u{fffd} there".into()));
    }

    #[test]
    fn whole_response_is_normalised() {
        let f = |_: StreamChunk| {};
        let mut acc = ChatAccumulator::new("m", HashSet::new());
        let r = acc
            .parse_whole(
                &json!({"model": "model-x", "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "reasoning_content": "hmm",
                    "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "terminal", "arguments": "{\"command\": \"ls\"}"}}]}}],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 60}, "completion_tokens_details": {"reasoning_tokens": 5}}}),
                &f,
            )
            .unwrap();
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        assert_eq!(r.tool_calls[0].id, "call_1");
        assert_eq!(r.reasoning.as_deref(), Some("hmm"));
        let u = r.usage.unwrap();
        assert_eq!((u.input_tokens, u.cache_read_tokens, u.reasoning_tokens), (40, 60, 5));
    }

    #[test]
    fn wire_messages_move_cache_markers_and_drop_internal_keys() {
        let marker = json!({"type": "ephemeral"});
        let wired = wire_messages(
            vec![
                json!({"role": "user", "content": "hi", "cache_control": marker}),
                json!({"role": "tool", "tool_call_id": "c", "content": "result", "cache_control": marker}),
                json!({"role": "assistant", "content": null, "provider_data": {"x": 1}}),
            ],
            false,
        );
        assert_eq!(wired[0]["content"], json!([{"type": "text", "text": "hi", "cache_control": marker}]));
        assert_eq!(wired[1]["content"], json!([{"type": "text", "text": "result", "cache_control": marker}]));
        assert!(wired.iter().all(|m| m.get("cache_control").is_none() && m.get("provider_data").is_none()));
        assert_eq!(wired[2]["content"], "");
    }

    #[test]
    fn azure_urls() {
        assert_eq!(
            azure_url("https://res.openai.azure.com", "gpt 4").unwrap(),
            "https://res.openai.azure.com/openai/deployments/gpt%204/chat/completions?api-version=2024-10-21"
        );
        assert!(azure_url("https://res.openai.azure.com/x", "d").is_err());
        assert!(
            azure_url("https://res.openai.azure.com/?api-version=2025-01-01", "d")
                .unwrap()
                .ends_with("api-version=2025-01-01")
        );
    }
}
