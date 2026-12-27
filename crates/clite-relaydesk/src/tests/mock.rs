//! A stand-in for the RelayDesk gateway's `/mcp` endpoint, as `v0.1.0-preview.3` answers:
//! protocol `2025-03-26`, JSON replies, a bearer agent token, one lease per PC, screenshots as
//! `image` blocks with a metadata text block, and the gateway's own error texts.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use crate::catalog::KNOWN;

pub const TOKEN: &str = "rd-agent-token-0123456789abcdef";
pub const VERSION: &str = "2025-03-26";
/// A 1x1 PNG.
pub const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

#[derive(Default)]
pub struct State {
    /// Every tools/call: (tool, arguments).
    pub calls: Vec<(String, Value)>,
    pub methods: Vec<String>,
    pub leases: BTreeMap<String, bool>,
    pub paused: Vec<String>,
    /// A tool from a newer RelayDesk, offered on top of the 16.
    pub extra_tool: Option<String>,
    frames: u32,
}

impl State {
    pub fn called(&self, tool: &str) -> Vec<Value> {
        self.calls.iter().filter(|(t, _)| t == tool).map(|(_, a)| a.clone()).collect()
    }
}

pub type Shared = Arc<Mutex<State>>;

/// Start a gateway on a free port; its base address (without `/mcp`).
pub async fn start(state: Shared) -> String {
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let state = state.clone();
            async move { handle(headers, body, state) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn handle(headers: HeaderMap, body: String, state: Shared) -> Response {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    if auth != format!("Bearer {TOKEN}") {
        return (StatusCode::UNAUTHORIZED, "unauthorized agent").into_response();
    }
    if let Some(v) = headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok())
        && v != VERSION
    {
        return (StatusCode::BAD_REQUEST, "unsupported MCP protocol version").into_response();
    }
    let message: Value = serde_json::from_str(&body).unwrap_or(json!({}));
    let method = message.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    state.lock().unwrap().methods.push(method.clone());
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match method.as_str() {
        "initialize" => json!({
            "protocolVersion": VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "relaydesk", "version": "0.1.0-preview.3"},
            "instructions": "Use devices_list, then session_acquire.",
        }),
        "tools/list" => {
            let mut tools: Vec<Value> = KNOWN
                .iter()
                .map(|k| json!({"name": k.remote, "description": k.description, "inputSchema": k.schema()}))
                .collect();
            if let Some(extra) = state.lock().unwrap().extra_tool.clone() {
                tools.push(json!({"name": extra, "description": "new", "inputSchema": {"type": "object"}}));
            }
            json!({"tools": tools})
        }
        "tools/call" => call(&message["params"], &state),
        _ => {
            return axum::Json(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown method"}}),
            )
            .into_response();
        }
    };
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn text(t: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": t.into()}]})
}

fn fail(t: &str) -> Value {
    json!({"isError": true, "content": [{"type": "text", "text": t}]})
}

fn call(params: &Value, state: &Shared) -> Value {
    let tool = params["name"].as_str().unwrap_or("").to_string();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let mut s = state.lock().unwrap();
    s.calls.push((tool.clone(), args.clone()));
    if tool == "devices_list" {
        return text(
            json!([
                {"id": "pc-linux", "name": "PC Kantor", "platform": "linux", "paused": false, "last_seen": "now"},
                {"id": "pc-win", "name": "Laptop", "platform": "windows", "paused": false, "last_seen": "now"},
            ])
            .to_string(),
        );
    }
    let device = args["device_id"].as_str().unwrap_or("").to_string();
    if s.paused.contains(&device) {
        s.leases.remove(&device);
        return fail("device paused locally; local user must resume");
    }
    if tool == "session_acquire" {
        s.leases.insert(device, true);
        return text(r#"{"lease_seconds":300}"#);
    }
    if !s.leases.contains_key(&device) {
        return fail("call session_acquire first");
    }
    match tool.as_str() {
        "session_release" => {
            s.leases.remove(&device);
            text("\"released\"")
        }
        "desktop_screenshot" => {
            s.frames += 1;
            let meta = json!({"frame_id": format!("frame-{}", s.frames), "origin_x": 0, "origin_y": 0, "width": 1, "height": 1});
            json!({"content": [
                {"type": "image", "mimeType": "image/png", "data": PNG},
                {"type": "text", "text": meta.to_string()},
            ]})
        }
        "system_info" => {
            let os = if device == "pc-win" { "windows" } else { "linux" };
            text(json!({"os": os, "user": "kim"}).to_string())
        }
        _ => text(json!({"ok": true}).to_string()),
    }
}
