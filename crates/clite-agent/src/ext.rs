//! Where the agent meets its extensions: the lifecycle hooks it fires (same events and
//! arguments as C-lite), the MCP tools and plugins a runtime starts with, and the `/mcp`,
//! `/plugins`, `/hooks` and `/reload` slash commands plus MCP prompt commands.

use std::path::Path;
use std::sync::Arc;

use clite_core::hooks::{self, ToolCallDirective, hook_args};
use clite_core::{Config, Paths, Tool};
use serde_json::{Value, json};

use crate::runtime::{Runtime, SlashAction, SlashResult};

// ── hooks ────────────────────────────────────────────────────────────────────────────────

/// Facts every tool hook carries.
pub(crate) struct ToolHookCall<'a> {
    pub home: &'a Path,
    pub tool_name: &'a str,
    pub session_id: &'a str,
    pub platform: &'a str,
    pub tool_call_id: &'a str,
    pub cwd: &'a Path,
}

impl ToolHookCall<'_> {
    fn base(&self, args: &Value) -> hooks::HookArgs {
        hook_args([
            ("tool_name", json!(self.tool_name)),
            ("args", args.clone()),
            ("session_id", json!(self.session_id)),
            ("platform", json!(self.platform)),
            ("tool_call_id", json!(self.tool_call_id)),
            ("cwd", json!(self.cwd.to_string_lossy())),
        ])
    }

    /// `pre_tool_call`: Err(tool result) when a hook blocks; otherwise the (maybe new) args.
    pub async fn before(&self, args: Value) -> Result<Value, String> {
        if !hooks::has_hook(self.home, "pre_tool_call") {
            return Ok(args);
        }
        let results = hooks::invoke_hook_async(self.home, "pre_tool_call", self.base(&args)).await;
        match hooks::apply_pre_tool_call(&results, args) {
            ToolCallDirective::Block(message) => Err(json!({"error": message, "blocked": true}).to_string()),
            ToolCallDirective::Proceed(args) => Ok(args),
        }
    }

    /// `transform_tool_result`: a hook's replacement text, if any.
    pub async fn transform(&self, args: &Value, result: String) -> String {
        if !hooks::has_hook(self.home, "transform_tool_result") {
            return result;
        }
        let call = hook_args([
            ("tool_name", json!(self.tool_name)),
            ("args", args.clone()),
            ("result", json!(result)),
            ("session_id", json!(self.session_id)),
        ]);
        let results = hooks::invoke_hook_async(self.home, "transform_tool_result", call).await;
        hooks::first_string(&results).unwrap_or(result)
    }

    /// `post_tool_call` (observers).
    pub async fn after(&self, args: &Value, result: &str, seconds: f64) {
        if !hooks::has_hook(self.home, "post_tool_call") {
            return;
        }
        let mut call = self.base(args);
        call.insert("result".into(), json!(result));
        call.insert("duration".into(), json!(seconds));
        hooks::invoke_hook_async(self.home, "post_tool_call", call).await;
    }
}

/// `pre_llm_call`: the context texts hooks add to this turn's user message.
pub(crate) async fn pre_llm_call(
    home: &Path,
    session_id: &str,
    user_message: &str,
    platform: &str,
    model: &str,
    first_turn: bool,
) -> Vec<String> {
    if !hooks::has_hook(home, "pre_llm_call") {
        return Vec::new();
    }
    let call = hook_args([
        ("session_id", json!(session_id)),
        ("user_message", json!(user_message)),
        ("platform", json!(platform)),
        ("model", json!(model)),
        ("is_first_turn", json!(first_turn)),
    ]);
    hooks::context_texts(&hooks::invoke_hook_async(home, "pre_llm_call", call).await)
}

/// `transform_llm_output`: a hook's replacement for the model's final answer, if any.
pub(crate) async fn transform_llm_output(
    home: &Path,
    session_id: &str,
    text: &str,
    platform: &str,
    model: &str,
) -> Option<String> {
    if !hooks::has_hook(home, "transform_llm_output") {
        return None;
    }
    let call = hook_args([
        ("session_id", json!(session_id)),
        ("text", json!(text)),
        ("platform", json!(platform)),
        ("model", json!(model)),
    ]);
    hooks::first_string(&hooks::invoke_hook_async(home, "transform_llm_output", call).await)
}

