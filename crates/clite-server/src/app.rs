//! The HTTP app behind `clite-rust serve` (port of `server/app.py`).
//!
//! Surface area, deliberately small:
//!
//! - `GET  /api/health`                  liveness; the only route that needs no token
//! - `GET  /api/status`                  version, profile, configured model
//! - `GET  /api/sessions`                stored sessions
//! - `GET  /api/sessions/{id}/messages`  a stored transcript
//! - `GET  /api/plugin-pages`            dashboard pages plugins ship, with their own-origin URL
//! - `WS   /api/ws`                      JSON-RPC, the protocol the TUI speaks over stdio
//! - `GET  /`                            the dashboard (`/assets/` holds its code)
//!
//! The dashboard is the build of `apps/web` (with `apps/shared`), embedded in the binary from
//! `static/`. A folder holding another build (an `index.html` and its `assets/`) takes its
//! place when one is found, first match wins: `AppOptions::dashboard_dir`,
//! `server.dashboard_dir`, `dashboard/` next to the executable, `<home>/dashboard`.
//!
//! Everything a client can do goes through the WebSocket; the REST routes are read-only.
//!
//! Auth: one session token, or a named token from `serve token create`, on every `/api` route
//! but health, compared in constant time. Two more locks stand behind it, both aimed at a web
//! page in the user's browser: a server bound to loopback answers only requests addressed to
//! a loopback name (DNS rebinding gets nothing), and a WebSocket from a browser must come from
//! the dashboard's own origin. The pages plugins ship run on a listener of their own
//! ([`crate::plugin_pages`]), so their origin is never the dashboard's.

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;

use clite_agent::messages::{is_internal, user_visible_text};
use clite_core::{Config, Paths, Role};
use clite_rpc::{ChannelTransport, Hub, RpcServer};
use clite_state::{ListFilter, SessionDb};

use crate::audit::Audit;
use crate::auth::{host_allowed, origin_allowed, presented_token};
use crate::calls::Calls;
use crate::limits::{TokenThrottle, max_message_bytes, too_large};
use crate::tokens::{TokenStore, now, same_secret};

pub const WS_UNAUTHORIZED: u16 = 4401;
pub const WS_TOKEN_REVOKED: u16 = 4403;
/// RFC 6455 "message too big".
pub const WS_MESSAGE_TOO_BIG: u16 = 1009;
/// How often an open socket is asked whether its client is still there. One that says nothing
/// for three times as long is given up: the network it came over is gone, or its machine sleeps.
const PING_EVERY: Duration = Duration::from_secs(30);

/// How the app is set up; read once, when it is built.
pub struct AppOptions {
    /// The session token: from `CLITE_SESSION_TOKEN`, or made at start.
    pub token: String,
    pub bind_host: String,
    /// The platform sessions opened over the WebSocket report ("desktop", "web" ...).
    pub platform: String,
    /// A folder with a dashboard build to serve instead of the embedded one; `None` looks at
    /// `server.dashboard_dir`, `dashboard/` next to the executable and `<home>/dashboard`.
    pub dashboard_dir: Option<PathBuf>,
    /// Shared with the caller in tests; otherwise built from `server.rate_limit.*`.
    pub throttle: Option<Arc<TokenThrottle>>,
    /// Where the plugin page listener answers (`http://127.0.0.1:<port>`), "" when none runs.
    pub plugin_origin: String,
    /// How often an open socket is pinged; `None` for every 30 seconds.
    pub ping_every: Option<Duration>,
}

pub struct AppState {
    pub token: String,
    pub bind_host: String,
    pub allowed_hosts: Vec<String>,
    pub platform: String,
    pub throttle: Arc<TokenThrottle>,
    pub tokens: TokenStore,
    pub audit: Arc<Audit>,
    pub hub: Arc<Hub>,
    pub paths: Paths,
    pub config: Config,
    pub max_bytes: usize,
    pub dashboard: Dashboard,
    /// The turns requests run.
    pub calls: Calls,
    pub ping_every: Duration,
    /// The plugin page listener's origin; "" until one runs.
    pub plugin_origin: tokio::sync::Mutex<String>,
}

