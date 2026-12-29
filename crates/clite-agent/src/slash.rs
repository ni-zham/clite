//! Slash commands (port of `runtime/commands.py` + `runtime/slash.py`). Handlers return
//! text and never print: the same handler serves the TUI and the CLI.

use std::path::PathBuf;

use clite_core::{Message, PermissionMode, Role};
use clite_state::MemoryTarget;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::Compression;
use crate::messages::{clip, is_internal, user_visible_text};
use crate::runtime::{Runtime, SlashAction, SlashCommandInfo, SlashResult};

const fn cmd(
    name: &'static str,
    aliases: &'static [&'static str],
    args_hint: &'static str,
    help: &'static str,
    busy_allowed: bool,
) -> SlashCommandInfo {
    SlashCommandInfo { name, aliases, args_hint, help, busy_allowed }
}

pub const TOOL_PROGRESS_LEVELS: [&str; 5] = ["off", "new", "all", "verbose", "message"];
pub const REASONING_EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Every command. `busy_allowed` follows Python's `BUSY_ALLOW` policy exactly.
pub static COMMANDS: &[SlashCommandInfo] = &[
    // Session
    cmd("new", &["reset"], "", "Start a fresh session", false),
    cmd("image", &["attach"], "<path>", "Attach a picture or a PDF to your next message", false),
    cmd("retry", &[], "", "Remove the last exchange and send your last message again", false),
    cmd("undo", &[], "", "Remove the last exchange", false),
    cmd("history", &[], "[count]", "Show the conversation so far", false),
    cmd("title", &[], "[title]", "Show or set the session title", false),
    cmd("sessions", &[], "[count]", "List recent sessions", false),
    cmd("resume", &[], "<id | title>", "Switch to an earlier session", false),
    cmd("branch", &[], "[title]", "Copy this conversation into a new session", false),
    cmd("queue", &[], "<text>", "Queue a message to run after the running turn", true),
    cmd("export", &[], "[path]", "Save the transcript as Markdown or JSON", false),
    cmd("pin", &[], "", "Mark this session so it is never pruned", false),
    cmd("archive", &[], "", "Hide this session from the session list", false),
    cmd("compress", &[], "[focus]", "Summarise older turns to free context", false),
    cmd("rollback", &[], "[turns]", "Undo the files the agent changed in the last turn(s)", false),
    cmd("checkpoints", &[], "", "List the file checkpoints kept for this session", false),
    cmd("stop", &[], "", "Interrupt the running turn", true),
    cmd("steer", &[], "<text>", "Guide the running turn without interrupting it", true),
    cmd("goal", &["goals"], "[target | stop]", "Keep working until a target is met", true),
    cmd("quit", &["exit", "q"], "", "Exit", true),
    cmd("clear", &[], "", "Clear the screen", true),
    // Configuration
    cmd("model", &[], "[provider:model] [--global]", "Show or switch the model", false),
    cmd("provider", &[], "", "List model providers and whether they are configured", false),
    cmd(
        "reasoning",
        &[],
        "[none|minimal|low|medium|high|xhigh|max]",
        "Show or set the reasoning effort",
        false,
    ),
    cmd("yolo", &[], "", "Bypass needs the start flag; see /mode", false),
    cmd(
        "mode",
        &["permissions"],
        "[normal|accept-edits|plan|auto]",
        "Show or switch the permission mode (Shift+Tab cycles)",
        true,
    ),
    cmd("config", &[], "[key]", "Show a setting or the config file path", false),
    cmd(
        "pentest",
        &["scope"],
        "[show|on|off|add|remove|owner|authorization|expires|notes|clear]",
        "Show or set the authorized penetration-testing scope",
        false,
    ),
    cmd("profile", &[], "", "Show the active profile and list the others", false),
    cmd(
        "backup",
        &["backups"],
        "[now | list | restore <n> [--yes] | logout]",
        "Back up the settings to Google Drive, list the backups, or restore one",
        false,
    ),
    cmd("reload", &[], "", "Reload config and plugins", false),
    cmd(
        "verbose",
        &["tool_progress"],
        "[off|new|all|verbose|message]",
        "Set how much tool progress is shown",
        false,
    ),
    // Tools & Skills
    cmd("skills", &[], "[filter]", "List skills", false),
    cmd("memory", &[], "", "Show what is in persistent memory", false),
    cmd("hosts", &[], "", "List the machines the terminal can reach over SSH", false),
    cmd("plugins", &[], "", "List plugins and their status", false),
    cmd("hooks", &[], "", "List shell hooks and which await approval", false),
    cmd("mcp", &[], "[name]", "Show the status of the MCP servers", false),
    // Info
    cmd("help", &["?"], "", "List commands", true),
    cmd("status", &[], "", "Show model, session and context usage", true),
    cmd("context", &[], "", "Break down the context window: prompt tiers, tools, history", false),
    cmd("usage", &[], "", "Show token usage for this session", true),
    cmd("insights", &[], "[days]", "Show usage insights, tokens and costs", false),
    cmd("tasks", &[], "", "Show this session's todo list", true),
    cmd("copy", &[], "", "Copy the last answer to the clipboard", false),
    cmd("debug", &[], "", "Show prompt and context internals", false),
];

fn category(name: &str) -> &'static str {
    match name {
        "model" | "provider" | "reasoning" | "mode" | "config" | "pentest" | "profile" | "backup"
        | "verbose" | "reload" => "Configuration",
        "skills" | "memory" | "plugins" | "hooks" | "mcp" | "hosts" => "Tools & Skills",
        "help" | "status" | "context" | "usage" | "insights" | "tasks" | "copy" | "debug" => "Info",
        _ => "Session",
    }
}

pub fn resolve(name: &str) -> Option<&'static SlashCommandInfo> {
    let name = name.trim_start_matches('/').to_lowercase();
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name.as_str()))
}

/// `("name", "args")`; empty name when the line is not a command.
pub fn split_command(text: &str) -> (String, String) {
    let stripped = text.trim();
    let mut chars = stripped.chars();
    if chars.next() != Some('/') {
        return (String::new(), stripped.to_string());
    }
    match chars.next() {
        None | Some('/') | Some(' ') => return (String::new(), stripped.to_string()),
        _ => {}
    }
    let body = &stripped[1..];
    match body.split_once(char::is_whitespace) {
        Some((head, rest)) => (head.to_lowercase(), rest.trim().to_string()),
        None => (body.to_lowercase(), String::new()),
    }
}

fn ok(text: impl Into<String>) -> SlashResult {
    SlashResult { text: text.into(), ..Default::default() }
}

fn err(text: impl Into<String>) -> SlashResult {
    SlashResult { text: text.into(), is_error: true, ..Default::default() }
}

