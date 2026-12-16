//! The servers this process knows, per home (port of `connect_mcp_servers` and friends).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_core::{Config, Paths, Tool};
use once_cell::sync::Lazy;
use serde_json::{Map, Value, json};

use super::client::McpServer;
use super::{McpPrompt, truthy};

type Key = (PathBuf, String);
static SERVERS: Lazy<Mutex<BTreeMap<Key, Arc<McpServer>>>> = Lazy::new(Default::default);

fn servers_of(paths: &Paths) -> Vec<Arc<McpServer>> {
    SERVERS
        .lock()
        .unwrap()
        .iter()
        .filter(|((home, _), _)| home == &paths.home)
        .map(|(_, s)| s.clone())
        .collect()
}

/// The configured `mcp_servers` as `(name, spec)`, in config order.
pub fn configured_servers(config: &Config) -> Vec<(String, Value)> {
    match config.get_json("mcp_servers") {
        Some(Value::Object(map)) => map.into_iter().collect(),
        _ => Vec::new(),
    }
}

fn enabled(spec: &Value) -> bool {
    spec.get("enabled").is_none_or(truthy)
}

/// Start every enabled server in `mcp_servers` that is not already running.
///
/// Returns `{server name: [tool names]}`. A server that fails to start is logged, backed off
/// and skipped: one broken integration must not stop the agent. A server whose tool list
/// changed since the last session is re-read here, so the change applies to the new session.
pub async fn connect_mcp_servers(paths: &Paths, config: &Config) -> BTreeMap<String, Vec<String>> {
    let mut connected = BTreeMap::new();
    for (name, spec) in configured_servers(config) {
        if !spec.is_object() || !enabled(&spec) {
            continue;
        }
        let key = (paths.home.clone(), name.clone());
        let mut existing = SERVERS.lock().unwrap().get(&key).cloned();
        if let Some(server) = &existing
            && server.spec != spec
        {
            server.stop(); // reconfigured: the old one is meaningless now
            existing = None;
        }
        if let Some(server) = existing.clone()
            && !server.is_alive()
        {
            if server.ready_for_retry() {
                server.stop();
                existing = None;
            } else {
                continue; // inside the backoff window: the next session may try again
            }
        }
        if let Some(server) = existing.clone()
            && server.tools_changed()
        {
            match server.refresh().await {
                Ok(()) => {
                    server.register_tools();
                }
                Err(e) => {
                    tracing::warn!("mcp server {name} could not refresh its tool list: {e}");
                    server.stop();
                    existing = None;
                }
            }
        }
        if let Some(server) = existing
            && server.is_alive()
        {
            connected.insert(name, server.registered_names());
            continue;
        }
        let server = McpServer::new(&name, spec, paths, config);
        match server.start().await {
            Ok(()) => {
                server.register_tools();
                server.clear_failure();
                connected.insert(name.clone(), server.registered_names());
            }
            Err(e) => {
                tracing::warn!("mcp server {name} is unavailable: {e}");
                server.stop();
                let delay = server.mark_failure();
                tracing::info!("mcp server {name} will not be retried for {:.0}s", delay.as_secs_f64());
            }
        }
        SERVERS.lock().unwrap().insert(key, server);
    }
    connected
}

/// The tools of every live server of this home that is still configured and enabled.
pub fn mcp_tools(paths: &Paths, config: &Config) -> Vec<Arc<dyn Tool>> {
    let wanted: Vec<String> = configured_servers(config)
        .into_iter()
        .filter(|(_, s)| s.is_object() && enabled(s))
        .map(|(n, _)| n)
        .collect();
    servers_of(paths)
        .into_iter()
        .filter(|s| wanted.contains(&s.name) && s.is_alive())
        .flat_map(|s| s.registered())
        .collect()
}

/// Stop every server (at exit).
pub fn shutdown_mcp_servers() {
    let servers: Vec<Arc<McpServer>> = std::mem::take(&mut *SERVERS.lock().unwrap()).into_values().collect();
    for server in servers {
        server.stop();
    }
}

/// One server and its state, for `mcp list` and `/mcp`.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSnapshot {
    pub name: String,
    pub transport: String,
    pub alive: bool,
    pub tools: Vec<String>,
    pub resources: usize,
    pub prompts: usize,
    pub tools_changed: bool,
}

