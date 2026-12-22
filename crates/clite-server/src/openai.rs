//! The OpenAI-compatible chat completions API (port of `server/openai_api.py`), on only with
//! `server.openai_api_enabled: true` and behind the same token as the rest of `/api`.
//!
//! Each request runs one agent turn ([`crate::calls`]). `X-Clite-Session-Id` or the body's
//! `user` keeps a conversation going across requests, one after the other; without either every
//! request starts a fresh session. A client that hangs up stops its turn.
//! A client's system message is treated as client-supplied context, never as this agent's
//! system prompt. Nobody is there to answer an approval, so commands that need one are denied.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use clite_agent::TurnReport;
use clite_core::events::with_events;
use clite_core::{AgentEvent, EventSink};

use crate::app::AppState;
use crate::calls::Call;

fn error(message: &str, status: StatusCode) -> Response {
    (status, axum::Json(json!({"error": {"message": message, "type": "invalid_request_error"}})))
        .into_response()
}

/// The text of an OpenAI message's content: a string, or the text parts of an array.
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o.get("text").and_then(Value::as_str).map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The prompt for the turn: the user messages, with any system message fenced as context.
pub fn prompt_of(messages: Option<&Value>) -> Result<String, String> {
    let Some(messages) = messages.and_then(Value::as_array).filter(|m| !m.is_empty()) else {
        return Err("messages must be a non-empty array".into());
    };
    let mut parts = Vec::new();
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "system" | "user" | "assistant") {
            return Err("each message must have a system, user, or assistant role".into());
        }
        let text = content_text(message.get("content").unwrap_or(&Value::Null));
        match role {
            "system" => parts.push(format!("[Client-supplied context]\n{text}\n[/Client-supplied context]")),
            "user" => parts.push(text),
            _ => {}
        }
    }
    if parts.is_empty() {
        return Err("messages must contain user content".into());
    }
    Ok(parts.join("\n\n"))
}

fn session_key(headers: &HeaderMap, body: &Value) -> Option<String> {
    let from_header = headers.get("x-clite-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let value = from_header.or_else(|| body.get("user").and_then(Value::as_str).map(str::to_string))?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(format!("api-{}", value.chars().take(160).collect::<String>()))
}

fn default_model(state: &AppState) -> String {
    state.hub.factory.config().get_str("model.default")
}

pub async fn models(State(state): State<Arc<AppState>>) -> Response {
    axum::Json(json!({"object": "list", "data": [{"id": default_model(&state), "object": "model", "owned_by": "clite"}]}))
        .into_response()
}

fn chunk(id: &str, created: i64, model: &str, delta: Value, finish: Option<&str>) -> Bytes {
    let body = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    Bytes::from(format!("data: {body}\n\n"))
}

pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let body: Value = match serde_json::from_slice(&raw) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => return error("request body must be an object", StatusCode::BAD_REQUEST),
        Err(e) => return error(&format!("invalid JSON: {e}"), StatusCode::BAD_REQUEST),
    };
    let prompt = match prompt_of(body.get("messages")) {
        Ok(p) => p,
        Err(e) => return error(&e, StatusCode::BAD_REQUEST),
    };
    let asked = body.get("model").and_then(Value::as_str).unwrap_or("").to_string();
    let model = if asked.is_empty() { default_model(&state) } else { asked.clone() };
    let key = session_key(&headers, &body);
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4().simple());
    let created = chrono::Utc::now().timestamp();
    let call = Call { prompt, model: (!asked.is_empty()).then_some(asked), conversation: key };

    if !body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        // A client that goes away drops this, which stops the turn.
        return match answer(state.calls.start(&state, call, EventSink::none()).finish().await) {
            Some(text) => axum::Json(json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            }))
            .into_response(),
            None => server_error(),
        };
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let (sink, mut events) = EventSink::channel();
    let running = state.calls.start(&state, call, sink);
    tokio::spawn(async move {
        let say = |bytes| {
            let _ = tx.send(bytes);
        };
        say(chunk(&id, created, &model, json!({"role": "assistant"}), None));
        let hand_on = |event| {
            if let AgentEvent::Delta { text } = event {
                say(chunk(&id, created, &model, json!({"content": text}), None));
            }
        };
        let outcome = tokio::select! {
            outcome = with_events(running.finish(), &mut events, hand_on) => outcome,
            // The client went away; the turn stops as it is dropped here.
            _ = tx.closed() => return,
        };
        match answer(outcome) {
            Some(_) => say(chunk(&id, created, &model, json!({}), Some("stop"))),
            None => say(Bytes::from(format!("data: {}\n\n", failure()))),
        }
        say(Bytes::from_static(b"data: [DONE]\n\n"));
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|bytes| (Ok::<Bytes, std::io::Error>(bytes), rx))
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream"), (header::CACHE_CONTROL, "no-cache")],
        Body::from_stream(stream),
    )
        .into_response()
}

/// The answer of a turn that ended well. Why another did not stays in the log: it may name a
/// provider or a key.
fn answer(outcome: anyhow::Result<TurnReport>) -> Option<String> {
    let why = match outcome {
        Ok(TurnReport { error: Some(error), .. }) => error,
        Ok(report) if report.interrupted => "it was stopped".into(),
        Ok(report) => return Some(report.final_text),
        Err(e) => format!("{e:#}"),
    };
    tracing::warn!("completion failed: {why}");
    None
}

fn failure() -> Value {
    json!({"error": {"message": "The agent could not complete the request.", "type": "server_error"}})
}

fn server_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(failure())).into_response()
}
