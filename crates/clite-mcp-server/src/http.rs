//! Authenticated Streamable HTTP (JSON responses). Every request needs exactly one
//! `Authorization: Bearer <token>` header matching the token in `auth_token_env` (compared in
//! constant time); the Host and Origin headers are checked against the bind address to keep
//! DNS rebinding out. `initialize` issues an `Mcp-Session-Id` the later requests must carry;
//! `DELETE` ends the session.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::protocol::{self, INVALID_REQUEST, PARSE_ERROR, SUPPORTED_VERSIONS};
use crate::service::McpService;

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
/// The shortest token the server accepts.
pub const MIN_TOKEN_LEN: usize = 32;

/// The bearer token from `auth_token_env` (environment first, then `.env`).
pub fn load_token(service: &McpService) -> Result<String, String> {
    let name = &service.settings.auth_token_env;
    match service.paths.secret(name) {
        Some(token) if token.chars().count() >= MIN_TOKEN_LEN => {
            clite_tools::gate::register_credential_value(&token);
            Ok(token)
        }
        _ => Err(format!("HTTP MCP requires a token of at least {MIN_TOKEN_LEN} characters in {name}")),
    }
}

struct HttpState {
    service: Arc<McpService>,
    expected: Vec<u8>,
    sessions: Mutex<HashSet<String>>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    (status, text).into_response()
}

fn rpc_error(status: StatusCode, code: i64, message: &str) -> Response {
    json_response(
        status,
        json!({"jsonrpc": "2.0", "id": "server-error", "error": {"code": code, "message": message}}),
    )
}

impl HttpState {
    fn authorized(&self, headers: &HeaderMap) -> bool {
        let values: Vec<&HeaderValue> = headers.get_all(header::AUTHORIZATION).iter().collect();
        values.len() == 1 && bool::from(values[0].as_bytes().ct_eq(&self.expected))
    }

    fn host_ok(&self, headers: &HeaderMap) -> bool {
        let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
            return false;
        };
        self.allowed_hosts.iter().any(|allowed| {
            host == allowed
                || host
                    .strip_prefix(allowed.as_str())
                    .and_then(|rest| rest.strip_prefix(':'))
                    .is_some_and(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        })
    }

    fn origin_ok(&self, headers: &HeaderMap) -> bool {
        match headers.get(header::ORIGIN) {
            None => true,
            Some(origin) => origin.to_str().is_ok_and(|o| self.allowed_origins.iter().any(|a| a == o)),
        }
    }
}

/// The router: one endpoint at `http_path`, everything behind the bearer check.
pub fn router(service: Arc<McpService>, token: &str) -> Router {
    let settings = &service.settings;
    let hosts: Vec<String> =
        [settings.host.as_str(), "localhost", "127.0.0.1", "[::1]"].iter().map(|h| h.to_string()).collect();
    let allowed_origins = hosts.iter().map(|h| format!("http://{h}:{}", settings.port)).collect();
    let state = Arc::new(HttpState {
        expected: format!("Bearer {token}").into_bytes(),
        sessions: Mutex::new(HashSet::new()),
        allowed_hosts: hosts,
        allowed_origins,
        service,
    });
    Router::new().fallback(endpoint).with_state(state)
}

async fn endpoint(
    State(state): State<Arc<HttpState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.authorized(&headers) {
        let mut response =
            json_response(StatusCode::UNAUTHORIZED, json!({"error": "MCP authentication required"}));
        response.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    if uri.path() != state.service.settings.http_path {
        return plain(StatusCode::NOT_FOUND, "Not Found");
    }
    if !state.host_ok(&headers) {
        return plain(StatusCode::MISDIRECTED_REQUEST, "Invalid Host header");
    }
    if !state.origin_ok(&headers) {
        return plain(StatusCode::FORBIDDEN, "Invalid Origin header");
    }
    if let Some(version) = headers.get(VERSION_HEADER) {
        let ok = version.to_str().is_ok_and(|v| SUPPORTED_VERSIONS.contains(&v));
        if !ok {
            return rpc_error(
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST,
                "Bad Request: Unsupported protocol version",
            );
        }
    }
    let session = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
    match method {
        Method::POST => post(&state, &headers, session, &body).await,
        Method::DELETE => match session {
            None => rpc_error(StatusCode::BAD_REQUEST, INVALID_REQUEST, "Bad Request: Missing session ID"),
            Some(id) if state.sessions.lock().unwrap().remove(&id) => StatusCode::OK.into_response(),
            Some(_) => rpc_error(StatusCode::NOT_FOUND, INVALID_REQUEST, "Session not found"),
        },
        _ => {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
            response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
            response
        }
    }
}

async fn post(
    state: &Arc<HttpState>,
    headers: &HeaderMap,
    session: Option<String>,
    body: &Bytes,
) -> Response {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !content_type.trim_start().to_ascii_lowercase().starts_with("application/json") {
        return plain(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported Media Type: Content-Type must be application/json",
        );
    }
    if let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        let accept = accept.to_ascii_lowercase();
        if !["application/json", "application/*", "*/*"].iter().any(|t| accept.contains(t)) {
            return plain(StatusCode::NOT_ACCEPTABLE, "Not Acceptable: Client must accept application/json");
        }
    }
    let message: Value = match serde_json::from_slice(body) {
        Ok(m) => m,
        Err(_) => return rpc_error(StatusCode::BAD_REQUEST, PARSE_ERROR, "Parse error"),
    };
    let initializing = message.get("method").and_then(Value::as_str) == Some("initialize");
    let session = if initializing {
        let id = uuid::Uuid::new_v4().simple().to_string();
        state.sessions.lock().unwrap().insert(id.clone());
        id
    } else {
        match session {
            None => {
                return rpc_error(
                    StatusCode::BAD_REQUEST,
                    INVALID_REQUEST,
                    "Bad Request: Missing session ID",
                );
            }
            Some(id) if state.sessions.lock().unwrap().contains(&id) => id,
            Some(_) => return rpc_error(StatusCode::NOT_FOUND, INVALID_REQUEST, "Session not found"),
        }
    };
    if !protocol::is_request(&message) && message.is_object() {
        return StatusCode::ACCEPTED.into_response();
    }
    let reply = protocol::handle(&state.service, message).await;
    let mut response = match reply {
        Some(reply) => json_response(StatusCode::OK, reply),
        None => Response::builder().status(StatusCode::ACCEPTED).body(Body::empty()).unwrap_or_default(),
    };
    if let Ok(value) = HeaderValue::from_str(&session) {
        response.headers_mut().insert(SESSION_HEADER, value);
    }
    response
}

/// Serve on `listener` until the process ends.
pub async fn serve_http(service: Arc<McpService>, listener: TcpListener) -> anyhow::Result<()> {
    let token = load_token(&service).map_err(anyhow::Error::msg)?;
    axum::serve(listener, router(service, &token)).await?;
    Ok(())
}