pub fn mcp_servers_snapshot(paths: &Paths) -> Vec<ServerSnapshot> {
    servers_of(paths)
        .into_iter()
        .map(|s| ServerSnapshot {
            name: s.name.clone(),
            transport: if s.is_http() { "http" } else { "stdio" }.into(),
            alive: s.is_alive(),
            tools: s.registered_names(),
            resources: s.resources().len(),
            prompts: s.prompts().len(),
            tools_changed: s.tools_changed(),
        })
        .collect()
}

// ── prompts as slash commands ─────────────────────────────────────────────────────────────

/// `{slash command: prompt}` for every prompt of every connected server.
pub fn mcp_prompt_commands(paths: &Paths) -> BTreeMap<String, McpPrompt> {
    let mut commands = BTreeMap::new();
    for server in servers_of(paths) {
        for prompt in server.prompts() {
            commands.entry(prompt.command()).or_insert(prompt);
        }
    }
    commands
}

/// Run the prompt behind `command` with the user's free-text `args`: positional words fill
/// the declared arguments in order; the rest goes to the last argument.
pub async fn read_mcp_prompt(paths: &Paths, command: &str, args: &str) -> String {
    let Some(prompt) = mcp_prompt_commands(paths).remove(command) else {
        return format!("Unknown MCP prompt /{command}.");
    };
    let names: Vec<String> = prompt
        .arguments
        .iter()
        .map(|a| a.get("name").map(super::py_str).unwrap_or_else(|| "None".into()))
        .collect();
    let words: Vec<&str> = args.split_whitespace().collect();
    let mut arguments = Map::new();
    for (index, name) in names.iter().enumerate() {
        if index < words.len() {
            let value =
                if index == names.len() - 1 { words[index..].join(" ") } else { words[index].to_string() };
            arguments.insert(name.clone(), json!(value));
        }
    }
    if !names.is_empty() && words.is_empty() {
        return format!(
            "/{command} needs arguments: {}. Usage: /{command} {}",
            names.join(" "),
            prompt.usage()
        )
        .trim()
        .to_string();
    }
    let Some(server) = servers_of(paths).into_iter().find(|s| s.name == prompt.server) else {
        return format!("MCP server '{}' is not connected.", prompt.server);
    };
    server.read_prompt(&prompt.name, arguments).await
}

/// The user message that carries an MCP prompt, framed like a skill invocation.
pub async fn render_mcp_prompt(paths: &Paths, command: &str, args: &str) -> String {
    let body = read_mcp_prompt(paths, command, args).await;
    format!("[The user invoked the \"{command}\" prompt from an MCP server. Its content follows.]\n\n{body}")
}

/// The failure text for a prompt command, or None when it would load.
pub fn mcp_prompt_error(paths: &Paths, command: &str) -> Option<String> {
    let prompts = mcp_prompt_commands(paths);
    let Some(prompt) = prompts.get(command) else {
        return Some(format!("Unknown MCP prompt /{command}."));
    };
    if !servers_of(paths).iter().any(|s| s.name == prompt.server) {
        return Some(format!("MCP server '{}' is not connected.", prompt.server));
    }
    None
}

/// Prompt commands as `(name, description, args_hint)`, sorted, for help and autocomplete.
pub fn mcp_prompt_catalog(paths: &Paths) -> Vec<(String, String, String)> {
    mcp_prompt_commands(paths)
        .into_values()
        .map(|p| {
            let description = if p.description.is_empty() {
                format!("Prompt from {}", p.server)
            } else {
                p.description.clone()
            };
            (p.command(), description.chars().take(80).collect(), p.usage())
        })
        .collect()
}

/// A known server of this home by name.
pub fn server(paths: &Paths, name: &str) -> Option<Arc<McpServer>> {
    servers_of(paths).into_iter().find(|s| s.name == name)
}

/// Stop and forget the servers of one home.
pub fn stop_servers(paths: &Paths) {
    let mut map = SERVERS.lock().unwrap();
    let keys: Vec<Key> = map.keys().filter(|(home, _)| home == &paths.home).cloned().collect();
    for key in keys {
        if let Some(server) = map.remove(&key) {
            server.stop();
        }
    }
}
