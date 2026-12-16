//! `clite-rust mcp ...`, `clite-rust plugins ...` and `clite-rust hooks ...`: connect MCP
//! servers or serve C-lite as one, manage plugins, and review the shell hooks.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use clite_core::{Config, Paths};
use clite_ext::mcp::McpServer;
use clite_ext::plugins;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;

// ── clap types ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Subcommand)]
pub enum McpAction {
    /// Show the configured MCP servers (the default).
    List,
    /// Expose C-lite as an MCP server over stdio or authenticated HTTP (`--cwd` and
    /// `--max-turns` apply to its chats).
    Serve {
        /// Seconds before cancelling a chat (default: mcp_server.timeout).
        #[arg(long)]
        timeout: Option<f64>,
        /// Seconds a cancelled chat gets to wind down.
        #[arg(long)]
        cancel_grace: Option<f64>,
        /// MCP transport: stdio or http (default: mcp_server.transport).
        #[arg(long, value_parser = ["stdio", "http"])]
        transport: Option<String>,
        /// HTTP bind address (default: mcp_server.host).
        #[arg(long)]
        host: Option<String>,
        /// HTTP port (default: mcp_server.port).
        #[arg(long)]
        port: Option<u32>,
    },
    /// Add an MCP server to the config.
    Add {
        /// The server name used in tool names (mcp_<name>_<tool>).
        name: String,
        /// The program that speaks MCP over stdio.
        #[arg(long)]
        command: Option<String>,
        /// Arguments for --command (repeatable, or one quoted string).
        #[arg(long, allow_hyphen_values = true)]
        args: Vec<String>,
        /// The Streamable HTTP endpoint of a remote server.
        #[arg(long)]
        url: Option<String>,
        /// An HTTP header; use ${VAR} to read a secret from .env (repeatable).
        #[arg(long, value_name = "NAME=VALUE")]
        header: Vec<String>,
        /// Working directory for a stdio server.
        #[arg(long = "server-cwd", value_name = "DIR")]
        server_cwd: Option<String>,
        /// Seconds to wait for one call.
        #[arg(long)]
        timeout: Option<f64>,
        /// Write the entry but do not connect it.
        #[arg(long)]
        disabled: bool,
    },
    /// Remove an MCP server from the config.
    Remove { name: String },
    /// Connect once and report the tools found.
    Test {
        name: String,
        /// Also print the raw tool schemas.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum PluginsAction {
    /// List plugins (the default).
    List,
    /// Enable a plugin.
    Enable { name: String },
    /// Disable a plugin.
    Disable { name: String },
    /// Install a plugin from a local directory.
    Install {
        source: String,
        #[arg(long)]
        force: bool,
    },
    /// Remove a user-installed plugin.
    Remove { name: String },
    /// What a plugin is, and where it came from.
    Info { name: String },
    /// Start a plugin from a small working one.
    New {
        name: String,
        /// One line for plugin.yaml.
        #[arg(long, default_value = "")]
        description: String,
        /// Where to create it (default: the plugins directory).
        #[arg(long, default_value = "")]
        dir: String,
    },
    /// Read a plugin the way loading would, registering nothing.
    Check {
        /// A plugin's name, or its directory.
        target: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum HooksAction {
    /// Show configured hooks and whether each is approved (the default).
    List,
    /// Approve the pending hooks so they run.
    Approve {
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Withdraw approval.
    Revoke {
        /// The hook command, exactly as configured.
        #[arg(value_name = "COMMAND")]
        hook_command: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Run the hooks for an event with a sample payload.
    Test {
        event: String,
        /// Tool name in the sample payload.
        #[arg(long, default_value = "terminal")]
        tool: String,
        /// Tool arguments as JSON.
        #[arg(long, default_value = r#"{"command": "echo hello"}"#)]
        input: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum SkillsAction {
    /// List the skills, disabled ones included (the default).
    List,
    /// Rank the installed skills against a few words.
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Print a skill, or one of its files.
    View {
        name: String,
        /// A supporting file instead of SKILL.md, e.g. references/api.md.
        file: Option<String>,
    },
}

fn quoted(text: &str) -> String {
    format!("'{text}'")
}

// ── mcp ──────────────────────────────────────────────────────────────────────────────────

fn valid_server_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `--args "a b"` or repeated `--args a --args b` both become a flat list.
pub fn split_args(values: &[String]) -> Vec<String> {
    values.iter().flat_map(|v| v.split_whitespace().map(str::to_string)).collect()
}

pub fn parse_headers(pairs: &[String]) -> anyhow::Result<serde_json::Map<String, Value>> {
    let mut headers = serde_json::Map::new();
    for pair in pairs {
        let (header, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (header, value) = (header.trim(), value.trim());
        if header.is_empty() || value.is_empty() {
            anyhow::bail!("invalid --header {}: write it as NAME=VALUE", quoted(pair));
        }
        headers.insert(header.to_string(), json!(value));
    }
    Ok(headers)
}

fn configured(config: &Config) -> serde_json::Map<String, Value> {
    match config.get_json("mcp_servers") {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

fn write_servers(paths: &Paths, f: impl FnOnce(&mut serde_json::Map<String, Value>)) -> anyhow::Result<()> {
    let mut failure = None;
    Config::update_file(&paths.config_file(), |c| {
        let mut servers = configured(c);
        f(&mut servers);
        match serde_yaml::to_value(Value::Object(servers)) {
            Ok(v) => c.set("mcp_servers", v),
            Err(e) => failure = Some(e),
        }
    })?;
    match failure {
        Some(e) => Err(e.into()),
        None => Ok(()),
    }
}

pub async fn mcp(
    paths: &Paths,
    config: Config,
    global: &GlobalArgs,
    action: Option<McpAction>,
) -> anyhow::Result<i32> {
    match action.unwrap_or(McpAction::List) {
        McpAction::List => Ok(mcp_list(paths, &config)),
        McpAction::Serve { timeout, cancel_grace, transport, host, port } => {
            let options = clite_mcp_server::ServeOptions {
                cwd: global.cwd.clone(),
                max_turns: global.max_turns,
                provider: global.provider.clone(),
                model: global.model.clone(),
                overrides: clite_mcp_server::Overrides { transport, timeout, cancel_grace, host, port },
            };
            clite_mcp_server::serve(paths.clone(), config, options).await?;
            Ok(0)
        }
        McpAction::Add { name, command, args, url, header, server_cwd, timeout, disabled } => {
            if !valid_server_name(&name) {
                anyhow::bail!("invalid server name {}: use letters, digits, '-' and '_'", quoted(&name));
            }
            if url.is_some() == command.is_some() {
                anyhow::bail!(
                    "give exactly one of --command (a local process) or --url (a remote HTTP endpoint)"
                );
            }
            let mut spec = serde_json::Map::new();
            if let Some(url) = &url {
                spec.insert("url".into(), json!(url));
            } else if let Some(command) = &command {
                spec.insert("command".into(), json!(command));
                if !args.is_empty() || server_cwd.is_some() {
                    spec.insert("args".into(), json!(split_args(&args)));
                }
                if let Some(cwd) = &server_cwd {
                    spec.insert("cwd".into(), json!(cwd));
                }
            }
            let headers = parse_headers(&header)?;
            if !headers.is_empty() {
                spec.insert("headers".into(), Value::Object(headers.clone()));
            }
            if let Some(t) = timeout.filter(|t| *t > 0.0) {
                spec.insert("timeout".into(), json!(t));
            }
            if disabled {
                spec.insert("enabled".into(), json!(false));
            }
            write_servers(paths, |servers| {
                servers.insert(name.clone(), Value::Object(spec));
            })?;
            let transport = match (&url, &command) {
                (Some(url), _) => format!("url {url}"),
                (_, Some(command)) => format!("command {command}"),
                _ => String::new(),
            };
            println!("Added MCP server {} ({transport}).", quoted(&name));
            if !headers.is_empty()
                && clite_ext::mcp::build_headers(paths, &json!({"headers": headers}), "check", false).is_err()
            {
                eprintln!(
                    "Note: a header references a variable that is not set in .env yet. Add it to .env, \
                     then `clite-rust mcp test` will connect."
                );
            }
            println!("Check it with `clite-rust mcp test {name}`; new sessions will pick it up.");
            Ok(0)
        }
        McpAction::Remove { name } => {
            let mut removed = false;
            write_servers(paths, |servers| removed = servers.remove(&name).is_some())?;
            if !removed {
                println!("No MCP server named {} in the config.", quoted(&name));
                return Ok(1);
            }
            println!("Removed MCP server {}. It stops being connected in new sessions.", quoted(&name));
            Ok(0)
        }
        McpAction::Test { name, json } => mcp_test(paths, &config, &name, json).await,
    }
}

fn mcp_list(paths: &Paths, config: &Config) -> i32 {
    let servers = configured(config);
    if servers.is_empty() {
        println!("No MCP servers are configured. Add one with `clite-rust mcp add --help`.");
        return 0;
    }
    let live = clite_ext::mcp::mcp_servers_snapshot(paths);
    for (name, spec) in &servers {
        let Some(spec) = spec.as_object() else { continue };
        let text = |k: &str| spec.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let target = text("url").or(text("command")).unwrap_or("(no command or url)");
        let enabled =
            if spec.get("enabled").is_some_and(|v| v == &json!(false)) { "  [disabled]" } else { "" };
        let included =
            spec.get("tools").and_then(|t| t.get("include")).and_then(Value::as_array).map_or(0, Vec::len);
        let status = match live.iter().find(|s| &s.name == name) {
            Some(s) if s.alive => format!("{} tools live", s.tools.len()),
            Some(_) => "down".into(),
            None => "not started".into(),
        };
        let transport = if text("url").is_some() { "http" } else { "stdio" };
        let restricted =
            if included > 0 { format!("  (restricted to {included} tools)") } else { String::new() };
        println!("{name:<16} {transport:<6} {status:<12} {target}{restricted}{enabled}");
    }
    println!("\nTest one with `clite-rust mcp test <name>`, remove it with `clite-rust mcp remove <name>`.");
    0
}

async fn mcp_test(paths: &Paths, config: &Config, name: &str, raw: bool) -> anyhow::Result<i32> {
    let Some(Value::Object(spec)) = configured(config).get(name).cloned() else {
        println!("No MCP server named {} in the config. `clite-rust mcp list` shows them.", quoted(name));
        return Ok(1);
    };
    let mut spec = spec;
    spec.insert("enabled".into(), json!(true));
    let server = McpServer::new(name, Value::Object(spec), paths, config);
    if let Err(e) = server.start().await {
        eprintln!("{name}: could not connect: {}", e.0);
        server.stop();
        return Ok(1);
    }
    println!("{name}: connected ({})", if server.is_http() { "http" } else { "stdio" });
    let info = server.server_info();
    if !info.is_empty() {
        let field = |k: &str| info.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let name = if field("name").is_empty() { "?".to_string() } else { field("name") };
        println!("{}", format!("  server: {name} {}", field("version")).trim_end());
    }
    let tools = server.tools();
    let names: Vec<String> = tools.iter().map(|t| t["name"].as_str().unwrap_or("").to_string()).collect();
    println!(
        "  tools ({}): {}",
        names.len(),
        if names.is_empty() { "none".into() } else { names.join(", ") }
    );
    let resources = server.resources();
    if !resources.is_empty() {
        let uris: Vec<String> =
            resources.iter().map(|r| r["uri"].as_str().unwrap_or("").to_string()).collect();
        println!("  resources ({}): {}", uris.len(), uris.join(", "));
    }
    let prompts = server.prompts();
    if !prompts.is_empty() {
        let commands: Vec<String> = prompts.iter().map(|p| p.command()).collect();
        println!("  prompts ({}): {}", commands.len(), commands.join(", "));
    }
    if raw {
        let dump = json!({
            "tools": tools,
            "resources": resources,
            "prompts": prompts.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&dump)?);
    }
    server.stop();
    Ok(0)
}

// ── plugins ──────────────────────────────────────────────────────────────────────────────

fn plugin_cwd(global: &GlobalArgs) -> PathBuf {
    global.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default()
}

fn describe_plugin(info: &plugins::PluginInfo) -> Vec<String> {
    let m = &info.manifest;
    let kind = if m.category.is_empty() { m.kind.clone() } else { format!("{} ({})", m.kind, m.category) };
    let mut lines = vec![
        format!("{:<12} {}", "name", info.name()),
        format!("{:<12} {}", "version", m.version),
        format!("{:<12} {kind}", "kind"),
        format!("{:<12} {} ({})", "source", info.source, info.path.display()),
        format!(
            "{:<12} {}{}",
            "status",
            info.status,
            if info.error.is_empty() { String::new() } else { format!(" ({})", info.error) }
        ),
        format!("{:<12} {}", "description", if m.description.is_empty() { "-" } else { &m.description }),
    ];
    if !m.requires_env.is_empty() {
        lines.push(format!("{:<12} {} (in .env)", "requires", m.requires_env.join(", ")));
    }
    for dep in &m.pip_dependencies {
        lines.push(format!(
            "{:<12} pip install {dep}   (a Python dependency; this version does not run Python plugin code)",
            "dependency"
        ));
    }
    if !m.provides_hooks.is_empty() {
        lines.push(format!("{:<12} {}", "hooks", m.provides_hooks.join(", ")));
    }
    let shell: Vec<String> = info.hooks().iter().map(|h| h.describe()).collect();
    lines.extend(shell.into_iter().map(|h| format!("{:<12} {h}", "shell hook")));
    if let Some(dir) = info.skills_dir() {
        lines.push(format!("{:<12} {}", "skills", dir.display()));
    }
    lines
}

pub fn plugins(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    action: Option<PluginsAction>,
) -> anyhow::Result<i32> {
    let cwd = plugin_cwd(global);
    match action.unwrap_or(PluginsAction::List) {
        PluginsAction::List => {
            let list = plugins::load_all(paths, config, &cwd);
            if list.is_empty() {
                println!("No plugins found.");
                return Ok(0);
            }
            for info in list {
                let note = if info.error.is_empty() { &info.manifest.description } else { &info.error };
                println!(
                    "{:<12} {:<20} {:<8} {:<15} {:<8} {note}",
                    info.status,
                    info.name(),
                    info.manifest.version,
                    info.manifest.kind,
                    info.source
                );
            }
            Ok(0)
        }
        PluginsAction::Enable { name } => toggle(paths, &cwd, &name, true),
        PluginsAction::Disable { name } => toggle(paths, &cwd, &name, false),
        PluginsAction::Install { source, force } => match plugins::install_plugin(paths, &source, force) {
            Ok(info) => {
                println!("Installed {} {} into {}", info.name(), info.manifest.version, info.path.display());
                println!("Review it, then enable it with: clite-rust plugins enable {}", info.name());
                Ok(0)
            }
            Err(e) => {
                println!("Not installed: {e}");
                Ok(1)
            }
        },
        PluginsAction::Remove { name } => {
            if !plugins::remove_plugin(paths, &name) {
                println!("No user-installed plugin named {}.", quoted(&name));
                return Ok(1);
            }
            println!("Removed {name}.");
            Ok(0)
        }
        PluginsAction::Info { name } => match plugins::discover(paths, &cwd).get(&name) {
            Some(info) => {
                for line in describe_plugin(info) {
                    println!("{line}");
                }
                Ok(0)
            }
            None => {
                println!("No plugin named {} is installed.", quoted(&name));
                Ok(1)
            }
        },
        PluginsAction::New { name, description, dir } => {
            let directory = (!dir.is_empty()).then(|| expand_home(&dir));
            match plugins::new_plugin(paths, &name, &description, directory.as_deref()) {
                Ok(path) => {
                    println!("Created {}", path.display());
                    let shown = if directory.is_some() {
                        path.display().to_string()
                    } else {
                        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                    };
                    println!("Check it:  clite-rust plugins check {shown}");
                    if directory.is_none() {
                        println!("Enable it: clite-rust plugins enable {shown}");
                    }
                    println!(
                        "Its hooks are shell commands in plugin.yaml; enabling the plugin approves them."
                    );
                    Ok(0)
                }
                Err(e) => {
                    println!("Not created: {e}");
                    Ok(1)
                }
            }
        }
        PluginsAction::Check { target } => {
            let mut dir = expand_home(&target);
            if !dir.join("plugin.yaml").is_file() {
                match plugins::discover(paths, &cwd).get(&target) {
                    Some(info) => dir = info.path.clone(),
                    None => {
                        println!("No plugin directory or installed plugin named {}.", quoted(&target));
                        return Ok(1);
                    }
                }
            }
            let report = plugins::check_plugin(&dir);
            if let Some(m) = &report.manifest {
                println!(
                    "{:<8} {} {} ({}) at {}",
                    "plugin",
                    m.name,
                    m.version,
                    m.kind,
                    report.path.display()
                );
            }
            if !report.added.is_empty() {
                println!("{:<8} {}", "adds", report.added.join(", "));
            }
            for (label, lines) in [("error", &report.errors), ("warning", &report.warnings)] {
                for line in lines {
                    println!("{label:<8} {line}");
                }
            }
            if report.ok() {
                println!("No errors.");
                Ok(0)
            } else {
                println!("{} error(s): it would not load as written.", report.errors.len());
                Ok(1)
            }
        }
    }
}

fn expand_home(text: &str) -> PathBuf {
    match text.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(text)),
        None => PathBuf::from(text),
    }
}

fn toggle(paths: &Paths, cwd: &Path, name: &str, enabled: bool) -> anyhow::Result<i32> {
    if !plugins::discover(paths, cwd).contains_key(name) {
        println!("No plugin named {}. `clite-rust plugins list` shows what is installed.", quoted(name));
        return Ok(1);
    }
    plugins::set_plugin_enabled(paths, name, enabled)?;
    let config = Config::load(&paths.config_file())?;
    let list = plugins::load_all(paths, &config, cwd);
    let Some(info) = list.iter().find(|p| p.name() == name) else { return Ok(1) };
    let suffix = if info.error.is_empty() { String::new() } else { format!(" ({})", info.error) };
    println!("{name}: {}{suffix}", info.status);
    Ok(if info.status == "loaded" || info.status == "disabled" { 0 } else { 1 })
}

// ── hooks ────────────────────────────────────────────────────────────────────────────────

fn describe_hook(hook: &plugins::ShellHook) -> String {
    let mut details = vec![format!("timeout {}s", plugins::shell_hooks::fmt_g(hook.timeout))];
    if !hook.matcher.is_empty() {
        details.insert(0, format!("tools matching /{}/", hook.matcher));
    }
    if hook.fail_closed {
        details.push("fail closed".into());
    }
    format!("{:<22} {}  ({})", hook.event, hook.command, details.join(", "))
}

pub fn hooks(paths: &Paths, config: &Config, action: Option<HooksAction>) -> anyhow::Result<i32> {
    let configured = plugins::configured_hooks(config);
    match action.unwrap_or(HooksAction::List) {
        HooksAction::List => {
            if configured.is_empty() {
                println!(
                    "No shell hooks are configured. Add them under `hooks:` in config.yaml (see `clite-rust config path`)."
                );
                return Ok(0);
            }
            for hook in &configured {
                let state = if plugins::is_approved(paths, hook) { "approved" } else { "PENDING " };
                println!("{state:<9} {}", describe_hook(hook));
            }
            if configured.iter().any(|h| !plugins::is_approved(paths, h)) {
                println!(
                    "\nPending hooks do not run. Read each command, then approve them with: clite-rust hooks approve"
                );
            }
            Ok(0)
        }
        HooksAction::Approve { yes } => {
            let pending: Vec<plugins::ShellHook> =
                configured.into_iter().filter(|h| !plugins::is_approved(paths, h)).collect();
            if pending.is_empty() {
                println!("Nothing to approve.");
                return Ok(0);
            }
            println!("These commands will run with your permissions, outside the command-approval prompt:\n");
            for hook in &pending {
                println!("  {}", describe_hook(hook));
            }
            if !yes {
                if !std::io::stdin().is_terminal() {
                    println!(
                        "\nNot approved: re-run with --yes, or run this command in a terminal to confirm."
                    );
                    return Ok(1);
                }
                print!("\nApprove {} hook(s)? [y/N] ", pending.len());
                std::io::stdout().flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                    println!("Nothing was approved.");
                    return Ok(1);
                }
            }
            let count = plugins::approve_hooks(paths, &pending)?;
            println!("\nApproved {count} hook(s). They take effect in new sessions (or after /reload).");
            Ok(0)
        }
        HooksAction::Revoke { hook_command, all } => {
            if !all && hook_command.is_none() {
                println!("Say which command to revoke, or use --all.");
                return Ok(2);
            }
            let removed = plugins::revoke_hooks(paths, if all { None } else { hook_command.as_deref() })?;
            if removed > 0 {
                println!("Revoked {removed} approval(s).");
            } else {
                println!("No matching approval.");
            }
            Ok(0)
        }
        HooksAction::Test { event, tool, input } => {
            let hooks: Vec<&plugins::ShellHook> = configured.iter().filter(|h| h.event == event).collect();
            if hooks.is_empty() {
                println!("No hooks are configured for {event}.");
                return Ok(1);
            }
            let args: Value = serde_json::from_str(&input)
                .map_err(|e| anyhow::anyhow!("--input is not valid JSON: {e}"))?;
            let payload = clite_core::hooks::hook_args([
                ("session_id", json!("hook-test")),
                ("tool_name", json!(tool)),
                ("args", args),
            ]);
            for hook in hooks {
                println!("$ {}", hook.command);
                if !hook.matcher.is_empty() && !hook.matches_tool(Some(&tool)) {
                    println!("  skipped: /{}/ does not match tool {}", hook.matcher, quoted(&tool));
                    continue;
                }
                let run = plugins::run_hook(hook, &payload);
                if !run.error.is_empty() {
                    println!("  error: {}", run.error);
                } else {
                    let code = run.exit_code.map_or("?".to_string(), |c| c.to_string());
                    println!("  exit {code} in {:.2}s", run.seconds);
                    for (label, text) in [("stdout", &run.stdout), ("stderr", &run.stderr)] {
                        let text = text.trim();
                        if !text.is_empty() {
                            println!("  {label}: {}", text.chars().take(500).collect::<String>());
                        }
                    }
                }
                match plugins::evaluate(hook, &run) {
                    Some(effect) => println!("  result: {effect}"),
                    None => println!("  result: no effect"),
                }
            }
            Ok(0)
        }
    }
}

// ── skills ───────────────────────────────────────────────────────────────────────────────

pub fn skills(paths: &Paths, config: &Config, global: &GlobalArgs, action: Option<SkillsAction>) -> i32 {
    use clite_tools::tools::skills::{discover_skills, linked_files, read_skill_file, search_skills};
    let cwd = plugin_cwd(global);
    let all = discover_skills(&cwd, paths, config, true, true);
    let line = |s: &clite_tools::tools::skills::Skill| {
        let category = if s.category.is_empty() { "general" } else { &s.category };
        let description: String = s.description.chars().take(70).collect();
        format!("{:<30} {:<9} {category:<22} {description}", s.name, s.tier)
    };
    match action.unwrap_or(SkillsAction::List) {
        SkillsAction::List => {
            if all.is_empty() {
                println!("No skills installed.");
            }
            all.iter().for_each(|s| println!("{}", line(s)));
            0
        }
        SkillsAction::Search { query, limit } => {
            let found = search_skills(&all, &query, limit.clamp(1, 50));
            if found.is_empty() {
                println!("Nothing matches {}.", quoted(&query));
                return 1;
            }
            found.iter().for_each(|i| println!("{}", line(&all[*i])));
            0
        }
        SkillsAction::View { name, file } => {
            let Some(skill) = all.iter().find(|s| s.name == name) else {
                println!("No skill named {}.", quoted(&name));
                return 1;
            };
            match read_skill_file(skill, file.as_deref()) {
                Ok(text) => {
                    println!("# {} ({}) — {}\n", skill.name, skill.tier, skill.directory.display());
                    println!("{text}");
                    if file.is_none() {
                        for (kind, files) in linked_files(skill) {
                            println!("\n{kind}: {}", files.join(", "));
                        }
                    }
                    0
                }
                Err(e) => {
                    println!("{e}");
                    1
                }
            }
        }
    }
}