/// The dashboard build in the binary.
static EMBEDDED: include_dir::Dir<'static> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/static");

/// Where the dashboard's files come from.
#[derive(Debug, Clone, PartialEq)]
pub enum Dashboard {
    /// A build on disk: `index.html` and `assets/`.
    Folder(PathBuf),
    /// The build embedded in the binary.
    Embedded,
}

impl Dashboard {
    /// The first folder that holds a build, else the embedded one. A folder the user named
    /// that holds none is reported, so a typo does not go unnoticed.
    pub fn pick(explicit: Option<PathBuf>, config: &Config, paths: &Paths) -> Dashboard {
        let configured = config.get_str("server.dashboard_dir");
        let named = explicit.or_else(|| (!configured.is_empty()).then(|| PathBuf::from(configured)));
        if let Some(dir) = &named {
            if dir.join("index.html").is_file() {
                return Dashboard::Folder(dir.clone());
            }
            tracing::warn!("no index.html in {}; serving the built-in dashboard", dir.display());
        }
        let beside_binary =
            std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("dashboard")));
        beside_binary
            .into_iter()
            .chain([paths.home.join("dashboard")])
            .find(|dir| dir.join("index.html").is_file())
            .map_or(Dashboard::Embedded, Dashboard::Folder)
    }

    /// One file of the build by its path inside it (`index.html`, `assets/app.js`).
    async fn read(&self, relative: &str) -> Option<(Vec<u8>, &'static str)> {
        if !Path::new(relative).components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        match self {
            Dashboard::Folder(root) => {
                let (dir, rest) = match relative.split_once('/') {
                    Some(("assets", rest)) => (root.join("assets"), rest),
                    _ => (root.clone(), relative),
                };
                let file = resolve_asset(&dir, rest)?;
                let bytes = tokio::fs::read(&file).await.ok()?;
                Some((bytes, content_type(&file)))
            }
            Dashboard::Embedded => {
                let file = EMBEDDED.get_file(relative)?;
                Some((file.contents().to_vec(), content_type(Path::new(relative))))
            }
        }
    }
}

/// The address a request came from, or "unknown" where the listener hides it.
pub struct ClientAddr(pub String);

/// What a listener reports about a connection; see [`crate::run`].
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientAddr {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<Peer>>()
            .map(|c| c.0.0.ip().to_string())
            .or_else(|| parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string()));
        Ok(ClientAddr(addr.unwrap_or_else(|| "unknown".into())))
    }
}

/// The credential name a request was let in with ("session" or a named token).
#[derive(Clone)]
pub struct Credential(pub String);

#[derive(Deserialize, Default)]
struct TokenQuery {
    token: Option<String>,
}

