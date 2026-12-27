//! RelayDesk for clite-rust: drive other PCs (Linux X11, GNOME Wayland, Windows) through a
//! RelayDesk gateway, over MCP.
//!
//! RelayDesk is a separate program (Go, proprietary); nothing of it is in this repository. Its
//! gateway is an MCP server (`/mcp`, Streamable HTTP, or the `relaydesk mcp` stdio bridge), and
//! this crate is a thin layer over the MCP client of `clite-ext`:
//!
//! - [`config`]: the `relaydesk:` section (gateway, transport, token variable, devices, ...).
//! - [`catalog`]: the RelayDesk tools C-lite knows and how each is gated.
//! - [`tool`]: the `relaydesk_*` tools the model calls. Each call goes through the approval
//!   gate of `clite-tools` before anything reaches the gateway: taking over a PC is asked once
//!   per takeover; input then runs like the `computer` tool's; commands that destroy data,
//!   root, overwriting a file and C-lite's own settings are asked every time, auto mode too.
//!   Screenshots reach the model as pictures, through the MCP client's image passthrough.
//! - [`gateway`]: the one connection (opened by the first call) and the leases each session
//!   holds, released when a turn ends (`relaydesk.release_on_idle`) and at exit.
//!
//! The crate is built only with the `relaydesk` cargo feature of `clite-agent` / `clite-cli`,
//! and its tools are offered only with `toolsets: [..., relaydesk]` and `relaydesk.gateway` set.
//!
//! What RelayDesk itself cannot do, and C-lite does not try: PCs other than Linux amd64 and
//! Windows x64; a host with no desktop session (use `terminal` with `host:` over SSH there); and
//! on GNOME Wayland, the portal's consent dialog needs a person at the PC.

pub mod catalog;
pub mod config;
pub mod gateway;
pub mod install;
pub mod tool;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use clite_core::{Config, Paths, Tool};
use serde_json::Value;

pub use config::RelayDeskConfig;
pub use tool::{RelayDeskTool, TOOLSET};

/// The `relaydesk_*` tools. They show up only when the `relaydesk` toolset is enabled, and are
/// available only when `relaydesk.gateway` is set.
pub fn tools(paths: &Paths) -> Vec<Arc<dyn Tool>> {
    tool::tools(paths)
}

/// When a turn of `session` ends (finished, failed or interrupted): give back the PCs it took
/// over, unless `relaydesk.release_on_idle: false`.
pub async fn end_of_turn(session: &str, config: &Config) {
    if gateway::held(session).is_empty() {
        return;
    }
    if config.get_bool("relaydesk.release_on_idle", true) {
        gateway::release_session(session, None).await;
    }
}

/// At exit: give back every PC still held and close the connection.
pub async fn shutdown() {
    gateway::release_all().await;
}

/// `clite-rust relaydesk doctor`: the config, the token, the gateway, its tools against the
/// table, and the PCs. Changes nothing.
pub async fn doctor(paths: &Paths, config: &Config) -> (bool, String) {
    let mut lines = Vec::new();
    let mut ok = true;
    let cfg = match RelayDeskConfig::from_config(config) {
        Ok(cfg) => {
            lines.push(format!("ok    config: gateway {} ({:?})", cfg.gateway, cfg.transport));
            cfg
        }
        Err(e) => return (false, format!("fail  config: {e}")),
    };
    if !config.get_list("toolsets").iter().any(|t| t == TOOLSET) {
        lines
            .push("warn  toolsets: relaydesk is not in toolsets, so the model does not see the tools".into());
    }
    match paths.secret(&cfg.token_env) {
        Some(token) if !token.trim().is_empty() => {
            lines.push(format!("ok    token: {} is set", cfg.token_env))
        }
        _ => {
            ok = false;
            lines.push(format!("fail  token: {} is not set in the environment or .env", cfg.token_env));
        }
    }
    let server = match gateway::server(paths, config, &cfg).await {
        Ok(server) => server,
        Err(e) => {
            lines.push(format!("fail  gateway: {e}"));
            return (false, lines.join("\n"));
        }
    };
    let info = server.server_info();
    let field = |k: &str| info.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    lines.push(format!("ok    gateway: {} {}", field("name"), field("version")));
    let offered: Vec<String> = server
        .tools()
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let unknown: Vec<&String> = offered.iter().filter(|n| catalog::known(n).is_none()).collect();
    let missing: Vec<&str> =
        catalog::KNOWN.iter().map(|k| k.remote).filter(|k| !offered.iter().any(|o| o == k)).collect();
    lines.push(format!("ok    tools: {} offered", offered.len()));
    if !unknown.is_empty() {
        let names: Vec<&str> = unknown.iter().map(|s| s.as_str()).collect();
        lines.push(format!(
            "warn  tools new to C-lite (always asked, via relaydesk_call): {}",
            names.join(", ")
        ));
    }
    if !missing.is_empty() {
        lines.push(format!(
            "warn  tools this token may not use, or the gateway lacks: {}",
            missing.join(", ")
        ));
    }
    lines.push(devices_text(&server, &cfg).await);
    (ok, lines.join("\n"))
}

/// `clite-rust relaydesk devices`: the PCs, without taking any over.
pub async fn devices(paths: &Paths, config: &Config) -> Result<String, String> {
    let cfg = RelayDeskConfig::from_config(config)?;
    let server = gateway::server(paths, config, &cfg).await?;
    Ok(devices_text(&server, &cfg).await)
}

async fn devices_text(server: &clite_ext::mcp::McpServer, cfg: &RelayDeskConfig) -> String {
    let answer = server.call_tool("devices_list", serde_json::json!({})).await;
    let parsed: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
    if let Some(e) = parsed.get("error") {
        return format!("fail  devices: {}", clite_tools::gate::redact(&e.to_string()));
    }
    let text = parsed.get("result").and_then(Value::as_str).unwrap_or_default();
    let list: Vec<Value> =
        serde_json::from_str::<Value>(text).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let list: Vec<&Value> = list
        .iter()
        .filter(|d| d.get("id").and_then(Value::as_str).is_some_and(|id| cfg.allows_device(id)))
        .collect();
    if list.is_empty() {
        return "warn  devices: none this agent may reach (pair a PC and allow it for this token)".into();
    }
    let mut out = vec![format!("ok    devices: {}", list.len())];
    for d in list {
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let paused = if d.get("paused").and_then(Value::as_bool) == Some(true) { ", paused" } else { "" };
        out.push(format!(
            "        {}  {}  {}{paused}  last seen {}",
            s("id"),
            s("name"),
            s("platform"),
            s("last_seen")
        ));
    }
    out.join("\n")
}
