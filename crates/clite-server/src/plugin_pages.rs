//! The listener that serves the dashboard pages plugins ship, on an origin of its own (port of
//! `create_plugin_pages_app` and `start_plugin_pages` in `server/app.py` and `server/run.py`).
//!
//! It answers only `GET /<plugin>/<file>` for plugins that are loaded, and only for files inside
//! the plugin's own directory (`clite_ext::plugins::resolve_asset`). No token: the page is the
//! plugin's own file, holds no secret of the backend, and is readable on disk by whoever runs
//! the agent anyway. What it cannot do is reach the dashboard: its port makes it another
//! origin, so the WebSocket refuses it and it never sees the session token.
//!
//! Everything unknown is a 404 with the same body, so the listener says nothing about which
//! plugins exist or which files a page tried to read.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;

use clite_core::{Config, Paths};

use crate::app::content_type;
use crate::auth::host_allowed;

pub struct PagesState {
    pub paths: Paths,
    /// The directory project plugins are discovered from.
    pub cwd: PathBuf,
    pub bind_host: String,
    pub allowed_hosts: Vec<String>,
}

pub fn router(state: Arc<PagesState>) -> Router {
    Router::new()
        .route("/{plugin}", get(entry))
        .route("/{plugin}/{*asset}", get(asset))
        .fallback(|| async { not_found() })
        .with_state(state)
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, axum::Json(json!({"error": "no such page"}))).into_response()
}

async fn entry(
    State(state): State<Arc<PagesState>>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
) -> Response {
    serve(&state, &headers, &plugin, "").await
}

async fn asset(
    State(state): State<Arc<PagesState>>,
    headers: HeaderMap,
    Path((plugin, asset)): Path<(String, String)>,
) -> Response {
    serve(&state, &headers, &plugin, &asset).await
}

async fn serve(state: &PagesState, headers: &HeaderMap, plugin: &str, relative: &str) -> Response {
    if !host_allowed(headers, &state.bind_host, &state.allowed_hosts) {
        return not_found();
    }
    let Some(page) = clite_ext::plugins::find_page(&state.paths, &state.cwd, plugin) else {
        return not_found();
    };
    let Some(file) = clite_ext::plugins::resolve_asset(&page, relative) else {
        return not_found();
    };
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return not_found();
    };
    let mut response = ([(header::CONTENT_TYPE, content_type(&file))], bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

/// `http://<host>:<port>` a browser on this machine reaches the listener at.
pub fn origin(bind_host: &str, port: u16) -> String {
    let host = crate::run::display_host(bind_host);
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    format!("http://{host}:{port}")
}

/// Serve the pages on a port of their own when a loaded plugin has one; the origin, or None
/// when no plugin has a page. The socket is listening when this returns, so a request that
/// arrives before the task runs waits in the backlog instead of failing.
pub async fn start(bind_host: &str, paths: &Paths, config: &Config) -> anyhow::Result<Option<String>> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // The list is "the plugins loaded right now", so load them.
    clite_ext::plugins::ensure_loaded(paths, config, &cwd);
    if clite_ext::plugins::dashboard_pages(paths, &cwd).is_empty() {
        return Ok(None);
    }
    let listener = tokio::net::TcpListener::bind((bind_host, 0)).await?;
    let port = listener.local_addr()?.port();
    let app = router(Arc::new(PagesState {
        paths: paths.clone(),
        cwd,
        bind_host: bind_host.to_string(),
        allowed_hosts: config.get_list("server.allowed_hosts"),
    }));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::warn!("the plugin page listener stopped: {e}");
        }
    });
    Ok(Some(origin(bind_host, port)))
}