fn query_token(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "token" {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl AppState {
    /// Which credential this request presented: "session", a named token, or "".
    pub fn credential_name(&self, presented: &str) -> String {
        if presented.is_empty() {
            return String::new();
        }
        if same_secret(presented, &self.token) {
            return "session".into();
        }
        self.tokens.verify(presented).map(|r| r.name).unwrap_or_default()
    }

    /// The credential used at the handshake still lets its holder in: the session token, or
    /// a named token that is still there, under the same name, and not expired.
    pub fn credential_still_valid(&self, name: &str, credential: &str) -> bool {
        if same_secret(credential, &self.token) {
            return true;
        }
        self.tokens.verify(credential).is_some_and(|r| r.name == name)
    }

    /// `(allowed, credential name, seconds to hold the answer)`.
    pub fn authorize(
        &self,
        headers: &HeaderMap,
        query_token: Option<&str>,
        address: &str,
    ) -> (bool, String, f64) {
        if !host_allowed(headers, &self.bind_host, &self.allowed_hosts) {
            let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
            self.audit.record("host_rejected", &[("address", address), ("host", host)]);
            return (false, String::new(), 0.0);
        }
        let presented = presented_token(headers, query_token);
        let name = self.credential_name(&presented);
        if !name.is_empty() {
            self.throttle.record_success(address);
            if name != "session" {
                self.tokens.touch(&name);
            }
            return (true, name, 0.0);
        }
        let delay = self.throttle.record_failure(address, now());
        self.audit.record("token_rejected", &[("address", address), ("delay", &format!("{delay:.2}s"))]);
        (false, String::new(), delay)
    }
}

/// Build the app. Fails without a token: an open server is never what anyone wants.
pub fn build(hub: Arc<Hub>, options: AppOptions) -> anyhow::Result<Router> {
    Ok(router(state(hub, options)?))
}

pub fn state(hub: Arc<Hub>, options: AppOptions) -> anyhow::Result<Arc<AppState>> {
    if options.token.is_empty() {
        anyhow::bail!("the server needs a session token");
    }
    let paths = hub.factory.paths();
    let config = hub.factory.config();
    let audit = if config.get_bool("server.audit_log", true) {
        Audit::new(Some(paths.logs_dir().join("audit.log")))
    } else {
        Audit::off()
    };
    let dashboard = Dashboard::pick(options.dashboard_dir.clone(), &config, &paths);
    Ok(Arc::new(AppState {
        token: options.token,
        bind_host: options.bind_host,
        allowed_hosts: config.get_list("server.allowed_hosts"),
        platform: options.platform,
        throttle: options.throttle.unwrap_or_else(|| Arc::new(TokenThrottle::from_config(&config))),
        tokens: TokenStore::for_home(&paths.home),
        audit: Arc::new(audit),
        max_bytes: max_message_bytes(&config),
        hub,
        paths,
        config,
        dashboard,
        calls: Calls::default(),
        ping_every: options.ping_every.unwrap_or(PING_EVERY),
        plugin_origin: tokio::sync::Mutex::new(options.plugin_origin),
    }))
}

pub fn router(state: Arc<AppState>) -> Router {
    let limit = if state.max_bytes > 0 {
        DefaultBodyLimit::max(state.max_bytes)
    } else {
        DefaultBodyLimit::disable()
    };
    let mut guarded = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/sessions", get(api_sessions))
        .route("/api/sessions/{id}/messages", get(api_session_messages))
        .route("/api/plugin-pages", get(api_plugin_pages));
    if state.config.get_bool("server.openai_api_enabled", false) {
        guarded = guarded
            .route("/v1/models", get(crate::openai::models))
            .route("/v1/chat/completions", post(crate::openai::chat_completions));
    }
    let webhooks = state.config.get_bool("server.webhooks_enabled", false);
    if webhooks {
        guarded = guarded.route("/api/webhooks/{name}", post(crate::webhooks::receive));
    }
    let guarded = guarded.route_layer(middleware::from_fn_with_state(state.clone(), guard));
    let mut open = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/ws", get(api_ws))
        .route("/", get(index))
        .route("/assets/{*path}", get(asset));
    // Telegram signs its deliveries with its own secret header and cannot send the token. The
    // route answers 404 unless a gateway runs in this process (`serve --gateway`), whose
    // adapter checks that header.
    open = open.route("/api/webhooks/telegram", post(crate::webhooks::telegram));
    if webhooks {
        // Meta cannot send the token either: its subscription check needs the verify token and
        // each delivery the app secret's signature, both checked by the gateway's adapter.
        open = open.route(
            "/api/webhooks/whatsapp",
            get(crate::webhooks::whatsapp_verify).post(crate::webhooks::whatsapp),
        );
    }
    open.merge(guarded).layer(limit).with_state(state)
}

async fn guard(
    State(state): State<Arc<AppState>>,
    ClientAddr(address): ClientAddr,
    mut request: Request,
    next: Next,
) -> Response {
    let token = query_token(request.uri().query());
    let (allowed, name, delay) = state.authorize(request.headers(), token.as_deref(), &address);
    if !allowed {
        if delay > 0.0 {
            // The throttle is a wait, not just a count.
            tokio::time::sleep(clite_core::seconds(delay)).await;
        }
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    request.extensions_mut().insert(Credential(name));
    next.run(request).await
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

// ── REST: read-only views ────────────────────────────────────────────────────────────────

async fn api_health() -> Response {
    axum::Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")})).into_response()
}

async fn api_status(State(state): State<Arc<AppState>>) -> Response {
    axum::Json(clite_rpc::status_of(&state.hub)).into_response()
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<String>,
}

fn open_db(state: &AppState) -> Result<SessionDb, Response> {
    SessionDb::open(&state.paths.state_db()).map_err(|e| {
        json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("could not open the session store: {e}"))
    })
}

async fn api_sessions(State(state): State<Arc<AppState>>, Query(query): Query<ListQuery>) -> Response {
    let limit = match query.limit.as_deref().map(str::parse::<i64>) {
        None => 30,
        Some(Ok(n)) => n.clamp(1, 200) as usize,
        Some(Err(_)) => return json_error(StatusCode::BAD_REQUEST, "limit must be an integer"),
    };
    let db = match open_db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let filter = ListFilter { limit, ..ListFilter::default() };
    let rows = db.list_sessions_filtered(&filter).unwrap_or_default();
    let sessions: Vec<Value> = rows
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "source": s.source,
                "model": s.model,
                "message_count": s.message_count,
                "started_at": s.created_at,
                "last_activity_at": s.updated_at,
            })
        })
        .collect();
    axum::Json(json!({"sessions": sessions})).into_response()
}

