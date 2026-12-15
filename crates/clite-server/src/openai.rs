//! The OpenAI-compatible chat completions API (port of `server/openai_api.py`), on only with
//! `server.openai_api_enabled: true` and behind the same token as the rest of `/api`.
//!
//! Each request runs one agent turn. `X-Clite-Session-Id` or the body's `user` keeps a
//! conversation going across requests; without either every request starts a fresh session.
//! A client's system message is treated as client-supplied context, never as this agent's
//! system prompt. Nobody is there to answer an approval, so commands that need one are denied.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use clite_agent::agent::TurnReport;
use clite_core::approval::DenyAll;
use clite_core::{AgentEvent, EventSink};
use clite_rpc::hub::SessionSpec;
use clite_state::SessionDb;

use crate::app::AppState;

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

/// Run one turn for the API, continuing the conversation `key` names when there is one.
pub async fn run_prompt(
    state: &AppState,
    prompt: String,
    model: Option<String>,
    key: Option<String>,
    events: EventSink,
) -> anyhow::Result<TurnReport> {
    let db = SessionDb::open(&state.paths.state_db()).ok();
    let meta_key = key.as_ref().map(|k| format!("api_session:{k}"));
    let resume = match (&db, &meta_key) {
        (Some(db), Some(meta)) => {
            db.get_meta(meta).ok().flatten().filter(|id| db.session_exists(id).unwrap_or(false))
        }
        _ => None,
    };
    let spec = SessionSpec { platform: "api".into(), model, resume, ..SessionSpec::default() };
    let runtime = state.hub.factory.create(&spec, Arc::new(DenyAll)).await?;
    if let (Some(db), Some(meta)) = (&db, &meta_key) {
        let _ = db.set_meta(meta, &runtime.session_id());
    }
    runtime.run_turn_report(prompt, events).await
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
    let chosen = (!asked.is_empty()).then_some(asked);

    if !body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        return match run_prompt(&state, prompt, chosen, key, EventSink::none()).await {
            Ok(report) if report.error.is_none() => axum::Json(json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": report.final_text}, "finish_reason": "stop"}],
            }))
            .into_response(),
            Ok(report) => {
                tracing::warn!("completion failed: {}", report.error.unwrap_or_default());
                server_error()
            }
            Err(e) => {
                // The details stay in the log: they may name a provider or a key.
                tracing::warn!("completion failed: {e:#}");
                server_error()
            }
        };
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let first = chunk(&id, created, &model, json!({"role": "assistant"}), None);
    let _ = tx.send(first);
    tokio::spawn(async move {
        let (sink, mut events) = EventSink::channel();
        let forward = {
            let (tx, id, model) = (tx.clone(), id.clone(), model.clone());
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    if let AgentEvent::Delta { text } = event {
                        let _ = tx.send(chunk(&id, created, &model, json!({"content": text}), None));
                    }
                }
            })
        };
        let outcome = run_prompt(&state, prompt, chosen, key, sink).await;
        let _ = forward.await;
        let failed = match outcome {
            Ok(report) => report.error.is_some(),
            Err(e) => {
                tracing::warn!("streamed completion failed: {e:#}");
                true
            }
        };
        if failed {
            let error = json!({"error": {"message": "The agent could not complete the request.", "type": "server_error"}});
            let _ = tx.send(Bytes::from(format!("data: {error}\n\n")));
        } else {
            let _ = tx.send(chunk(&id, created, &model, json!({}), Some("stop")));
        }
        let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n"));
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

fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(json!({"error": {"message": "The agent could not complete the request.", "type": "server_error"}})),
    )
        .into_response()
}
