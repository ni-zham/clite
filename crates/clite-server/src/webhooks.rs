//! Configured, HMAC-signed inbound webhooks (port of `server/webhooks.py`), on only with
//! `server.webhooks_enabled: true`.
//!
//! `webhooks.<name>` in the config turns one on; its secret is `CLITE_WEBHOOK_<NAME>_SECRET`
//! in the home's `.env`. A delivery must carry `X-Clite-Signature: sha256=<hex HMAC of the
//! body>`. Its payload reaches the agent fenced as untrusted data, after the configured prompt.
//! `webhooks.<name>.deliver` sends the answer on to a chat (`telegram`, `telegram:<chat id>`),
//! through the gateway running beside the server.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use clite_core::EventSink;

use crate::app::AppState;
use crate::calls::Call;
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

/// Meta's subscription check on `/api/webhooks/whatsapp` (a `GET` with `hub.mode`,
/// `hub.verify_token` and `hub.challenge`): the challenge comes back as plain text only when the
/// gateway's WhatsApp adapter holds that verify token.
pub async fn whatsapp_verify(Query(query): Query<HashMap<String, String>>) -> Response {
    let Some(gateway) = clite_core::messaging::active() else {
        return not_found();
    };
    match gateway.webhook_verify("whatsapp", &query).await {
        (200, challenge) => (StatusCode::OK, challenge).into_response(),
        (404, _) => not_found(),
        (status, _) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
            (status, axum::Json(json!({"error": "forbidden"}))).into_response()
        }
    }
}

/// A WhatsApp delivery pushed to `/api/webhooks/whatsapp`. Like Telegram's, it reaches the
/// gateway running in this process, whose adapter checks `X-Hub-Signature-256` (an HMAC of the
/// body under the app secret) before it reads anything.
pub async fn whatsapp(headers: HeaderMap, raw: Bytes) -> Response {
    let Some(gateway) = clite_core::messaging::active() else {
        return not_found();
    };
    let signature =
        headers.get("x-hub-signature-256").map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let (status, ok) = gateway.webhook("whatsapp", &raw, signature.as_deref()).await;
    if status == 404 {
        return not_found();
    }
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED);
    (status, axum::Json(json!({"ok": ok}))).into_response()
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
    let deliver = spec.get("deliver").and_then(Value::as_str).unwrap_or("").trim().to_string();
    tokio::spawn(async move {
        // The deliveries of one webhook are worked on in order.
        let _turn = state.calls.queue(&format!("webhook:{name}")).await;
        let call = Call { prompt: message, ..Call::default() };
        let report = match state.calls.start(&state, call, EventSink::none()).finish().await {
            Ok(report) => report,
            Err(e) => return tracing::warn!("webhook {name} failed: {e:#}"),
        };
        if let Some(error) = &report.error {
            tracing::warn!("webhook {name} failed: {error}");
        }
        if !deliver.is_empty() && !report.final_text.trim().is_empty() {
            let sent = match clite_core::messaging::active() {
                Some(gateway) => gateway.deliver_job(&deliver, None, &name, &report.final_text).await,
                None => Err("no gateway is running in this process (serve --gateway)".into()),
            };
            if let Err(e) = sent {
                tracing::warn!("webhook {name}: the answer did not reach {deliver}: {e}");
            }
        }
    });
    (StatusCode::ACCEPTED, axum::Json(json!({"ok": true}))).into_response()
}