async fn api_session_messages(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let db = match open_db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let Some(session_id) = db.resolve_session(&id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(info) = db.get_session(&session_id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "no such session");
    };
    let messages: Vec<Value> = db
        .load_stored_messages(&session_id, false)
        .unwrap_or_default()
        .iter()
        .filter(|m| !is_internal(&m.message))
        .map(|m| {
            json!({
                "role": match m.message.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::System => "system",
                },
                "text": user_visible_text(&m.message),
                "tool_name": m.message.name.clone().unwrap_or_default(),
                "tool_calls": m.message.tool_calls.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                "timestamp": m.timestamp,
            })
        })
        .collect();
    axum::Json(json!({"session_id": info.id, "title": info.title, "messages": messages})).into_response()
}

/// The pages loaded plugins ship, each with the URL of its own origin. A plugin enabled after
/// the server started starts the page listener here, so its page shows without a restart.
async fn api_plugin_pages(State(state): State<Arc<AppState>>) -> Response {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    clite_ext::plugins::ensure_loaded(&state.paths, &state.config, &cwd);
    let pages = clite_ext::plugins::dashboard_pages(&state.paths, &cwd);
    let mut origin = state.plugin_origin.lock().await;
    if origin.is_empty() && !pages.is_empty() {
        match crate::plugin_pages::start(&state.bind_host, &state.paths, &state.config).await {
            Ok(started) => *origin = started.unwrap_or_default(),
            Err(e) => tracing::warn!("could not start the plugin page listener: {e}"),
        }
    }
    let pages: Vec<Value> = pages
        .iter()
        .map(|page| json!({"name": page.plugin, "title": page.title, "url": page.url(&origin)}))
        .collect();
    axum::Json(json!({"plugins": pages})).into_response()
}

// ── the dashboard ────────────────────────────────────────────────────────────────────────

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn index(State(state): State<Arc<AppState>>) -> Response {
    match state.dashboard.read("index.html").await {
        Some((bytes, kind)) => no_store(([(header::CONTENT_TYPE, kind)], bytes).into_response()),
        None => json_error(StatusCode::NOT_FOUND, "not found"),
    }
}

/// A file under `root`, never outside it.
pub fn resolve_asset(root: &Path, relative: &str) -> Option<PathBuf> {
    let relative = Path::new(relative);
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let target = root.join(relative).canonicalize().ok()?;
    (target.starts_with(&root) && target.is_file()).then_some(target)
}

pub fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

async fn asset(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(path): axum::extract::Path<String>,
) -> Response {
    match state.dashboard.read(&format!("assets/{path}")).await {
        Some((bytes, kind)) => ([(header::CONTENT_TYPE, kind)], bytes).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "not found"),
    }
}

// ── WebSocket: JSON-RPC ──────────────────────────────────────────────────────────────────