/// Why a model call failed, in the words `api_request_error` hooks get (the Python build's
/// `FailoverReason` values).
pub(crate) fn error_reason(error: &clite_core::ProviderError) -> &'static str {
    use clite_core::ProviderError as E;
    match error {
        E::Cancelled => "cancelled",
        E::ContextTooLong(_) => "context_overflow",
        E::Config(_) => "auth",
        E::BadResponse(_) => "format_error",
        E::Connection(message) => {
            if message.to_lowercase().contains("timed out") || message.to_lowercase().contains("timeout") {
                "timeout"
            } else {
                "unknown"
            }
        }
        E::Http { status, .. } => match status {
            401 | 403 => "auth",
            402 => "billing",
            404 => "model_not_found",
            408 => "timeout",
            413 => "payload_too_large",
            429 => "rate_limit",
            503 | 529 => "overloaded",
            500..=599 => "server_error",
            400 | 422 => "format_error",
            _ => "unknown",
        },
    }
}

/// Fire an observer hook from async code and wait for it.
pub(crate) async fn fire(home: &Path, name: &str, pairs: Vec<(&str, Value)>) {
    if hooks::has_hook(home, name) {
        hooks::invoke_hook_async(home, name, hook_args(pairs)).await;
    }
}

/// Fire an observer hook from sync code without waiting.
pub(crate) fn fire_detached(home: &Path, name: &str, pairs: Vec<(&str, Value)>) {
    hooks::fire_and_forget(home, name, hook_args(pairs));
}

// ── what a runtime starts with ───────────────────────────────────────────────────────────

/// Load the plugins and shell hooks, connect the MCP servers, and return the tools they add.
/// Adds loaded plugins' `skills/` directories to `skills.external_dirs`.
pub(crate) async fn prepare(paths: &Paths, config: &mut Config, cwd: &Path) -> Vec<Arc<dyn Tool>> {
    clite_ext::plugins::ensure_loaded(paths, config, cwd);
    let mut external = config.get_list("skills.external_dirs");
    for dir in clite_ext::plugins::plugin_skill_dirs(paths) {
        let dir = dir.to_string_lossy().into_owned();
        if !external.contains(&dir) {
            external.push(dir);
        }
    }
    if !external.is_empty() {
        config.set(
            "skills.external_dirs",
            serde_yaml::Value::Sequence(external.into_iter().map(serde_yaml::Value::String).collect()),
        );
    }
    if !clite_ext::mcp::configured_servers(config).is_empty() {
        clite_ext::mcp::connect_mcp_servers(paths, config).await;
    }
    #[allow(unused_mut)]
    let mut tools = clite_ext::mcp::mcp_tools(paths, config);
    // Offered only with `toolsets: [..., relaydesk]`; available only with `relaydesk.gateway`.
    #[cfg(feature = "relaydesk")]
    tools.extend(clite_relaydesk::tools(paths));
    tools
}

// ── slash commands ───────────────────────────────────────────────────────────────────────

fn ok(text: impl Into<String>) -> SlashResult {
    SlashResult { text: text.into(), ..Default::default() }
}

/// `/mcp [name]`: the MCP servers this session knows about.
pub(crate) fn handle_mcp(rt: &Runtime, args: &str) -> SlashResult {
    let mut servers = clite_ext::mcp::mcp_servers_snapshot(&rt.paths());
    let wanted = args.trim();
    if !wanted.is_empty() {
        servers.retain(|s| s.name == wanted);
        if servers.is_empty() {
            return ok(format!("No MCP server named '{wanted}' is connected. /mcp lists them."));
        }
    }
    if servers.is_empty() {
        return ok(
            "No MCP servers are connected. Add one with `clite-rust mcp add` (see `clite-rust mcp --help`).",
        );
    }
    let mut lines = Vec::new();
    for s in &servers {
        let state = if s.alive { "up" } else { "down" };
        lines.push(format!(
            "{:<16} {:<5} {state:<4} {} tools, {} resources, {} prompts",
            s.name,
            s.transport,
            s.tools.len(),
            s.resources,
            s.prompts
        ));
        lines.extend(s.tools.iter().map(|t| format!("    {t}")));
        if s.tools_changed {
            lines.push("    its tool list changed; the new tools apply to your next session".into());
        }
    }
    let data = json!({"servers": servers.iter().map(|s| json!({
        "name": s.name, "transport": s.transport, "alive": s.alive, "tools": s.tools,
        "resources": s.resources, "prompts": s.prompts, "tools_changed": s.tools_changed,
    })).collect::<Vec<_>>()});
    SlashResult { text: lines.join("\n"), data, ..Default::default() }
}

