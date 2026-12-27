//! OpenAI's Responses API (mirrors `transports/responses.py`).
//!
//! Requests are stateless (`store: false`): the whole conversation goes in `input` every time.
//! A finished response keeps its complete `output` items (reasoning with its encrypted content,
//! messages, function calls) in `provider_data`, and the next request replays them verbatim,
//! so their ids and order are never rebuilt. A response the output limit cut short keeps
//! nothing to replay and runs none of its function calls.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use clite_core::{
    ChatRequest, ChunkFn, FinishReason, NormalizedResponse, ProviderError, StreamChunk, ToolCall, Usage,
};

use crate::endpoint::Endpoint;
use crate::errors::{http_error, parse_json};
use crate::http::{Accumulator, HttpRequest};
use crate::wire::internal_messages;

/// Where a response's output items are kept for replay.
pub const REPLAY_KEY: &str = "responses_output";

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(_) => true,
    }
}

/// Chat-style content as Responses content: `input_text`/`output_text`, `input_image`.
fn convert_content(content: &Value, role: &str) -> Value {
    let Value::Array(parts) = content else { return content.clone() };
    let mut out = Vec::new();
    for part in parts {
        let part = match part {
            Value::String(s) => json!({"type": "text", "text": s}),
            Value::Object(_) => part.clone(),
            _ => continue,
        };
        match part["type"].as_str().unwrap_or("") {
            "text" => {
                let text = part["text"].as_str().unwrap_or("");
                if role == "assistant" {
                    out.push(json!({"type": "output_text", "text": text, "annotations": []}));
                } else {
                    out.push(json!({"type": "input_text", "text": text}));
                }
            }
            "image_url" => {
                let image = &part["image_url"];
                let mut item = Map::new();
                item.insert("type".into(), json!("input_image"));
                item.insert("image_url".into(), json!(image["url"].as_str().unwrap_or("")));
                if let Some(detail) = image.get("detail").filter(|d| truthy(d)) {
                    item.insert("detail".into(), detail.clone());
                }
                out.push(Value::Object(item));
            }
            _ => {
                // Cache markers are another protocol's metadata, not Responses content fields.
                let Value::Object(mut map) = part else { continue };
                map.remove("cache_control");
                out.push(Value::Object(map));
            }
        }
    }
    Value::Array(out)
}

/// Internal (chat-shaped) messages as append-only input items. An assistant message that
/// carries a replay snapshot is replaced by that snapshot, untouched.
pub fn convert_messages(messages: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("");
        if role == "assistant"
            && let Some(Value::Array(items)) = message.get("provider_data").and_then(|d| d.get(REPLAY_KEY))
            && !items.is_empty()
        {
            out.extend(items.iter().cloned());
            continue;
        }
        if role == "tool" {
            // A result with pictures is a list of `input_text` and `input_image` items; empty
            // text items are left out, and a list with nothing left is empty text.
            let output = match message.get("content") {
                Some(Value::Array(parts)) if !parts.is_empty() => {
                    match convert_content(&json!(parts), "user") {
                        Value::Array(items) => {
                            let items: Vec<Value> = items
                                .into_iter()
                                .filter(|i| !(i["type"] == "input_text" && i["text"] == ""))
                                .collect();
                            if items.is_empty() { json!("") } else { Value::Array(items) }
                        }
                        other => other,
                    }
                }
                Some(Value::String(s)) => json!(s),
                _ => json!(""),
            };
            out.push(json!({
                "type": "function_call_output",
                "call_id": message.get("tool_call_id").cloned().unwrap_or(Value::Null),
                "output": output,
            }));
            continue;
        }
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        let calls = message.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
        if !content.is_null() && (truthy(&content) || calls.is_empty()) {
            out.push(json!({"role": role, "content": convert_content(&content, role)}));
        }
        for call in calls {
            let function = &call["function"];
            let arguments = function["arguments"].as_str().filter(|a| !a.is_empty()).unwrap_or("{}");
            out.push(json!({
                "type": "function_call",
                "call_id": call["id"],
                "name": function["name"],
                "arguments": arguments,
            }));
        }
    }
    out
}

