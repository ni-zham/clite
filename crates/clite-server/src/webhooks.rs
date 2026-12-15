//! Configured, HMAC-signed inbound webhooks (port of `server/webhooks.py`), on only with
//! `server.webhooks_enabled: true`.
//!
//! `webhooks.<name>` in the config turns one on; its secret is `CLITE_WEBHOOK_<NAME>_SECRET`
//! in the home's `.env`. A delivery must carry `X-Clite-Signature: sha256=<hex HMAC of the
//! body>`. Its payload reaches the agent fenced as untrusted data, after the configured prompt.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use clite_core::EventSink;

use crate::app::AppState;
use crate::tokens::same_secret;

pub fn webhook_secret_name(name: &str) -> String {
    let upper: String =
        name.to_uppercase().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
    format!("CLITE_WEBHOOK_{upper}_SECRET")
}

/// `sha256=<hex>` of `body` under `secret`.
pub fn signature(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    format!("sha256={}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, axum::Json(json!({"error": "not found"}))).into_response()
}

/// Telegram and WhatsApp deliver to their own routes, for the messaging gateway's adapters.
pub async fn platform_not_here() -> Response {
    not_found()
}

/// A Telegram update pushed to `/api/webhooks/telegram`. It reaches the gateway running in this
/// process (`clite-rust serve --gateway`), whose adapter checks Telegram's secret header; with
/// no gateway here the route does not exist.
pub async fn telegram(headers: HeaderMap, raw: Bytes) -> Response {
    let Some(gateway) = clite_core::messaging::active() else {
        return not_found();
    };
    let secret = headers
        .get("x-telegram-bot-api-secret-token")
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let (status, ok) = gateway.webhook("telegram", &raw, secret.as_deref()).await;
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, axum::Json(json!({"ok": ok}))).into_response()
}

pub async fn receive(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let config = state.hub.factory.config();
    let spec = config.get_json(&format!("webhooks.{name}")).filter(|v| v.is_object());
    let enabled = spec.as_ref().is_some_and(|s| s.get("enabled").and_then(Value::as_bool).unwrap_or(true));
    let secret = state.paths.secret(&webhook_secret_name(&name)).unwrap_or_default();
    let (Some(spec), true, false) = (spec, enabled, secret.is_empty()) else {
        return not_found();
    };
    let presented =
        headers.get("x-clite-signature").map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    if !same_secret(presented.as_deref().unwrap_or(""), &signature(&secret, &raw)) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "invalid signature"}))).into_response();
    }
    let payload: Value = serde_json::from_slice(&raw)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
    let prompt = spec
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or("Process this webhook payload.");
    let untrusted = serde_json::to_string(&payload).unwrap_or_default();
    let quoted = serde_json::to_string(&name).unwrap_or_default();
    let message = format!(
        "{prompt}\n\n<untrusted_webhook_payload name={quoted}>\n{untrusted}\n</untrusted_webhook_payload>"
    );
    let deliver = spec.get("deliver").and_then(Value::as_str).unwrap_or("").to_string();
    tokio::spawn(async move {
        match crate::openai::run_prompt(&state, message, None, None, EventSink::none()).await {
            Ok(report) => {
                if !deliver.is_empty() {
                    // Sending the answer on needs the messaging gateway, which comes later.
                    tracing::info!(
                        "webhook {name}: answered ({} chars); delivery to {deliver} waits for the gateway",
                        report.final_text.len()
                    );
                }
            }
            Err(e) => tracing::warn!("webhook {name} failed: {e:#}"),
        }
    });
    (StatusCode::ACCEPTED, axum::Json(json!({"ok": true}))).into_response()
}
