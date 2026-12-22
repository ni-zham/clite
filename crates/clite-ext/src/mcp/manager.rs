//! The servers this process knows, per home (port of `connect_mcp_servers` and friends).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use clite_core::{Config, Paths, Tool};
use once_cell::sync::Lazy;
use serde_json::{Map, Value, json};

use super::client::McpServer;
use super::{McpPrompt, truthy};

type Key = (PathBuf, String);

#[derive(Default)]
struct Registry {
    servers: BTreeMap<Key, Arc<McpServer>>,
    /// Their config changed since: each goes on for the sessions that have its tools, and ends
    /// with the last of them.
    replaced: Vec<Weak<McpServer>>,
}

static REGISTRY: Lazy<Mutex<Registry>> = Lazy::new(Default::default);

fn servers_of(paths: &Paths) -> Vec<Arc<McpServer>> {
    let registry = REGISTRY.lock().unwrap();
    registry.servers.iter().filter(|((home, _), _)| home == &paths.home).map(|(_, s)| s.clone()).collect()
}

/// The server `name` as it is configured now, for every session of this home.
fn server_for(paths: &Paths, config: &Config, name: &str, spec: &Value) -> Arc<McpServer> {
    let mut registry = REGISTRY.lock().unwrap();
    let key = (paths.home.clone(), name.to_string());
    if let Some(server) = registry.servers.get(&key).filter(|s| s.spec == *spec) {
        return server.clone();
    }
    let server = McpServer::new(name, spec.clone(), paths, config);
    let old = registry.servers.insert(key, server.clone());
    registry.replaced.retain(|s| s.strong_count() > 0);
    registry.replaced.extend(old.iter().map(Arc::downgrade));
    server
}

/// Forget the servers of this home that are no longer configured and that no session uses.
fn forget_unused(paths: &Paths, wanted: &[(String, Value)]) {
    let mut registry = REGISTRY.lock().unwrap();
    registry.servers.retain(|(home, name), server| {
        home != &paths.home || Arc::strong_count(server) > 1 || wanted.iter().any(|(n, _)| n == name)
    });
}

/// The configured `mcp_servers` as `(name, spec)`, in config order.
pub fn configured_servers(config: &Config) -> Vec<(String, Value)> {
    match config.get_json("mcp_servers") {
        Some(Value::Object(map)) => map.into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Those of them that are to run.
fn enabled_servers(config: &Config) -> Vec<(String, Value)> {
    let mut servers = configured_servers(config);
    servers.retain(|(_, spec)| spec.is_object() && spec.get("enabled").is_none_or(truthy));
    servers
}

/// Start every enabled server in `mcp_servers` that is not already running, side by side.
///
/// Returns `{server name: [tool names]}`. A server that fails to start is logged, backed off
/// and skipped: one broken integration must not stop the agent. A server whose tool list
/// changed since the last session is re-read here, so the change applies to the new session.
/// Two sessions that begin at once share one start.
pub async fn connect_mcp_servers(paths: &Paths, config: &Config) -> BTreeMap<String, Vec<String>> {
    let wanted = enabled_servers(config);
    forget_unused(paths, &wanted);
    let connecting = wanted.iter().map(|(name, spec)| async move {
        let server = server_for(paths, config, name, spec);
        if !server.is_alive() && !server.ready_for_retry() {
            return None; // it failed a moment ago: the next session may try again
        }
        match server.prepare().await {
            Ok(()) => Some((name.clone(), server.registered_names())),
            Err(e) => {
                tracing::warn!("mcp server {name} is unavailable: {e}");
                None
            }
        }
    });
    futures::future::join_all(connecting).await.into_iter().flatten().collect()
}

/// The tools of every live server of this home that is still configured and enabled.
pub fn mcp_tools(paths: &Paths, config: &Config) -> Vec<Arc<dyn Tool>> {
    let wanted = enabled_servers(config);
    servers_of(paths)
        .iter()
        .filter(|s| wanted.iter().any(|(name, _)| *name == s.name) && s.is_alive())
        .flat_map(McpServer::registered)
        .collect()
}

/// Stop every server and wait until they are gone (at exit). Each gets a moment to finish.
pub async fn shutdown_mcp_servers() {
    let registry = std::mem::take(&mut *REGISTRY.lock().unwrap());
    let replaced = registry.replaced.iter().filter_map(Weak::upgrade);
    let servers: Vec<Arc<McpServer>> = registry.servers.into_values().chain(replaced).collect();
    futures::future::join_all(servers.iter().map(|s| s.shut_down())).await;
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
    let mut registry = REGISTRY.lock().unwrap();
    registry.servers.retain(|(home, _), server| {
        let keep = home != &paths.home;
        if !keep {
            server.stop();
        }
        keep
    });
}