/// The request for one call.
pub fn build_request(
    ep: &Endpoint,
    request: &ChatRequest,
    stream: bool,
) -> Result<HttpRequest, ProviderError> {
    let model = request.model.as_str();
    let profile = &ep.profile;
    let messages = internal_messages(&request.messages);
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(convert_messages(&messages)));
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(stream));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    if !request.tools.is_empty() {
        // Responses defaults to strict schemas, unlike the internal chat-style tools: optional
        // parameters stay optional.
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "strict": false, "name": t.name, "description": t.description,
                       "parameters": t.parameters})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    let params = &request.params;
    if let Some(max) = params.max_tokens.or(ep.config_max_tokens).or_else(|| profile.max_tokens(model)) {
        body.insert("max_output_tokens".into(), json!(max));
    }
    if let Some(t) = profile.resolve_temperature(model, params.temperature) {
        body.insert("temperature".into(), json!(t));
    }
    body.extend(profile.extra_body(
        model,
        &params.reasoning_effort,
        params.show_reasoning,
        ep.progress_updates,
    ));
    if let Some(effort) = body.remove("reasoning_effort") {
        reasoning_field(&mut body).insert("effort".into(), effort);
    }
    if params.show_reasoning {
        reasoning_field(&mut body).insert("summary".into(), json!("auto"));
    }
    body.extend(params.extra_body.clone());
    let mut headers = profile.headers(&ep.api_key);
    headers.push(("Accept".into(), if stream { "text/event-stream" } else { "application/json" }.into()));
    Ok(HttpRequest {
        url: format!("{}/responses", ep.base_url.trim_end_matches('/')),
        headers,
        body: Value::Object(body),
    })
}

fn reasoning_field(body: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let slot = body.entry("reasoning").or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("an object")
}

pub fn parse_usage(raw: &Value) -> Option<Usage> {
    let raw = raw.as_object()?;
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let cached = n(raw.get("input_tokens_details").and_then(|d| d.get("cached_tokens")));
    Some(Usage {
        input_tokens: n(raw.get("input_tokens")).saturating_sub(cached),
        output_tokens: n(raw.get("output_tokens")),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        reasoning_tokens: n(raw.get("output_tokens_details").and_then(|d| d.get("reasoning_tokens"))),
    })
}

fn failure(error: &Value) -> ProviderError {
    http_error(400, &json!({"error": error}).to_string(), None)
}

/// A whole response document, normalised, with an independent replay snapshot.
pub fn parse_response(payload: &Value) -> Result<NormalizedResponse, ProviderError> {
    let error = payload.get("error").filter(|e| truthy(e));
    if error.is_some() || payload["status"] == "failed" {
        let error = error.cloned().unwrap_or_else(
            || json!({"code": "server_error", "message": "Response failed; retry the request."}),
        );
        return Err(failure(&error));
    }
    let output = payload["output"].as_array().cloned().unwrap_or_default();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut refused = false;
    for item in &output {
        match item["type"].as_str().unwrap_or("") {
            "message" => {
                for part in item["content"].as_array().map(Vec::as_slice).unwrap_or_default() {
                    match part["type"].as_str().unwrap_or("") {
                        "output_text" => text.push_str(part["text"].as_str().unwrap_or("")),
                        "refusal" => {
                            text.push_str(part["refusal"].as_str().unwrap_or(""));
                            refused = true;
                        }
                        _ => {}
                    }
                }
            }
            "reasoning" => {
                for part in item["summary"].as_array().map(Vec::as_slice).unwrap_or_default() {
                    reasoning.push_str(part["text"].as_str().unwrap_or(""));
                }
            }
            "function_call" => calls.push(ToolCall {
                id: item["call_id"].as_str().unwrap_or("").to_string(),
                name: item["name"].as_str().unwrap_or("").to_string(),
                arguments: item["arguments"].as_str().filter(|a| !a.is_empty()).unwrap_or("{}").to_string(),
                cut_off: false,
            }),
            _ => {}
        }
    }
    let mut finish_reason = if calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls };
    let incomplete = payload["status"] == "incomplete";
    if incomplete || refused {
        let detail = payload.pointer("/incomplete_details/reason").and_then(Value::as_str).unwrap_or("");
        finish_reason = if refused || detail == "content_filter" {
            FinishReason::ContentFilter
        } else {
            FinishReason::Length
        };
        calls.clear(); // never run a function whose arguments may have been cut short
    }
    Ok(NormalizedResponse {
        content: Some(text).filter(|t| !t.is_empty()),
        reasoning: Some(reasoning).filter(|t| !t.is_empty()),
        tool_calls: calls,
        finish_reason,
        usage: payload.get("usage").and_then(parse_usage),
        model: payload["model"].as_str().unwrap_or("").to_string(),
        refusal: String::new(),
        provider_data: (!output.is_empty() && !incomplete).then(|| json!({REPLAY_KEY: output})),
    })
}

/// Fed server-sent events one at a time.
pub struct ResponsesAccumulator {
    items: BTreeMap<usize, Value>,
    response: Map<String, Value>,
    completed: bool,
    calls_started: usize,
    model: String,
}