fn with_action(text: impl Into<String>, action: SlashAction) -> SlashResult {
    SlashResult { text: text.into(), action: Some(action), ..Default::default() }
}

fn when(ts: f64) -> String {
    if ts <= 0.0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub async fn dispatch(rt: &Runtime, line: &str) -> SlashResult {
    let (name, args) = split_command(line);
    if name.is_empty() {
        return err("Not a command.");
    }
    let Some(command) = resolve(&name) else {
        if !rt.is_busy()
            && let Some(result) = crate::ext::run_mcp_prompt(rt, &name, &args).await
        {
            return result;
        }
        return err(format!("Unknown command: /{name}. Type /help to list commands."));
    };
    let args = args.as_str();
    let busy = || {
        err(format!(
            "/{} can't run while the agent is working. Wait for the turn to finish, or /stop it first.",
            command.name
        ))
    };
    if rt.is_busy() && !command.busy_allowed {
        return busy();
    }
    let mut _conversation = None;
    if changes_conversation(command.name, args) {
        _conversation = rt.hold_conversation().await;
        if _conversation.is_none() {
            return if rt.is_busy() {
                busy()
            } else {
                err(format!(
                    "/{} has to wait: another command is still working on this conversation.",
                    command.name
                ))
            };
        }
    }
    match command.name {
        "new" => handle_new(rt),
        "image" => handle_image(rt, args),
        "retry" => handle_retry(rt),
        "undo" => handle_undo(rt),
        "history" => handle_history(rt, args),
        "title" => handle_title(rt, args),
        "sessions" => handle_sessions(rt, args),
        "resume" => handle_resume(rt, args),
        "branch" => handle_branch(rt, args),
        "queue" => handle_queue(rt, args),
        "steer" => handle_steer(rt, args),
        "export" => handle_export(rt, args),
        "pin" => handle_flag(rt, true),
        "archive" => handle_flag(rt, false),
        "compress" => handle_compress(rt, args).await,
        "stop" => handle_stop(rt),
        "rollback" => handle_rollback(rt, args).await,
        "checkpoints" => handle_checkpoints(rt),
        "goal" => handle_goal(rt, args),
        "quit" => with_action("Goodbye.", SlashAction::Quit),
        "clear" => with_action("", SlashAction::Clear),
        "model" => handle_model(rt, args),
        "provider" => handle_provider(rt),
        "reasoning" => handle_reasoning(rt, args),
        "mode" => handle_mode(rt, args),
        "config" => handle_config(rt, args),
        "pentest" => handle_pentest(rt, args),
        "profile" => handle_profile(rt),
        "backup" => crate::backup::handle(rt, args).await,
        "verbose" => handle_verbose(rt, args),
        "skills" => handle_skills(rt, args),
        "memory" => handle_memory(rt),
        "hosts" => handle_hosts(rt),
        "plugins" => crate::ext::handle_plugins(rt),
        "hooks" => crate::ext::handle_hooks(rt),
        "mcp" => crate::ext::handle_mcp(rt, args),
        "reload" => crate::ext::handle_reload(rt),
        "help" => handle_help(),
        "status" => handle_status(rt),
        "context" => handle_context(rt),
        "usage" => handle_usage(rt),
        "insights" => handle_insights(rt, args),
        "tasks" => handle_tasks(rt),
        "copy" => handle_copy(rt),
        "debug" => handle_debug(rt),
        "yolo" => err(crate::runtime::BYPASS_NEEDS_FLAG),
        other => err(format!("Unknown command: /{other}. Type /help to list commands.")),
    }
}

/// Whether a command changes the conversation (or what it runs on), so that neither a turn nor
/// another such command may work on it meanwhile.
fn changes_conversation(name: &str, args: &str) -> bool {
    match name {
        "new" | "retry" | "undo" | "branch" | "pin" | "archive" | "compress" | "rollback" | "reload" => true,
        // Without an argument they only show something.
        "title" | "resume" | "model" | "reasoning" => !args.trim().is_empty(),
        _ => false,
    }
}

// ── session ──────────────────────────────────────────────────────────────────────────────

fn handle_new(rt: &Runtime) -> SlashResult {
    rt.pending_images.lock().unwrap().clear();
    crate::ext::fire_detached(
        &rt.paths().home,
        "on_session_reset",
        vec![("session_id", json!(rt.session_id())), ("platform", json!(rt.platform()))],
    );
    let agent = rt.replace_agent(None);
    SlashResult {
        text: "Started a new session.".into(),
        action: Some(SlashAction::NewSession),
        data: json!({"session_id": agent.session_id}),
        is_error: false,
    }
}

fn handle_image(rt: &Runtime, args: &str) -> SlashResult {
    let stripped = args.trim();
    if stripped.is_empty() {
        return ok("Usage: /image <path> [prompt]. A picture or a PDF; it is attached to your next message.");
    }
    let (path, caption) = match stripped.chars().next() {
        Some(q @ ('"' | '\'')) => match stripped[1..].find(q) {
            Some(end) => (&stripped[1..1 + end], stripped[2 + end..].trim()),
            None => (stripped, ""),
        },
        _ => match stripped.split_once(char::is_whitespace) {
            Some((p, c)) => (p, c.trim()),
            None => (stripped, ""),
        },
    };
    match rt.queue_image(path) {
        Err(e) => err(format!("Could not attach {path:?}: {e}")),
        Ok(_) if !caption.is_empty() => with_action(caption, SlashAction::Submit(caption.to_string())),
        Ok(queued) => ok(format!("{queued}. Now send your message.")),
    }
}

fn handle_retry(rt: &Runtime) -> SlashResult {
    match rt.agent().undo() {
        None => ok("Nothing to retry."),
        Some(text) => with_action(text.clone(), SlashAction::Submit(text)),
    }
}

fn handle_undo(rt: &Runtime) -> SlashResult {
    match rt.agent().undo() {
        None => ok("Nothing to undo."),
        Some(text) => ok(format!("Removed the last exchange (your message was: {})", clip(&text, 80))),
    }
}

fn history_lines(messages: &[Message], count: usize) -> Vec<String> {
    let visible: Vec<&Message> =
        messages.iter().filter(|m| !is_internal(m) && m.role != Role::System).collect();
    let start = visible.len().saturating_sub(count);
    visible[start..]
        .iter()
        .map(|m| {
            if m.role == Role::Tool {
                return format!("  [tool {}] {}", m.name.as_deref().unwrap_or(""), clip(m.text(), 100));
            }
            let mut text = user_visible_text(m);
            let calls: Vec<&str> = m.tool_calls.iter().map(|c| c.name.as_str()).collect();
            if !calls.is_empty() {
                text = format!("{text} [calls: {}]", calls.join(", ")).trim().to_string();
            }
            format!("{}: {}", m.role.as_str(), clip(&text, 200))
        })
        .collect()
}

fn handle_history(rt: &Runtime, args: &str) -> SlashResult {
    let count = args.trim().parse::<usize>().unwrap_or(20);
    let lines = history_lines(&rt.agent().messages(), count);
    if lines.is_empty() { ok("The conversation is empty.") } else { ok(lines.join("\n")) }
}

fn handle_title(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    if args.trim().is_empty() {
        let title = agent.title();
        return if title.is_empty() {
            ok("This session has no title yet. Set one with /title <text>.")
        } else {
            ok(format!("Title: {title}"))
        };
    }
    let stored = agent.set_title(args);
    SlashResult { text: format!("Title set: {stored}"), data: json!({"title": stored}), ..Default::default() }
}

fn sessions_data(rt: &Runtime, count: usize) -> (Vec<String>, Value) {
    let current = rt.session_id();
    let rows = rt.recent_sessions(count);
    let lines = rows
        .iter()
        .map(|row| {
            let marker = if row.id == current { "*" } else { " " };
            format!(
                "{marker} {}  {}  {:<8} {:>4} msgs  {}",
                row.id,
                when(if row.updated_at > 0.0 { row.updated_at } else { row.created_at }),
                row.source,
                row.message_count,
                clip(&row.title, 50)
            )
        })
        .collect();
    let data = Value::Array(
        rows.iter()
            .map(|r| {
                json!({
                    "id": r.id, "title": r.title, "source": r.source, "model": r.model,
                    "updated_at": r.updated_at, "message_count": r.message_count,
                    "pinned": r.pinned, "current": r.id == current,
                })
            })
            .collect(),
    );
    (lines, json!({"sessions": data}))
}

fn handle_sessions(rt: &Runtime, args: &str) -> SlashResult {
    let count = args.trim().parse::<usize>().unwrap_or(15);
    let (lines, data) = sessions_data(rt, count);
    if lines.is_empty() {
        return SlashResult { text: "No sessions yet.".into(), data, ..Default::default() };
    }
    SlashResult {
        text: lines.join("\n") + "\n\nResume one with /resume <id or title>.",
        data,
        ..Default::default()
    }
}

fn handle_resume(rt: &Runtime, args: &str) -> SlashResult {
    let needle = args.trim();
    if needle.is_empty() {
        return handle_sessions(rt, "");
    }
    let Some(store) = rt.store.clone() else { return err("There is no session store in this run.") };
    let id = match store.resolve_session(needle) {
        Ok(Some(id)) => id,
        Ok(None) => {
            return err(format!(
                "No session matches {needle:?} (use a full id, a unique id prefix, or the exact title)."
            ));
        }
        Err(e) => return err(format!("Could not look sessions up: {e}")),
    };
    rt.pending_images.lock().unwrap().clear();
    let agent = rt.replace_agent(Some(id.clone()));
    let title = agent.title();
    SlashResult {
        text: format!(
            "Resumed {id} ({} messages){}",
            agent.message_count(),
            if title.is_empty() { String::new() } else { format!(": {title}") }
        ),
        action: Some(SlashAction::Resumed),
        data: json!({"session_id": id}),
        is_error: false,
    }
}

fn handle_branch(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    let messages = agent.messages();
    if messages.is_empty() {
        return ok("Nothing to branch yet. Send a message first.");
    }
    let Some(store) = rt.store.clone() else { return err("There is no session store in this run.") };
    agent.ensure_session();
    let new_id = crate::agent::new_session_id();
    let base = if args.trim().is_empty() {
        let t = agent.title();
        format!("{} (branch)", if t.is_empty() { "branch".to_string() } else { t })
    } else {
        args.trim().to_string()
    };
    let copied: Vec<Message> = messages
        .into_iter()
        .map(|mut m| {
            m.provider_data = None;
            m
        })
        .collect();
    let result = store
        .create_session(&new_id, &rt.platform(), &agent.route().model, Some(&agent.session_id))
        .and_then(|_| store.append_messages(&new_id, &copied))
        .and_then(|_| store.set_title(&new_id, &base));
    if let Err(e) = result {
        return err(format!("Could not branch: {e}"));
    }
    let branched = rt.replace_agent(Some(new_id.clone()));
    SlashResult {
        text: format!("Branched into {new_id} ({} messages copied: {base}).", branched.message_count()),
        action: Some(SlashAction::Resumed),
        data: json!({"session_id": new_id}),
        is_error: false,
    }
}

const NOTHING_RUNS: &str = "Nothing is running. Send it as a normal message instead.";

fn handle_steer(rt: &Runtime, args: &str) -> SlashResult {
    let text = args.trim();
    if text.is_empty() {
        return ok("Usage: /steer <guidance for the running turn>");
    }
    if !rt.steer(text) {
        return ok(NOTHING_RUNS);
    }
    ok(format!("Added: {}. The agent reads it before its next step.", clip(text, 80)))
}

fn handle_queue(rt: &Runtime, args: &str) -> SlashResult {
    let text = args.trim();
    if text.is_empty() {
        return ok("Usage: /queue <message>. It runs after the current turn finishes.");
    }
    if !rt.is_busy() {
        return ok(NOTHING_RUNS);
    }
    with_action(
        format!("Queued: {}. It runs after the current turn.", clip(text, 80)),
        SlashAction::Queue(text.to_string()),
    )
}

pub fn export_markdown(title: &str, messages: &[Message]) -> String {
    let mut lines = vec![format!("# {title}"), String::new()];
    for m in messages.iter().filter(|m| !is_internal(m)) {
        match m.role {
            Role::System => continue,
            Role::Tool => {
                lines.push(format!("**tool · {}**", m.name.as_deref().unwrap_or("")));
                lines.push(String::new());
                lines.push(clip(m.text(), 2000));
                lines.push(String::new());
            }
            role => {
                let heading = match role {
                    Role::User => "User",
                    _ => "Assistant",
                };
                let mut body = user_visible_text(m);
                let calls: Vec<&str> = m.tool_calls.iter().map(|c| c.name.as_str()).collect();
                if !calls.is_empty() {
                    body = format!("{body} [calls: {}]", calls.join(", ")).trim().to_string();
                }
                lines.push(format!("## {heading}"));
                lines.push(String::new());
                lines.push(body);
                lines.push(String::new());
            }
        }
    }
    lines.join("\n").trim_end_matches('\n').to_string() + "\n"
}

pub fn export_json(
    session_id: &str,
    title: &str,
    model: &str,
    provider: &str,
    messages: &[Message],
) -> String {
    let visible: Vec<Value> = messages
        .iter()
        .filter(|m| !is_internal(m) && m.role != Role::System)
        .map(|m| {
            let mut v = json!({"role": m.role.as_str(), "content": clip(&user_visible_text(m), 2000)});
            if m.role == Role::Tool {
                v["name"] = json!(m.name.clone().unwrap_or_default());
            }
            v
        })
        .collect();
    let doc = json!({"session_id": session_id, "title": title, "model": model, "provider": provider, "messages": visible});
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

fn handle_export(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    let path = args.trim().trim_matches('"').trim_matches('\'');
    let target = if path.is_empty() {
        rt.cwd().join(format!("{}.md", agent.session_id))
    } else {
        let p = PathBuf::from(path);
        let p = match path.strip_prefix("~/") {
            Some(rest) => std::env::var("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or(p),
            None => p,
        };
        if p.is_absolute() { p } else { rt.cwd().join(p) }
    };
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let title = {
        let t = agent.title();
        if t.is_empty() { agent.session_id.clone() } else { t }
    };
    let messages = agent.messages();
    let body = match ext.as_str() {
        "md" | "markdown" => export_markdown(&title, &messages),
        "json" => {
            let route = agent.route();
            export_json(&agent.session_id, &title, &route.model, &route.provider, &messages)
        }
        other => {
            return err(format!(
                "Could not export: export path must end in .md or .json, not {:?}",
                if other.is_empty() { "(none)".to_string() } else { format!(".{other}") }
            ));
        }
    };
    match std::fs::write(&target, body) {
        Ok(()) => ok(format!("Exported the transcript to {}", target.display())),
        Err(e) => err(format!("Could not export: {e}")),
    }
}

fn handle_flag(rt: &Runtime, pin: bool) -> SlashResult {
    let agent = rt.agent();
    let Some(store) = rt.store.clone() else { return err("There is no session store in this run.") };
    agent.ensure_session();
    let info = store.get_session(&agent.session_id).ok().flatten().unwrap_or_default();
    let result = if pin {
        let value = !info.pinned;
        store.set_pinned(&agent.session_id, value).map(|_| {
            if value {
                "This session is pinned: auto-prune will not delete it."
            } else {
                "This session is no longer pinned."
            }
        })
    } else {
        let value = !info.archived;
        store.set_archived(&agent.session_id, value).map(|_| {
            if value {
                "This session is archived: it is hidden from /sessions."
            } else {
                "This session is no longer archived."
            }
        })
    };
    match result {
        Ok(text) => ok(text),
        Err(e) => err(format!("Could not update the session: {e}")),
    }
}

async fn handle_compress(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    let before = agent.message_count();
    let focus = Some(args.trim()).filter(|f| !f.is_empty());
    // `dispatch` holds the conversation.
    match agent.compress_now(focus, "manual", &CancellationToken::new()).await {
        Compression::Nothing => {
            ok("Nothing to compress yet: the conversation fits within the protected head and tail.")
        }
        Compression::Conflict | Compression::Busy => {
            err("The conversation changed while compressing; nothing was changed.")
        }
        Compression::Changed { after, .. } => ok(format!("Compressed: {before} messages -> {after}.")),
    }
}

fn handle_stop(rt: &Runtime) -> SlashResult {
    if !rt.is_busy() {
        return ok("Nothing is running.");
    }
    rt.interrupt();
    with_action("Stopping…", SlashAction::Stop)
}

/// What `/rollback` and `/checkpoints` answer when nothing is stored.
pub const NO_CHECKPOINTS: &str = "No file checkpoints for this session. Only write_file and patch are \
recorded; a file changed by a terminal command is not.";

async fn handle_rollback(rt: &Runtime, args: &str) -> SlashResult {
    let args = args.trim();
    let turns = if args.is_empty() {
        1
    } else {
        match args.parse::<usize>() {
            Ok(0) => return err("turns must be 1 or more."),
            Ok(n) => n,
            Err(_) => {
                return err(
                    "Usage: /rollback [turns]. /rollback undoes the last turn; /rollback 3 undoes the \
                            last three. /checkpoints lists them.",
                );
            }
        }
    };
    let (paths, session, config) = (rt.paths(), rt.session_id(), rt.config());
    let work = move || clite_tools::checkpoints::rollback(&paths, &session, turns, &config);
    let result = match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(e) => return err(format!("the rollback did not end properly: {e}")),
    };
    if result.is_empty() {
        return ok(NO_CHECKPOINTS);
    }
    SlashResult {
        text: result.summary(),
        data: json!({
            "turns": result.restored_groups, "restored": result.restored, "removed": result.removed,
            "skipped": result.skipped.iter().map(|(p, r)| json!({"path": p, "reason": r})).collect::<Vec<_>>(),
        }),
        ..Default::default()
    }
}

fn handle_checkpoints(rt: &Runtime) -> SlashResult {
    let groups = clite_tools::checkpoints::list(&rt.paths(), &rt.session_id());
    if groups.is_empty() {
        return ok(NO_CHECKPOINTS);
    }
    let mut lines = Vec::new();
    for group in &groups {
        let n = group.changes.len();
        lines.push(format!(
            "turn {}  {}  {n} file{}",
            group.turn,
            when(group.created_at),
            if n == 1 { "" } else { "s" }
        ));
        lines.extend(group.changes.iter().map(|c| format!("  {:<8} {}", c.kind, c.shown())));
    }
    lines.push("Undo the last turn with /rollback, or the last N with /rollback N.".into());
    SlashResult {
        text: lines.join("\n"),
        data: serde_json::to_value(&groups).unwrap_or_default(),
        ..Default::default()
    }
}

/// What `/goal add|list|pause ...` answers: Python's long-term goals are a cron feature.
pub const LONG_TERM_GOALS_LATER: &str = "Long-term goals that are reviewed on a schedule come with \
the autonomy port. In this session, /goal <target> keeps working until the target is met.";

fn handle_goal(rt: &Runtime, args: &str) -> SlashResult {
    let args = args.trim();
    // Keywords count only on their own, so "/goal stop the flaky test" is a target. Python's
    // long-term goal commands take at most an id after the word.
    let words: Vec<String> = args.split_whitespace().map(str::to_ascii_lowercase).collect();
    let keyword = match words.as_slice() {
        [] => "",
        [word] => word.as_str(),
        [word, _id] if matches!(word.as_str(), "show" | "pause" | "resume" | "done" | "remove") => {
            if word == "show" { "list" } else { word.as_str() }
        }
        _ => "\u{0}",
    };
    match keyword {
        "" | "status" | "show" => {
            let Some(goal) = rt.goal() else {
                return ok("No goal set. /goal <target> keeps working until the target is met; \
                           Esc or /goal stop ends it.");
            };
            let limits = crate::goal::GoalLimits::from_config(&rt.config());
            let mut text = format!("Goal: {}\nTurns: {} of {}", goal.target, goal.steps, limits.max_turns);
            let tokens = goal.usage.total_tokens();
            if limits.max_tokens > 0 {
                text.push_str(&format!(
                    "\nTokens: {} of {}",
                    thousands(tokens),
                    thousands(limits.max_tokens)
                ));
            } else {
                text.push_str(&format!("\nTokens: {}", thousands(tokens)));
            }
            if let Some(question) = &goal.blocked {
                text.push_str(&format!("\nWaiting on you: {question}"));
            } else if !goal.missing.is_empty() {
                text.push_str(&format!("\nStill missing: {}", goal.missing));
            }
            SlashResult {
                text,
                data: json!({
                    "target": goal.target, "turns": goal.steps, "max_turns": limits.max_turns,
                    "tokens": tokens, "max_tokens": limits.max_tokens,
                    "blocked": goal.blocked, "missing": goal.missing,
                }),
                ..Default::default()
            }
        }
        "stop" | "clear" | "cancel" | "off" => match rt.end_goal() {
            Some(goal) if rt.is_busy() => ok(format!(
                "Goal cleared after {} turn{}. The turn that is running finishes; no more follow.",
                goal.steps,
                if goal.steps == 1 { "" } else { "s" }
            )),
            Some(_) => ok("Goal cleared."),
            None => ok("No goal set."),
        },
        "list" | "pause" | "resume" | "done" | "remove" => err(LONG_TERM_GOALS_LATER),
        _ => {
            if rt.is_busy() {
                return err("A turn is running. Wait for it, or /stop it, then set the goal.");
            }
            rt.set_goal(args);
            let limits = crate::goal::GoalLimits::from_config(&rt.config());
            with_action(
                format!(
                    "Goal set. I'll keep working until it is met (at most {} turns); Esc or /goal stop ends it.",
                    limits.max_turns
                ),
                SlashAction::Submit(args.to_string()),
            )
        }
    }
}

// ── configuration ────────────────────────────────────────────────────────────────────────

fn handle_model(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    let route = agent.route();
    let models = rt.available_models();
    if args.trim().is_empty() {
        let groups = rt.model_groups();
        let others: Vec<String> =
            groups.iter().skip(1).map(|g| format!("{} ({})", g.name, g.models.len())).collect();
        let mut lines = vec![
            format!("Model: {}", route.model),
            format!(
                "Provider: {} ({})",
                route.provider,
                if route.api_mode.is_empty() { "default" } else { &route.api_mode }
            ),
        ];
        if !models.is_empty() {
            let shown: Vec<&str> = models.iter().take(15).map(String::as_str).collect();
            let more = if models.len() > 15 {
                format!(" … and {} more", models.len() - 15)
            } else {
                String::new()
            };
            lines.push(format!("Available: {}{more}", shown.join(", ")));
        }
        if !others.is_empty() {
            lines.push(format!("Other providers: {}", others.join(", ")));
        }
        lines.push(
            "Switch with /model <name> or /model <provider>:<name>. Add --global to save it as the default."
                .into(),
        );
        return SlashResult {
            text: lines.join("\n"),
            data: json!({
                "models": models, "current": route.model, "provider": route.provider,
                "providers": groups.iter().map(|g| json!({
                    "name": g.name, "display_name": g.display_name, "models": g.models,
                })).collect::<Vec<_>>(),
            }),
            ..Default::default()
        };
    }
    let persist = args.split_whitespace().any(|a| a == "--global");
    let target: Vec<&str> = args.split_whitespace().filter(|a| *a != "--global").collect();
    let target = target.join(" ");
    let (provider_name, model_name) = match target.split_once(':') {
        Some((p, m)) if !p.is_empty() && !p.contains('/') && is_known_provider(rt, p) => {
            (Some(p.to_string()), m.to_string())
        }
        _ => (None, target.clone()),
    };
    let config = rt.config();
    let paths = rt.paths();
    let new_route = match &provider_name {
        Some(p) => match clite_providers::resolve_route(&paths, &config, Some(p), Some(&model_name)) {
            Ok(r) => r,
            Err(e) => return err(format!("Could not switch to {target}: {e}")),
        },
        None => {
            let mut r = route.clone();
            r.model = model_name.clone();
            r
        }
    };
    let provider = match rt.source.build(&new_route) {
        Ok(p) => p,
        Err(e) => return err(format!("Could not switch to {target}: {e}")),
    };
    agent.switch_model(new_route.clone(), provider);
    let mut text = format!("Switched to {} via {}.", new_route.model, new_route.provider);
    if persist {
        let path = paths.config_file();
        let result = crate::settings::set_config_values(
            &path,
            [
                ("model.default", serde_yaml::Value::String(new_route.model.clone())),
                ("model.provider", serde_yaml::Value::String(new_route.provider.clone())),
            ],
        )
        .and_then(|_| clite_core::Config::load(&path));
        match result {
            Ok(saved) => {
                *rt.config.write().unwrap() = merge_runtime_config(&saved, &rt.options.config);
                text.push_str(" Saved as the default.");
            }
            Err(e) => text.push_str(&format!(" Could not save it as the default: {e}")),
        }
    }
    SlashResult {
        text,
        data: json!({"success": true, "model": new_route.model, "provider": new_route.provider}),
        ..Default::default()
    }
}

/// The config re-read from disk keeps the in-memory overrides (toolsets from flags).
fn merge_runtime_config(saved: &clite_core::Config, original: &clite_core::Config) -> clite_core::Config {
    let mut c = saved.clone();
    if let Some(v) = original.get("toolsets") {
        c.set("toolsets", v.clone());
    }
    c
}

fn is_known_provider(rt: &Runtime, name: &str) -> bool {
    let config = rt.config();
    if config.get(&format!("providers.{name}")).is_some() || name == rt.provider() {
        return true;
    }
    clite_providers::list_providers(&rt.paths(), &config).iter().any(|p| p.name == name)
}

fn handle_provider(rt: &Runtime) -> SlashResult {
    let current = rt.provider();
    let providers = clite_providers::list_providers(&rt.paths(), &rt.config());
    if providers.is_empty() {
        return ok(format!("Provider: {current}"));
    }
    let lines: Vec<String> = providers
        .iter()
        .map(|p| {
            let state = if p.configured { "ready" } else { "needs setup" };
            format!(
                "{} {:<12} {:<12} {}",
                if p.name == current { "*" } else { " " },
                p.name,
                state,
                p.display_name
            )
        })
        .collect();
    let data = json!({"providers": providers.iter().map(|p| json!({
        "name": p.name, "display_name": p.display_name, "configured": p.configured,
        "models": p.models, "default_model": p.default_model, "current": p.name == current,
    })).collect::<Vec<_>>()});
    SlashResult { text: lines.join("\n"), data, ..Default::default() }
}

fn handle_reasoning(rt: &Runtime, args: &str) -> SlashResult {
    let agent = rt.agent();
    let level = args.trim().to_lowercase();
    if level.is_empty() {
        let current = agent.reasoning_effort();
        return ok(format!(
            "Reasoning effort: {}. Set with /reasoning <{}|default>.",
            if current.is_empty() { "model default".to_string() } else { current },
            REASONING_EFFORTS.join("|")
        ));
    }
    let level = if level == "default" { String::new() } else { level };
    if !level.is_empty() && !REASONING_EFFORTS.contains(&level.as_str()) {
        return err(format!(
            "Unknown level {:?}. Use one of: {}, default.",
            args.trim(),
            REASONING_EFFORTS.join(", ")
        ));
    }
    agent.set_reasoning_effort(&level);
    ok(format!(
        "Reasoning effort for this session: {}",
        if level.is_empty() { "model default" } else { &level }
    ))
}

fn handle_mode(rt: &Runtime, args: &str) -> SlashResult {
    let wanted = args.trim();
    if wanted.is_empty() {
        let mode = rt.mode();
        let mut text = format!("Permission mode: {}.", mode.label());
        text.push_str(" Modes: normal, accept-edits, plan, auto");
        if rt.bypass_allowed() {
            text.push_str(", bypass");
        }
        text.push_str(". Shift+Tab cycles them; /mode <name> picks one.");
        return SlashResult {
            text,
            data: json!({"mode": mode.as_str(), "bypass_allowed": rt.bypass_allowed()}),
            ..Default::default()
        };
    }
    let parsed = match wanted.to_ascii_lowercase().as_str() {
        "bypass" | "off" | "yolo" => Some(PermissionMode::Bypass),
        other => PermissionMode::parse(other),
    };
    let Some(mode) = parsed else {
        return err(format!("Unknown mode {wanted:?}. Choose normal, accept-edits, plan or auto."));
    };
    match rt.set_mode(mode) {
        Ok(mode) => SlashResult {
            text: format!("Permission mode: {}.", mode.label()),
            data: json!({"mode": mode.as_str(), "bypass_allowed": rt.bypass_allowed()}),
            ..Default::default()
        },
        Err(message) => err(message),
    }
}

fn handle_config(rt: &Runtime, args: &str) -> SlashResult {
    let key = args.trim();
    let path = rt.paths().config_file();
    if key.is_empty() {
        return ok(format!(
            "Config file: {}\nShow a value with /config <key>, e.g. /config compression.threshold",
            path.display()
        ));
    }
    match rt.config().get(key) {
        None => ok(format!("{key} is not set")),
        Some(v) => {
            let text = match v {
                serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_) => {
                    serde_yaml::to_string(v).unwrap_or_default().trim_end().to_string()
                }
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            if text.contains('\n') { ok(format!("{key} =\n{text}")) } else { ok(format!("{key} = {text}")) }
        }
    }
}

fn handle_pentest(rt: &Runtime, args: &str) -> SlashResult {
    use clite_core::pentest;
    let (action, rest) = match args.trim().split_once(char::is_whitespace) {
        Some((head, rest)) => (head.to_lowercase(), rest.trim().to_string()),
        None => (args.trim().to_lowercase(), String::new()),
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = rt.paths().config_file();
    let show = |config: &clite_core::Config| {
        let scope = clite_core::PentestScope::from_config(config);
        let hint = "\nSecurity testing is only ever as free as the model you run allows; the scope gives \
it honest authorization for your own targets, nothing more. Change it with /pentest … (applies to \
new sessions).";
        ok(format!("{}\n{hint}", scope.summary(&today)))
    };
    // Read the file fresh so the view and any change are consistent and immediate.
    let current = clite_core::Config::load(&path).unwrap_or_else(|_| rt.config().clone());
    let changes = match pentest::validate(&action, &rest) {
        Ok(changes) => changes,
        Err(message) => return err(message),
    };
    if !changes {
        return show(&current);
    }
    match clite_core::Config::update_file(&path, |config| pentest::apply(config, &action, &rest)) {
        Ok(updated) => show(&updated),
        Err(error) => err(format!("Could not save the scope: {error}")),
    }
}

fn handle_profile(rt: &Runtime) -> SlashResult {
    let paths = rt.paths();
    let root = clite_core::Paths::default_root();
    let active = match paths.home.strip_prefix(root.join("profiles")) {
        Ok(rest) => rest.to_string_lossy().to_string(),
        Err(_) => "default".to_string(),
    };
    let mut names = vec!["default".to_string()];
    if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
        let mut found: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        found.sort();
        names.extend(found);
    }
    let mut lines = vec![format!("Active profile: {active} ({})", paths.home.display())];
    lines.extend(names.iter().map(|n| format!("{} {n}", if *n == active { "*" } else { " " })));
    lines.push("Switch by starting with `clite-rust -p <name>`; a running session keeps its profile.".into());
    ok(lines.join("\n"))
}

fn handle_verbose(rt: &Runtime, args: &str) -> SlashResult {
    let level = args.trim().to_lowercase();
    if level.is_empty() {
        return ok(format!(
            "Tool progress: {}. Set it with /verbose <{}>.",
            rt.tool_progress(),
            TOOL_PROGRESS_LEVELS.join("|")
        ));
    }
    if !TOOL_PROGRESS_LEVELS.contains(&level.as_str()) {
        return err(format!(
            "Unknown level {:?}. Use one of: {}.",
            args.trim(),
            TOOL_PROGRESS_LEVELS.join(", ")
        ));
    }
    *rt.tool_progress.lock().unwrap() = Some(level.clone());
    if let Err(e) = crate::settings::set_config_value(
        &rt.paths().config_file(),
        "display.tool_progress",
        serde_yaml::Value::String(level.clone()),
    ) {
        tracing::warn!("could not save display.tool_progress: {e}");
    }
    rt.config.write().unwrap().set("display.tool_progress", serde_yaml::Value::String(level.clone()));
    SlashResult {
        text: format!("Tool progress for this session: {level}."),
        data: json!({"tool_progress": level}),
        ..Default::default()
    }
}

// ── tools and skills ─────────────────────────────────────────────────────────────────────

fn handle_skills(rt: &Runtime, args: &str) -> SlashResult {
    let needle = args.trim().to_lowercase();
    let skills: Vec<crate::prompt::SkillInfo> = crate::prompt::discover_skills(&rt.paths())
        .into_iter()
        .filter(|s| {
            needle.is_empty()
                || s.name.to_lowercase().contains(&needle)
                || s.description.to_lowercase().contains(&needle)
        })
        .collect();
    if skills.is_empty() {
        return ok(if needle.is_empty() { "No skills installed." } else { "No skills match." });
    }
    let mut lines = Vec::new();
    let mut category: Option<&str> = None;
    for s in &skills {
        if category != Some(s.category.as_str()) {
            category = Some(&s.category);
            lines.push(format!("{}:", if s.category.is_empty() { "general" } else { &s.category }));
        }
        lines.push(format!("  {:<28} {}", s.name, clip(&s.description, 70)));
    }
    let data = json!({"skills": skills.iter().map(|s| json!({"name": s.name, "description": s.description, "category": s.category})).collect::<Vec<_>>()});
    SlashResult { text: lines.join("\n"), data, ..Default::default() }
}

/// `/hosts`: the `hosts:` inventory the terminal's `host` argument reaches.
fn handle_hosts(rt: &Runtime) -> SlashResult {
    let config = rt.config();
    let backend = clite_tools::environments::backend(&config);
    let described = clite_tools::environments::describe(&config);
    let text = if described.is_empty() {
        format!(
            "Terminal backend: {backend}\nNo hosts configured. Add them under `hosts:` in config.yaml, for example:\n  \
             hosts:\n    vm-db: {{address: vm-db, user: deploy, role: database}}"
        )
    } else {
        format!("Terminal backend: {backend}\nHosts the terminal can reach over SSH:\n{described}")
    };
    let names = clite_tools::environments::hosts::names(&config);
    SlashResult { text, data: json!({"backend": backend, "hosts": names}), ..Default::default() }
}

fn handle_memory(rt: &Runtime) -> SlashResult {
    let agent = rt.agent();
    let manager = &agent.memory;
    let Some(api) = manager.api.as_ref().or(rt.memory.as_ref()) else { return ok("Memory is disabled.") };
    let mut lines = Vec::new();
    for (target, label) in
        [(MemoryTarget::Memory, "MEMORY.md (agent notes)"), (MemoryTarget::User, "USER.md (user profile)")]
    {
        let entries = api.entries(target);
        let used = entries.join("\n§\n").chars().count();
        lines.push(format!("{label}: {} entries, {used}/{} chars", entries.len(), api.limit(target)));
        lines.extend(entries.iter().map(|e| format!("  - {}", clip(e, 110))));
    }
    if let Some(vault) = manager.vault() {
        let counts = vault.counts();
        let active: Vec<String> = counts
            .iter()
            .filter_map(|(k, v)| k.strip_suffix(":active").map(|kind| format!("{kind} {v}")))
            .collect();
        lines.push(format!(
            "Vault (long-term memory): {}",
            if active.is_empty() { "empty".to_string() } else { active.join(", ") }
        ));
    }
    ok(lines.join("\n"))
}

// ── info ─────────────────────────────────────────────────────────────────────────────────

fn handle_help() -> SlashResult {
    let mut lines = Vec::new();
    for cat in ["Session", "Configuration", "Tools & Skills", "Info"] {
        lines.push(format!("{cat}:"));
        for c in COMMANDS.iter().filter(|c| category(c.name) == cat) {
            let usage = format!("/{} {}", c.name, c.args_hint);
            let aliases = if c.aliases.is_empty() {
                String::new()
            } else {
                format!(
                    " (also {})",
                    c.aliases.iter().map(|a| format!("/{a}")).collect::<Vec<_>>().join(", ")
                )
            };
            lines.push(format!("  {:<44} {}{aliases}", usage.trim(), c.help));
        }
    }
    ok(lines.join("\n"))
}

fn status_info(rt: &Runtime) -> Value {
    let agent = rt.agent();
    let route = agent.route();
    let ctx = rt.context_usage();
    let percent = if ctx.window_tokens > 0 {
        (ctx.used_tokens as f64 * 1000.0 / ctx.window_tokens as f64).round() / 10.0
    } else {
        0.0
    };
    let mut tools: Vec<String> = agent.tool_names().iter().cloned().collect();
    tools.sort();
    json!({
        "session_id": agent.session_id,
        "title": agent.title(),
        "platform": rt.platform(),
        "model": route.model,
        "provider": route.provider,
        "cwd": rt.cwd().display().to_string(),
        "busy": rt.is_busy(),
        "mode": rt.mode().as_str(),
        "message_count": agent.message_count(),
        "tools": tools,
        "toolsets": rt.config().get_list("toolsets"),
        "context": {
            "used_tokens": ctx.used_tokens,
            "context_length": ctx.window_tokens,
            "usage_percent": percent,
            "compression_count": agent.compression_count(),
        },
        "reasoning_effort": agent.reasoning_effort(),
    })
}

fn handle_status(rt: &Runtime) -> SlashResult {
    let info = status_info(rt);
    let s = |k: &str| info[k].as_str().unwrap_or("").to_string();
    let ctx = &info["context"];
    let title = s("title");
    let lines = [
        format!(
            "Session:  {}{}",
            s("session_id"),
            if title.is_empty() { String::new() } else { format!("  ({title})") }
        ),
        format!("Model:    {} via {}", s("model"), s("provider")),
        format!(
            "Context:  {} / {} tokens ({}%), {} messages, {} compressions",
            thousands(ctx["used_tokens"].as_u64().unwrap_or(0)),
            thousands(ctx["context_length"].as_u64().unwrap_or(0)),
            ctx["usage_percent"],
            info["message_count"],
            ctx["compression_count"]
        ),
        format!(
            "Tools:    {} from {}",
            info["tools"].as_array().map(|a| a.len()).unwrap_or(0),
            info["toolsets"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "no toolsets".into())
        ),
        format!("Folder:   {}", s("cwd")),
        format!(
            "State:    {}; mode {}",
            if info["busy"].as_bool().unwrap_or(false) { "working" } else { "idle" },
            rt.mode().label()
        ),
    ];
    let mut text = lines.join("\n");
    if let Some(goal) = rt.goal() {
        text.push_str(&format!("\nGoal:     {} ({} turns so far)", clip(&goal.target, 80), goal.steps));
    }
    SlashResult { text, data: info, ..Default::default() }
}

fn handle_context(rt: &Runtime) -> SlashResult {
    let agent = rt.agent();
    agent.ensure_prompt();
    let tiers = agent.prompt_tiers();
    let prompt_chars: usize =
        tiers.iter().map(|(_, parts)| parts.iter().map(|p| p.len()).sum::<usize>()).sum();
    let schemas = agent.tool_schemas();
    let tools_chars: usize =
        schemas.iter().map(|t| serde_json::to_string(t).map(|s| s.len()).unwrap_or(0)).sum();
    let messages = agent.messages();
    let history_chars: usize = messages.iter().map(|m| m.text().len()).sum();
    let ctx = rt.context_usage();
    let percent = if ctx.window_tokens > 0 {
        (ctx.used_tokens as f64 * 1000.0 / ctx.window_tokens as f64).round() / 10.0
    } else {
        0.0
    };
    let mut lines = vec![
        format!(
            "Context window: {} / {} tokens ({percent}%)",
            thousands(ctx.used_tokens),
            thousands(ctx.window_tokens)
        ),
        format!("Messages: {}, compressions: {}", messages.len(), agent.compression_count()),
        String::new(),
        "Estimated request composition (characters / 4):".into(),
        format!(
            "  System prompt:  {:>8} chars  ~{} tokens",
            thousands(prompt_chars as u64),
            thousands(prompt_chars as u64 / 4)
        ),
    ];
    for (tier, parts) in tiers.iter() {
        let size: usize = parts.iter().map(|p| p.len()).sum();
        lines.push(format!(
            "    {tier:<12} {:>8} chars  ~{} tokens  ({} parts)",
            thousands(size as u64),
            thousands(size as u64 / 4),
            parts.len()
        ));
    }
    lines.push(format!(
        "  Tool schemas:   {:>8} chars  ~{} tokens  ({} tools)",
        thousands(tools_chars as u64),
        thousands(tools_chars as u64 / 4),
        schemas.len()
    ));
    lines.push(format!(
        "  History:        {:>8} chars  ~{} tokens  ({} messages)",
        thousands(history_chars as u64),
        thousands(history_chars as u64 / 4),
        messages.len()
    ));
    let mut names: Vec<String> = agent.tool_names().iter().cloned().collect();
    names.sort();
    lines.push(String::new());
    lines.push(format!("Tools: {} ({})", names.len(), names.join(", ")));
    SlashResult {
        text: lines.join("\n"),
        data: json!({"used_tokens": ctx.used_tokens, "context_length": ctx.window_tokens, "usage_percent": percent,
                     "compression_count": agent.compression_count()}),
        ..Default::default()
    }
}

fn handle_insights(rt: &Runtime, args: &str) -> SlashResult {
    let days = match args.trim() {
        "" => 30,
        text => match text.parse::<i64>() {
            Ok(n) => n.max(1),
            Err(_) => return ok(format!("Invalid days argument: {text:?}. Expected an integer.")),
        },
    };
    match clite_state::SessionDb::open(&rt.paths().state_db()).and_then(|db| db.insights(days)) {
        Ok(data) => ok(clite_state::insights::format_insights(&data)),
        Err(e) => ok(format!("Database not available: {e}")),
    }
}

fn handle_usage(rt: &Runtime) -> SlashResult {
    let usage = rt.usage();
    let mut lines = vec![
        format!("Input tokens:       {}", thousands(usage.input_tokens)),
        format!("Cached (read):      {}", thousands(usage.cache_read_tokens)),
        format!("Cached (written):   {}", thousands(usage.cache_write_tokens)),
        format!(
            "Output tokens:      {}{}",
            thousands(usage.output_tokens),
            if usage.reasoning_tokens > 0 {
                format!(" (reasoning {})", thousands(usage.reasoning_tokens))
            } else {
                String::new()
            }
        ),
    ];
    lines.push(format!("Model calls:        {} over the life of this session", rt.api_call_total()));
    if usage.prompt_tokens() > 0 {
        lines.push(format!(
            "Cache hit rate:     {}% of prompt tokens",
            (usage.cache_read_tokens as f64 * 100.0 / usage.prompt_tokens() as f64).round()
        ));
    }
    let cost = rt.cost_usd();
    lines.push(format!("Estimated cost:     {}", clite_providers::format_cost(cost)));
    let unpriced = rt.unpriced_models();
    if !unpriced.is_empty() {
        lines.push(format!(
            "Not in the cost:    {} (no price known; set pricing.overrides)",
            unpriced.join(", ")
        ));
    }
    let mut data = serde_json::to_value(usage).unwrap_or(Value::Null);
    data["estimated_cost_usd"] = json!(cost);
    SlashResult { text: lines.join("\n"), data, ..Default::default() }
}

fn handle_tasks(rt: &Runtime) -> SlashResult {
    let items = rt.todos();
    if items.is_empty() {
        return ok("No tasks. The list fills up as the agent plans with the `todo` tool.");
    }
    let mark = |s: &str| match s {
        "pending" => "[ ]",
        "in_progress" => "[>]",
        "completed" => "[x]",
        "cancelled" => "[~]",
        _ => "[?]",
    };
    let mut lines: Vec<String> =
        items.iter().map(|i| format!("{} {}. {}", mark(&i.status), i.id, i.content)).collect();
    let mut summary = serde_json::Map::new();
    let mut parts = Vec::new();
    for status in ["pending", "in_progress", "completed", "cancelled"] {
        let n = items.iter().filter(|i| i.status == status).count();
        summary.insert(status.into(), json!(n));
        if n > 0 {
            parts.push(format!("{status}: {n}"));
        }
    }
    summary.insert("total".into(), json!(items.len()));
    parts.push(format!("total: {}", items.len()));
    lines.push(String::new());
    lines.push(parts.join(" · "));
    SlashResult { text: lines.join("\n"), data: Value::Object(summary), ..Default::default() }
}

fn handle_copy(rt: &Runtime) -> SlashResult {
    let answer = rt
        .agent()
        .messages()
        .into_iter()
        .rev()
        .find(|m| m.role == Role::Assistant && !m.text().trim().is_empty())
        .map(|m| m.text().to_string());
    match answer {
        None => ok("Nothing to copy yet."),
        Some(text) => SlashResult {
            text: text.clone(),
            data: json!({"chars": text.chars().count()}),
            action: Some(SlashAction::Clipboard(text)),
            is_error: false,
        },
    }
}

fn handle_debug(rt: &Runtime) -> SlashResult {
    let agent = rt.agent();
    let prompt = agent.ensure_prompt();
    let tiers = agent.prompt_tiers();
    let mut lines = vec![format!("System prompt: {} chars", thousands(prompt.len() as u64))];
    for (tier, parts) in tiers.iter() {
        lines.push(format!(
            "  {tier:<9} {} parts, {} chars",
            parts.len(),
            thousands(parts.iter().map(|p| p.len() as u64).sum())
        ));
    }
    let mut names: Vec<String> = agent.tool_names().iter().cloned().collect();
    names.sort();
    lines.push(format!("Tools: {} ({})", names.len(), names.join(", ")));
    let s = agent.compress_settings();
    lines.push(format!(
        "Context engine: compressor, window {}, threshold {} ({}%), last prompt {}, compressions {}",
        thousands(s.context_length),
        thousands(s.threshold_tokens),
        (s.threshold_percent * 100.0).round(),
        thousands(agent.last_prompt_tokens()),
        agent.compression_count()
    ));
    let route = agent.route();
    lines.push(format!(
        "Route: {} / {} ({}{})",
        route.provider,
        route.model,
        if route.api_mode.is_empty() { "default" } else { &route.api_mode },
        if route.base_url.is_empty() { String::new() } else { format!(", {}", route.base_url) }
    ));
    ok(lines.join("\n"))
}