/// `/plugins`: the plugins and their status.
pub(crate) fn handle_plugins(rt: &Runtime) -> SlashResult {
    let paths = rt.paths();
    clite_ext::plugins::ensure_loaded(&paths, &rt.config(), &rt.cwd());
    let plugins = clite_ext::plugins::list_plugins(&paths, &rt.cwd());
    if plugins.is_empty() {
        return ok("No plugins found.");
    }
    let lines: Vec<String> = plugins
        .iter()
        .map(|p| {
            let note = if p.error.is_empty() { &p.manifest.description } else { &p.error };
            format!(
                "{:<12} {:<20} {:<8} {:<8} {}",
                p.status,
                p.name(),
                p.manifest.version,
                p.source,
                crate::messages::clip(note, 60)
            )
        })
        .collect();
    ok(lines.join("\n") + "\n\nEnable one with `clite-rust plugins enable <name>`, then /reload.")
}

/// `/hooks`: the shell hooks from config.yaml and which await approval.
pub(crate) fn handle_hooks(rt: &Runtime) -> SlashResult {
    let paths = rt.paths();
    let hooks = clite_ext::plugins::configured_hooks(&rt.config());
    if hooks.is_empty() {
        return ok(
            "No shell hooks are configured. Add them under `hooks:` in config.yaml (see `clite-rust config path`).",
        );
    }
    let mut lines = Vec::new();
    let mut pending = false;
    for hook in &hooks {
        let approved = clite_ext::plugins::is_approved(&paths, hook);
        pending |= !approved;
        let mut details = vec![format!("timeout {}s", clite_ext::plugins::shell_hooks::fmt_g(hook.timeout))];
        if !hook.matcher.is_empty() {
            details.insert(0, format!("tools /{}/", hook.matcher));
        }
        if hook.fail_closed {
            details.push("fail closed".into());
        }
        lines.push(format!(
            "{} {:<22} {}  ({})",
            if approved { "approved" } else { "PENDING " },
            hook.event,
            hook.command,
            details.join(", ")
        ));
    }
    if pending {
        lines.push("\nPending hooks do not run. Approve them with: clite-rust hooks approve".into());
    }
    ok(lines.join("\n"))
}

/// `/reload`: read config.yaml again and reload plugins and shell hooks. The tools of the
/// running session stay as they are (a new session picks up MCP and plugin changes).
pub(crate) fn handle_reload(rt: &Runtime) -> SlashResult {
    let paths = rt.paths();
    let config = match Config::load(&paths.config_file()) {
        Ok(c) => c,
        Err(e) => {
            return SlashResult {
                text: format!("Could not read the config: {e}"),
                is_error: true,
                ..Default::default()
            };
        }
    };
    let plugins = clite_ext::plugins::load_all(&paths, &config, &rt.cwd());
    let loaded = plugins.iter().filter(|p| p.status == "loaded").count();
    let pending = clite_ext::plugins::pending_shell_hooks(&paths).len();
    *rt.config.write().unwrap() = config;
    let mut text = format!("Reloaded the config: {loaded} plugin(s) loaded.");
    if pending > 0 {
        text.push_str(&format!(" {pending} shell hook(s) await `clite-rust hooks approve`."));
    }
    text.push_str(" Tools and MCP servers change with your next session.");
    ok(text)
}

/// An MCP prompt command (`/mcp-<server>-<prompt>`): its messages become the next user message.
pub(crate) async fn run_mcp_prompt(rt: &Runtime, name: &str, args: &str) -> Option<SlashResult> {
    let paths = rt.paths();
    if !clite_ext::mcp::mcp_prompt_commands(&paths).contains_key(name) {
        return None;
    }
    if let Some(problem) = clite_ext::mcp::mcp_prompt_error(&paths, name) {
        return Some(ok(problem));
    }
    let text = clite_ext::mcp::render_mcp_prompt(&paths, name, args).await;
    Some(SlashResult {
        text: text.clone(),
        action: Some(SlashAction::Submit(text)),
        data: json!({"mcp_prompt": name}),
        is_error: false,
    })
}