impl ResponsesAccumulator {
    pub fn new(model: &str) -> Self {
        ResponsesAccumulator {
            items: BTreeMap::new(),
            response: Map::new(),
            completed: false,
            calls_started: 0,
            model: model.to_string(),
        }
    }

    fn merge(&mut self, update: &Value) {
        if let Value::Object(map) = update {
            for (k, v) in map {
                self.response.insert(k.clone(), v.clone());
            }
        }
    }

    fn item(&mut self, payload: &Value) -> Option<&mut Value> {
        let index = payload["output_index"].as_u64()? as usize;
        self.items.get_mut(&index)
    }

    fn normalise(&self, payload: &Value) -> Result<NormalizedResponse, ProviderError> {
        let mut r = parse_response(payload)?;
        if r.model.is_empty() {
            r.model = self.model.clone();
        }
        Ok(r)
    }
}

impl Accumulator for ResponsesAccumulator {
    fn feed(&mut self, event: &str, data: &str, on_chunk: ChunkFn<'_>) -> Result<bool, ProviderError> {
        let Some(payload) = parse_json(data) else { return Ok(true) };
        if !payload.is_object() {
            return Ok(true);
        }
        let kind = payload["type"].as_str().filter(|k| !k.is_empty()).unwrap_or(event).to_string();
        match kind.as_str() {
            "response.created" | "response.in_progress" => {
                let update = payload["response"].clone();
                self.merge(&update);
            }
            "response.output_item.added" | "response.output_item.done" => {
                let Some(index) = payload["output_index"].as_u64() else { return Ok(true) };
                let item = payload["item"].clone();
                if kind == "response.output_item.added" && item["type"] == "function_call" {
                    on_chunk(StreamChunk::ToolCallStart {
                        index: self.calls_started,
                        id: item["call_id"].as_str().unwrap_or("").to_string(),
                        name: item["name"].as_str().unwrap_or("").to_string(),
                    });
                    self.calls_started += 1;
                }
                self.items.insert(index as usize, item);
            }
            "response.function_call_arguments.delta" => {
                let delta = payload["delta"].as_str().unwrap_or("").to_string();
                if let Some(item) = self.item(&payload) {
                    let current = item["arguments"].as_str().unwrap_or("").to_string();
                    item["arguments"] = json!(current + &delta);
                }
            }
            "response.function_call_arguments.done" => {
                let arguments = payload["arguments"].clone();
                if let Some(item) = self.item(&payload) {
                    item["arguments"] = arguments;
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(text) = payload["delta"].as_str().filter(|t| !t.is_empty()) {
                    on_chunk(StreamChunk::Text(text.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(text) = payload["delta"].as_str().filter(|t| !t.is_empty()) {
                    on_chunk(StreamChunk::Reasoning(text.to_string()));
                }
            }
            "response.failed" | "error" => {
                let failed = payload.get("response").filter(|r| r.is_object()).unwrap_or(&payload);
                let error = failed.get("error").filter(|e| truthy(e)).unwrap_or(failed);
                return Err(failure(error));
            }
            "response.completed" | "response.incomplete" => {
                self.completed = true;
                let last = payload["response"].clone();
                self.merge(&last);
                if last.get("output").is_none() {
                    let output: Vec<Value> = self.items.values().cloned().collect();
                    self.response.insert("output".into(), Value::Array(output));
                }
                return Ok(false);
            }
            _ => {}
        }
        Ok(true)
    }

    fn finish(&mut self, _ended_cleanly: bool) -> Result<NormalizedResponse, ProviderError> {
        if !self.completed {
            return Err(http_error(
                502,
                &json!({"error": {"message": "Responses stream ended before a terminal event; retry the request."}})
                    .to_string(),
                None,
            ));
        }
        self.normalise(&Value::Object(self.response.clone()))
    }

    fn parse_whole(
        &mut self,
        payload: &Value,
        on_chunk: ChunkFn<'_>,
    ) -> Result<NormalizedResponse, ProviderError> {
        let r = self.normalise(payload)?;
        if let Some(reasoning) = &r.reasoning {
            on_chunk(StreamChunk::Reasoning(reasoning.clone()));
        }
        if let Some(text) = &r.content {
            on_chunk(StreamChunk::Text(text.clone()));
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use clite_core::{Config, Message, RequestParams, ToolSchema};

    use crate::registry::get_profile;

    fn feed_all(acc: &mut ResponsesAccumulator, events: &[Value]) -> Vec<StreamChunk> {
        let seen = Mutex::new(Vec::new());
        let f = |c: StreamChunk| seen.lock().unwrap().push(c);
        for e in events {
            let more = acc.feed("message", &e.to_string(), &f).unwrap();
            if !more {
                break;
            }
        }
        seen.into_inner().unwrap()
    }

    fn reasoning_item() -> Value {
        json!({"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Plan."}],
               "encrypted_content": "opaque-blob"})
    }

    #[test]
    fn stream_with_reasoning_text_and_a_function_call() {
        let mut acc = ResponsesAccumulator::new("gpt-5-codex");
        let call = json!({"type": "function_call", "id": "fc_1", "call_id": "call_abc", "name": "terminal", "arguments": ""});
        let seen = feed_all(
            &mut acc,
            &[
                json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-5-codex-2026", "status": "in_progress"}}),
                json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Plan."}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item()}),
                json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
                json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Listing"}),
                json!({"type": "response.output_text.delta", "output_index": 1, "delta": " files."}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "message", "id": "msg_1", "role": "assistant",
                       "content": [{"type": "output_text", "text": "Listing files.", "annotations": []}]}}),
                json!({"type": "response.output_item.added", "output_index": 2, "item": call}),
                json!({"type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{\"command\""}),
                json!({"type": "response.function_call_arguments.delta", "output_index": 2, "delta": ": \"ls\"}"}),
                json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
                       "usage": {"input_tokens": 120, "input_tokens_details": {"cached_tokens": 100}, "output_tokens": 30,
                                 "output_tokens_details": {"reasoning_tokens": 12}}}}),
            ],
        );
        assert_eq!(
            seen,
            vec![
                StreamChunk::Reasoning("Plan.".into()),
                StreamChunk::Text("Listing".into()),
                StreamChunk::Text(" files.".into()),
                StreamChunk::ToolCallStart { index: 0, id: "call_abc".into(), name: "terminal".into() },
            ]
        );
        let r = acc.finish(true).unwrap();
        assert_eq!(r.content.as_deref(), Some("Listing files."));
        assert_eq!(r.reasoning.as_deref(), Some("Plan."));
        assert_eq!(r.model, "gpt-5-codex-2026");
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        assert_eq!(r.tool_calls[0].id, "call_abc");
        assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"ls\"}");
        let u = r.usage.unwrap();
        assert_eq!(
            (u.input_tokens, u.cache_read_tokens, u.output_tokens, u.reasoning_tokens),
            (20, 100, 30, 12)
        );
        let replay = r.provider_data.unwrap()[REPLAY_KEY].as_array().unwrap().clone();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0]["encrypted_content"], "opaque-blob");
        assert_eq!(replay[2]["arguments"], "{\"command\": \"ls\"}");
    }

    #[test]
    fn incomplete_responses_run_nothing_and_keep_nothing() {
        let mut acc = ResponsesAccumulator::new("m");
        feed_all(
            &mut acc,
            &[
                json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "function_call", "call_id": "c1", "name": "write_file", "arguments": ""}}),
                json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"content\": \"aa"}),
                json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}}),
            ],
        );
        let r = acc.finish(true).unwrap();
        assert!(r.tool_calls.is_empty());
        assert_eq!(r.finish_reason, FinishReason::Length);
        assert!(r.provider_data.is_none());
    }

    #[test]
    fn refusals_failures_and_streams_without_an_end() {
        let r = parse_response(&json!({"status": "completed", "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "No."}]}]}))
            .unwrap();
        assert_eq!((r.content.as_deref(), r.finish_reason), (Some("No."), FinishReason::ContentFilter));

        let f = |_: StreamChunk| {};
        let mut acc = ResponsesAccumulator::new("m");
        let err = acc
            .feed(
                "message",
                &json!({"type": "response.failed", "response": {"status": "failed", "error": {"code": "rate_limit_exceeded", "message": "slow down"}}})
                    .to_string(),
                &f,
            )
            .unwrap_err();
        assert!(matches!(err, ProviderError::Http { retryable: true, .. }), "{err:?}");
        let err = parse_response(&json!({"status": "failed"})).unwrap_err();
        assert!(err.is_retryable(), "{err:?}");
        let err = parse_response(&json!({"error": {"code": "invalid_encrypted_content", "message": "bad"}}))
            .unwrap_err();
        assert!(!err.is_retryable());

        let mut acc = ResponsesAccumulator::new("m");
        acc.feed("message", &json!({"type": "response.output_text.delta", "delta": "half"}).to_string(), &f)
            .unwrap();
        assert!(acc.feed("message", "not json", &f).unwrap());
        let err = acc.finish(false).unwrap_err();
        assert!(matches!(err, ProviderError::Http { status: 502, retryable: true, .. }), "{err:?}");
    }

    #[test]
    fn messages_become_input_items_and_replays_stay_verbatim() {
        let replayed = json!([reasoning_item(), {"type": "function_call", "id": "fc_1", "call_id": "call_abc", "name": "terminal", "arguments": "{}"}]);
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": [{"type": "text", "text": "look", "cache_control": {"type": "ephemeral"}},
                                                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA", "detail": "low"}}]}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_abc", "function": {"name": "terminal", "arguments": "{}"}}],
                   "provider_data": {REPLAY_KEY: replayed}}),
            json!({"role": "tool", "tool_call_id": "call_abc", "content": "a.txt"}),
            json!({"role": "assistant", "content": "Done.", "tool_calls": [{"id": "call_x", "function": {"name": "read_file", "arguments": ""}}]}),
            json!({"role": "tool", "tool_call_id": "call_x", "content": null}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}),
        ];
        let items = convert_messages(&messages);
        assert_eq!(items[0], json!({"role": "system", "content": "sys"}));
        assert_eq!(
            items[1]["content"],
            json!([{"type": "input_text", "text": "look"}, {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "low"}])
        );
        assert_eq!(items[2], reasoning_item());
        assert_eq!(items[3]["call_id"], "call_abc");
        assert_eq!(
            items[4],
            json!({"type": "function_call_output", "call_id": "call_abc", "output": "a.txt"})
        );
        assert_eq!(items[5], json!({"role": "assistant", "content": "Done."}));
        assert_eq!(
            items[6],
            json!({"type": "function_call", "call_id": "call_x", "name": "read_file", "arguments": "{}"})
        );
        assert_eq!(items[7]["output"], "");
        assert_eq!(items[8]["content"], json!([{"type": "output_text", "text": "ok", "annotations": []}]));
        assert_eq!(items.len(), 9);
    }

    #[test]
    fn tool_results_with_pictures_become_text_and_image_items() {
        let picture = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUFB"}});
        let mut tool = Message::tool_result("call_1", "screenshot", "shot taken");
        tool.parts = Some(vec![json!({"type": "text", "text": "shot taken"}), picture.clone()]);
        let mut bare = Message::tool_result("call_2", "screenshot", "");
        bare.parts = Some(vec![json!({"type": "text", "text": ""}), picture]);
        let mut empty = Message::tool_result("call_3", "screenshot", "");
        empty.parts = Some(vec![json!({"type": "text", "text": ""})]);
        let items = convert_messages(&crate::wire::internal_messages(&[tool, bare, empty]));
        let image = json!({"type": "input_image", "image_url": "data:image/png;base64,QUFB"});
        assert_eq!(
            items[0],
            json!({"type": "function_call_output", "call_id": "call_1",
                   "output": [{"type": "input_text", "text": "shot taken"}, image.clone()]})
        );
        assert_eq!(items[1]["output"], json!([image]));
        assert_eq!(items[2]["output"], "");
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn request_shape() {
        let profile = get_profile("openai", &Config::default()).unwrap();
        let mut ep =
            Endpoint::new(profile, "gpt-5-codex", "https://api.openai.com/v1/", "fake-test-key-not-real");
        ep.api_mode = crate::registry::API_MODE_RESPONSES.into();
        let request = ChatRequest {
            model: "gpt-5-codex".into(),
            messages: vec![Message::system("sys"), Message::user("hi")],
            tools: vec![ToolSchema {
                name: "terminal".into(),
                description: "run".into(),
                parameters: json!({"type": "object"}),
            }],
            params: RequestParams {
                max_tokens: Some(500),
                reasoning_effort: "high".into(),
                show_reasoning: true,
                ..Default::default()
            },
        };
        let r = build_request(&ep, &request, true).unwrap();
        assert_eq!(r.url, "https://api.openai.com/v1/responses");
        assert_eq!(r.header("Authorization"), Some("Bearer fake-test-key-not-real"));
        let b = &r.body;
        assert_eq!(b["store"], false);
        assert_eq!(b["stream"], true);
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(b["max_output_tokens"], 500);
        assert_eq!(b["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert!(b.get("reasoning_effort").is_none());
        assert_eq!(
            b["tools"][0],
            json!({"type": "function", "strict": false, "name": "terminal", "description": "run", "parameters": {"type": "object"}})
        );
        assert_eq!(b["input"][1], json!({"role": "user", "content": "hi"}));
    }
}