async fn api_ws(
    State(state): State<Arc<AppState>>,
    ClientAddr(address): ClientAddr,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // A foreign Host or Origin never gets a socket at all.
    if !host_allowed(&headers, &state.bind_host, &state.allowed_hosts) || !origin_allowed(&headers) {
        let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
        state.audit.record("origin_rejected", &[("address", &address), ("host", host)]);
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let (allowed, name, delay) = state.authorize(&headers, query.token.as_deref(), &address);
    let credential = presented_token(&headers, query.token.as_deref());
    let mut upgrade = upgrade;
    if state.max_bytes > 0 {
        upgrade = upgrade.max_message_size(state.max_bytes).max_frame_size(state.max_bytes);
    }
    upgrade.on_upgrade(move |socket| async move {
        if !allowed {
            if delay > 0.0 {
                tokio::time::sleep(clite_core::seconds(delay)).await;
            }
            close(socket, WS_UNAUTHORIZED, "unauthorized").await;
            return;
        }
        serve_socket(state, socket, name, address, credential).await;
    })
}

async fn close(mut socket: WebSocket, code: u16, reason: &str) {
    let _ = socket.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}

/// Hand each incoming message to a fresh RPC server until the client leaves or is cut off.
async fn serve_socket(
    state: Arc<AppState>,
    socket: WebSocket,
    name: String,
    address: String,
    credential: String,
) {
    state
        .audit
        .record("connected", &[("token", &name), ("address", &address), ("platform", &state.platform)]);
    let (transport, mut outgoing) = ChannelTransport::new();
    let server = RpcServer::new(state.hub.clone(), transport, state.platform.clone());
    {
        // An approval is the decision worth keeping: it is what let a dangerous command run.
        let audit = state.audit.clone();
        let (name, address) = (name.clone(), address.clone());
        server.set_on_answer(move |request, params, answer| {
            if request == "approval.request" {
                let choice = answer.and_then(|a| a.get("choice")).and_then(Value::as_str).unwrap_or("none");
                let command: String =
                    params.get("command").and_then(Value::as_str).unwrap_or("").chars().take(200).collect();
                audit.record(
                    "approval_answered",
                    &[("token", &name), ("address", &address), ("choice", choice), ("command", &command)],
                );
            }
        });
    }
    let (mut sink, mut stream) = socket.split();
    let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel::<u16>();
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + state.ping_every, state.ping_every);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                // A close the reader asked for goes out before the server's own shutdown
                // ends the outgoing stream.
                biased;
                code = close_rx.recv() => {
                    if let Some(code) = code {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code, reason: "".into() }))).await;
                    }
                    break;
                }
                message = outgoing.recv() => match message {
                    Some(message) => {
                        if sink.send(Message::Text(message.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Bytes::new())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sink.close().await;
    });
    server.announce();
    let silence = state.ping_every * 3;
    while let Ok(Some(received)) = tokio::time::timeout(silence, stream.next()).await {
        let text = match received {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Binary(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(e) => {
                // The frame limit refuses an oversized message before it is ever held.
                let text = e.to_string().to_ascii_lowercase();
                if text.contains("too long") || text.contains("size") {
                    state.audit.record("message_rejected", &[("token", &name), ("address", &address)]);
                    let _ = close_tx.send(WS_MESSAGE_TOO_BIG);
                }
                break;
            }
        };
        if too_large(&text, state.max_bytes) {
            state.audit.record(
                "message_rejected",
                &[("token", &name), ("address", &address), ("limit", &state.max_bytes.to_string())],
            );
            let _ = close_tx.send(WS_MESSAGE_TOO_BIG);
            break;
        }
        if !state.credential_still_valid(&name, &credential) {
            // Revoked or expired while this socket was open: cut it off now.
            state.audit.record("token_revoked", &[("token", &name), ("address", &address)]);
            let _ = close_tx.send(WS_TOKEN_REVOKED);
            break;
        }
        server.handle_line(&text);
    }
    state.audit.record("disconnected", &[("token", &name), ("address", &address)]);
    server.close();
    drop(close_tx);
    // Towards a client that is gone it may still be sending.
    if tokio::time::timeout(Duration::from_secs(2), &mut writer).await.is_err() {
        writer.abort();
    }
}
