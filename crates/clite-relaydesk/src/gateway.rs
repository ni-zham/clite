//! The one connection to the gateway, opened when the first `relaydesk_*` tool is called, and
//! the leases each session holds over it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use clite_core::{Config, Paths, ToolContext};
use clite_ext::mcp::McpServer;
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use crate::config::{RelayDeskConfig, SERVER_NAME};

/// The open connection and the spec it was opened for: a changed config opens a new one.
type Slot = Option<(Value, Arc<McpServer>)>;

static SERVER: Lazy<tokio::sync::Mutex<Slot>> = Lazy::new(|| tokio::sync::Mutex::new(None));

/// The gateway's MCP server, connected. Opened on first use.
pub async fn server(paths: &Paths, config: &Config, cfg: &RelayDeskConfig) -> Result<Arc<McpServer>, String> {
    let spec = cfg.server_spec();
    let mut slot = SERVER.lock().await;
    if let Some((held, server)) = slot.as_ref()
        && *held == spec
        && server.is_alive()
    {
        return Ok(server.clone());
    }
    if let Some((_, old)) = slot.take() {
        old.shut_down().await;
    }
    let server = McpServer::new(SERVER_NAME, spec.clone(), paths, config);
    server.start().await.map_err(|e| connect_error(cfg, &e.0))?;
    *slot = Some((spec, server.clone()));
    Ok(server)
}

/// The connection if one is open, without opening it.
pub async fn open_server() -> Option<Arc<McpServer>> {
    SERVER.lock().await.as_ref().map(|(_, s)| s.clone())
}

fn connect_error(cfg: &RelayDeskConfig, error: &str) -> String {
    let error = clite_tools::gate::redact(error);
    let hint = if error.contains("not set in .env") {
        format!(
            "Put the agent token in .env as {}=... (create the token in the RelayDesk dashboard).",
            cfg.token_env
        )
    } else if error.contains("401")
        || error.contains("403")
        || error.to_ascii_lowercase().contains("unauthorized")
    {
        "The gateway refused the agent token; check it in the RelayDesk dashboard.".to_string()
    } else {
        "Check that the gateway runs and is reachable from here (`clite-rust relaydesk doctor`).".to_string()
    };
    format!("could not reach the RelayDesk gateway at {}: {error}. {hint}", cfg.gateway)
}

/// Close the connection (at exit, after the leases were released).
pub async fn close() {
    if let Some((_, server)) = SERVER.lock().await.take() {
        server.shut_down().await;
    }
}

// ── leases ───────────────────────────────────────────────────────────────────────────────

/// One PC a session took over with the user's approval.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lease {
    /// The frame_id of the last screenshot, used once by the next input that names none.
    pub frame_id: Option<String>,
}

/// session id → device id → lease.
static LEASES: Lazy<Mutex<HashMap<String, BTreeMap<String, Lease>>>> = Lazy::new(Mutex::default);
/// device id → the platform the gateway reported for it (`linux`, `windows`).
static PLATFORMS: Lazy<Mutex<HashMap<String, String>>> = Lazy::new(Mutex::default);

pub fn holds(session: &str, device: &str) -> bool {
    LEASES.lock().unwrap().get(session).is_some_and(|l| l.contains_key(device))
}

pub fn hold(session: &str, device: &str) {
    LEASES
        .lock()
        .unwrap()
        .entry(session.to_string())
        .or_default()
        .insert(device.to_string(), Lease::default());
}

pub fn drop_lease(session: &str, device: &str) {
    let mut leases = LEASES.lock().unwrap();
    if let Some(held) = leases.get_mut(session) {
        held.remove(device);
        if held.is_empty() {
            leases.remove(session);
        }
    }
}

/// The devices `session` holds, sorted.
pub fn held(session: &str) -> Vec<String> {
    LEASES.lock().unwrap().get(session).map(|l| l.keys().cloned().collect()).unwrap_or_default()
}

/// Every (session, device) held.
fn all_held() -> Vec<(String, String)> {
    LEASES.lock().unwrap().iter().flat_map(|(s, l)| l.keys().map(move |d| (s.clone(), d.clone()))).collect()
}

pub fn set_frame(session: &str, device: &str, frame_id: Option<String>) {
    if let Some(lease) = LEASES.lock().unwrap().get_mut(session).and_then(|l| l.get_mut(device)) {
        lease.frame_id = frame_id;
    }
}

/// The last screenshot's frame_id, taken: a frame is good for one input.
pub fn take_frame(session: &str, device: &str) -> Option<String> {
    LEASES.lock().unwrap().get_mut(session).and_then(|l| l.get_mut(device)).and_then(|l| l.frame_id.take())
}

pub fn set_platform(device: &str, platform: &str) {
    PLATFORMS.lock().unwrap().insert(device.to_string(), platform.trim().to_ascii_lowercase());
}

pub fn platform(device: &str) -> Option<String> {
    PLATFORMS.lock().unwrap().get(device).cloned()
}

/// Give back what `session` holds. Each release is tried once; a lease that could not be
/// released ends by itself on the gateway after five minutes without an action.
pub async fn release_session(session: &str, ctx: Option<&ToolContext>) {
    let devices = held(session);
    if devices.is_empty() {
        return;
    }
    let server = open_server().await;
    for device in devices {
        drop_lease(session, &device);
        if let Some(server) = &server {
            let args = json!({"device_id": device});
            let answer = match ctx {
                Some(ctx) => server.call_tool_in(ctx, "session_release", args).await,
                None => server.call_tool("session_release", args).await,
            };
            if answer.contains("\"error\"") {
                tracing::warn!("relaydesk: could not release {device}: {answer}");
            }
        }
    }
}

/// Release every lease of every session, then close the connection (at exit).
pub async fn release_all() {
    let sessions: Vec<String> = {
        let mut s: Vec<String> = all_held().into_iter().map(|(s, _)| s).collect();
        s.dedup();
        s
    };
    for session in sessions {
        release_session(&session, None).await;
    }
    close().await;
}

#[cfg(test)]
pub(crate) fn forget_everything() {
    LEASES.lock().unwrap().clear();
    PLATFORMS.lock().unwrap().clear();
}
