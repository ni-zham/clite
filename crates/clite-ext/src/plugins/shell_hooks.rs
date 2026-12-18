//! Shell hooks: your own commands on lifecycle events, configured in `config.yaml` (port of
//! `plugins/shell_hooks.py`).
//!
//! ```yaml
//! hooks:
//!   pre_tool_call:
//!     - command: "~/.clite-rust/hooks/guard.py"
//!       matcher: "terminal|write_file"   # optional regex, matched against the tool name
//!       timeout: 10                      # seconds (default 30, at most 300)
//!       fail_closed: true                # pre_tool_call only: a hook that breaks blocks the call
//!   on_session_end:
//!     - "notify-send C-lite 'session ended'"
//! ```
//!
//! Wire protocol (the same as C-lite, so hook scripts port over):
//!
//! * stdin: one JSON object `{hook_event_name, tool_name, tool_input, session_id, cwd, extra}`;
//! * stdout, optional, one JSON object: `{"decision": "block", "reason": ".."}` refuses a tool
//!   call, `{"decision": "modify", "tool_input": {..}}` rewrites its arguments,
//!   `{"context": ".."}` adds context to this turn's user message (`pre_llm_call`);
//! * exit code 2 on `pre_tool_call` blocks the call; stderr is the reason the model reads.
//!
//! A hook fails open unless it is a `pre_tool_call` hook marked `fail_closed`.
//!
//! Consent: a hook from `config.yaml` runs only after the user approved that exact
//! `(event, command)` pair with `hooks approve`; editing the config alone never makes a
//! command run.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::hooks::{HookArgs, HookFn, VALID_HOOKS, bus_for};
use clite_core::{Config, Paths};
use regex::Regex;
use serde_json::{Map, Value, json};

pub const SHELL_HOOKS_OWNER: &str = "shell-hooks";
pub const ALLOWLIST_FILENAME: &str = "shell-hooks-allowlist.json";
/// `=1` approves every configured hook (CI, containers).
pub const ACCEPT_ENV: &str = "CLITE_ACCEPT_HOOKS";
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 30.0;
pub const MAX_TIMEOUT_SECONDS: f64 = 300.0;
pub const BLOCK_EXIT_CODE: i32 = 2;
pub const DEFAULT_BLOCK_MESSAGE: &str = "Blocked by a shell hook.";
const MESSAGE_LIMIT: usize = 400;
const BLOCKING_EVENTS: &[&str] = &["pre_tool_call"];
const TOOL_EVENTS: &[&str] = &["pre_tool_call", "post_tool_call"];
/// Events whose callbacks return replacement text or carry whole transcripts are left to
/// in-process plugins.
const NOT_FOR_SHELL: &[&str] = &[
    "transform_tool_result",
    "transform_terminal_output",
    "transform_llm_output",
    "pre_gateway_dispatch",
    "on_compaction",
    "pre_memory_write",
];
const TOP_LEVEL_KEYS: &[&str] = &["tool_name", "args", "session_id", "cwd"];

/// The events a shell hook may handle.
pub fn shell_hook_events() -> Vec<&'static str> {
    let mut events: Vec<&str> = VALID_HOOKS.iter().copied().filter(|e| !NOT_FOR_SHELL.contains(e)).collect();
    events.sort();
    events
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellHook {
    pub event: String,
    pub command: String,
    pub matcher: String,
    pub timeout: f64,
    pub fail_closed: bool,
    /// Where a relative program path is looked up first (a plugin's directory).
    pub base_dir: Option<PathBuf>,
}

impl ShellHook {
    pub fn matches_tool(&self, tool_name: Option<&str>) -> bool {
        if self.matcher.is_empty() {
            return true;
        }
        match (tool_name, Regex::new(&format!("^(?:{})$", self.matcher))) {
            (Some(name), Ok(re)) if !name.is_empty() => re.is_match(name),
            _ => false,
        }
    }

    /// One line for listings.
    pub fn describe(&self) -> String {
        let mut details = vec![format!("timeout {}s", fmt_g(self.timeout))];
        if !self.matcher.is_empty() {
            details.insert(0, format!("tools matching /{}/", self.matcher));
        }
        if self.fail_closed {
            details.push("fail closed".into());
        }
        format!("{:<22} {}  ({})", self.event, self.command, details.join(", "))
    }
}

/// `%g` for the timeouts in listings: 30 → "30", 2.5 → "2.5".
pub fn fmt_g(v: f64) -> String {
    if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v}") }
}

/// What happened when a hook command ran.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Could not start, or timed out.
    pub error: String,
    pub seconds: f64,
}

// ── configuration ────────────────────────────────────────────────────────────────────────

/// Every well-formed entry under `hooks:`. Malformed entries are logged and skipped.
pub fn configured_hooks(config: &Config) -> Vec<ShellHook> {
    match config.get_json("hooks") {
        Some(section) => parse_section(&section, None),
        None => Vec::new(),
    }
}

/// Hooks from a `hooks:` mapping (`config.yaml`, or a plugin's `plugin.yaml`).
pub fn parse_section(section: &Value, base_dir: Option<&Path>) -> Vec<ShellHook> {
    let Some(map) = section.as_object() else {
        if !section.is_null() {
            tracing::warn!("config `hooks` must be a mapping of event name to a list of hooks; ignored");
        }
        return Vec::new();
    };
    let events = shell_hook_events();
    let mut hooks = Vec::new();
    for (event, entries) in map {
        if !events.contains(&event.as_str()) {
            tracing::warn!(
                "config hooks: {event:?} is not an event a shell hook can handle; valid: {}",
                events.join(", ")
            );
            continue;
        }
        let list = match entries {
            Value::Array(a) => a.clone(),
            other => vec![other.clone()],
        };
        for (index, raw) in list.iter().enumerate() {
            match parse_entry(event, raw, base_dir) {
                Some(hook) => hooks.push(hook),
                None => tracing::warn!(
                    "config hooks.{event}[{index}] is not a command or a mapping with `command`; skipped"
                ),
            }
        }
    }
    hooks
}

fn parse_entry(event: &str, raw: &Value, base_dir: Option<&Path>) -> Option<ShellHook> {
    let raw = match raw {
        Value::String(s) => json!({"command": s}),
        other => other.clone(),
    };
    let command = raw.get("command").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty())?;
    let matcher = raw.get("matcher").and_then(Value::as_str).unwrap_or("").to_string();
    if !matcher.is_empty() && Regex::new(&matcher).is_err() {
        return None;
    }
    let timeout = match raw.get("timeout") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_SECONDS,
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => s.trim().parse().ok()?,
        Some(Value::Bool(false)) => DEFAULT_TIMEOUT_SECONDS,
        _ => return None,
    };
    let timeout = if timeout == 0.0 { DEFAULT_TIMEOUT_SECONDS } else { timeout };
    Some(ShellHook {
        event: event.to_string(),
        command: command.to_string(),
        matcher,
        timeout: timeout.clamp(1.0, MAX_TIMEOUT_SECONDS),
        fail_closed: raw.get("fail_closed").is_some_and(crate::truthy) && BLOCKING_EVENTS.contains(&event),
        base_dir: base_dir.map(Path::to_path_buf),
    })
}

// ── consent ──────────────────────────────────────────────────────────────────────────────

pub fn allowlist_path(paths: &Paths) -> PathBuf {
    paths.home.join(ALLOWLIST_FILENAME)
}

fn load_approvals(paths: &Paths) -> Vec<Map<String, Value>> {
    let Ok(text) = std::fs::read_to_string(allowlist_path(paths)) else { return Vec::new() };
    let Ok(data) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    data.get("approvals")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|e| e.as_object().cloned()).collect())
        .unwrap_or_default()
}

fn save_approvals(paths: &Paths, approvals: Vec<Map<String, Value>>) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&json!({"approvals": approvals})).unwrap_or_default();
    clite_core::io::atomic_write(&allowlist_path(paths), text.as_bytes())
}

pub fn accept_all_from_env() -> bool {
    std::env::var(ACCEPT_ENV)
        .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

pub fn is_approved(paths: &Paths, hook: &ShellHook) -> bool {
    if accept_all_from_env() {
        return true;
    }
    load_approvals(paths).iter().any(|e| {
        e.get("event").and_then(Value::as_str) == Some(hook.event.as_str())
            && e.get("command").and_then(Value::as_str) == Some(hook.command.as_str())
    })
}

/// Record the user's consent for these hooks. Returns how many were newly approved.
pub fn approve_hooks(paths: &Paths, hooks: &[ShellHook]) -> std::io::Result<usize> {
    let mut approvals = load_approvals(paths);
    let mut added = 0;
    for hook in hooks {
        let known = approvals.iter().any(|e| {
            e.get("event").and_then(Value::as_str) == Some(hook.event.as_str())
                && e.get("command").and_then(Value::as_str) == Some(hook.command.as_str())
        });
        if !known {
            let mut entry = Map::new();
            entry.insert("event".into(), json!(hook.event));
            entry.insert("command".into(), json!(hook.command));
            entry.insert(
                "approved_at".into(),
                json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
            );
            approvals.push(entry);
            added += 1;
        }
    }
    if added > 0 {
        save_approvals(paths, approvals)?;
    }
    Ok(added)
}

/// Withdraw consent for `command`, or for everything. Returns how many were removed.
pub fn revoke_hooks(paths: &Paths, command: Option<&str>) -> std::io::Result<usize> {
    let approvals = load_approvals(paths);
    let before = approvals.len();
    let kept: Vec<Map<String, Value>> = approvals
        .into_iter()
        .filter(|e| command.is_some() && e.get("command").and_then(Value::as_str) != command)
        .collect();
    let removed = before - kept.len();
    if removed > 0 {
        save_approvals(paths, kept)?;
    }
    Ok(removed)
}

// ── running a hook ───────────────────────────────────────────────────────────────────────

pub fn build_payload(event: &str, args: &HookArgs) -> Value {
    let cwd = match args.get("cwd") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
    };
    let extra: Map<String, Value> = args
        .iter()
        .filter(|(k, _)| !TOP_LEVEL_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    json!({
        "hook_event_name": event,
        "tool_name": args.get("tool_name").cloned().unwrap_or(Value::Null),
        "tool_input": args.get("args").cloned().unwrap_or(Value::Null),
        "session_id": args.get("session_id").and_then(Value::as_str).unwrap_or(""),
        "cwd": cwd,
        "extra": extra,
    })
}

fn expand_user(word: &str) -> String {
    if let Some(rest) = word.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    word.to_string()
}

/// Run the command once with the event payload on stdin. Never fails: problems are in `error`.
pub fn run_hook(hook: &ShellHook, args: &HookArgs) -> HookRun {
    let payload = build_payload(&hook.event, args);
    let mut argv = match shell_words::split(&hook.command) {
        Ok(a) => a,
        Err(e) => {
            return HookRun { error: format!("the command cannot be parsed: {e}"), ..Default::default() };
        }
    };
    if argv.is_empty() {
        return HookRun { error: "the command is empty".into(), ..Default::default() };
    }
    argv[0] = expand_user(&argv[0]);
    if let Some(base) = &hook.base_dir
        && !Path::new(&argv[0]).is_absolute()
        && argv[0].contains('/')
    {
        argv[0] = base.join(&argv[0]).to_string_lossy().into_owned();
    }
    let started = Instant::now();
    let mut command = Command::new(clite_tools::env::program(&argv[0]));
    command.args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(cwd) = payload.get("cwd").and_then(Value::as_str).filter(|c| Path::new(c).is_dir()) {
        command.current_dir(cwd);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HookRun {
                error: format!("could not start: {e}"),
                seconds: started.elapsed().as_secs_f64(),
                ..Default::default()
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let body = payload.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(body.as_bytes());
        });
    }
    let read_all = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let stdout = read_all(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = read_all(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = started + Duration::from_secs_f64(hook.timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    let Some(status) = status else {
        return HookRun {
            error: format!("timed out after {}s", fmt_g(hook.timeout)),
            seconds,
            ..Default::default()
        };
    };
    HookRun {
        exit_code: status.code(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
        error: String::new(),
        seconds,
    }
}

fn parse_stdout(event: &str, stdout: &str) -> Option<Value> {
    let text = stdout.trim();
    if text.is_empty() {
        return None;
    }
    let Ok(data) = serde_json::from_str::<Value>(text) else {
        tracing::warn!(
            "shell hook for {event} printed something that is not JSON: {}",
            crate::clip(text, 200)
        );
        return None;
    };
    let data = data.as_object()?;
    if event == "pre_tool_call" {
        let verb = data.get("action").filter(|v| crate::truthy(v)).or_else(|| data.get("decision"));
        let verb = verb.and_then(Value::as_str);
        if verb == Some("block") {
            let reason = data.get("message").filter(|v| crate::truthy(v)).or_else(|| data.get("reason"));
            let message =
                reason.and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or(DEFAULT_BLOCK_MESSAGE);
            return Some(json!({"action": "block", "message": message}));
        }
        let new_args = match data.get("args") {
            Some(a) if a.is_object() => Some(a),
            _ => data.get("tool_input"),
        };
        if verb == Some("modify")
            && let Some(a) = new_args.filter(|a| a.is_object())
        {
            return Some(json!({"action": "modify", "args": a}));
        }
        return None;
    }
    match data.get("context") {
        Some(Value::String(c)) if !c.trim().is_empty() => Some(json!({"context": c})),
        _ => None,
    }
}

/// Turn a finished run into the hook's contribution: the one place failure policy lives.
pub fn evaluate(hook: &ShellHook, run: &HookRun) -> Option<Value> {
    let blocking = BLOCKING_EVENTS.contains(&hook.event.as_str());
    let failed = |reason: String| {
        tracing::warn!("shell hook {} ({}) {reason}", hook.command, hook.event);
        hook.fail_closed.then(|| json!({"action": "block", "message": format!("hook {} failed closed: {reason}", hook.command)}))
    };
    if !run.error.is_empty() {
        return failed(run.error.clone());
    }
    let stderr: String = run.stderr.trim().chars().take(MESSAGE_LIMIT).collect();
    let directive = parse_stdout(&hook.event, &run.stdout);
    if run.exit_code == Some(BLOCK_EXIT_CODE) && blocking {
        if let Some(d) = &directive
            && d.get("action").and_then(Value::as_str) == Some("block")
        {
            return directive;
        }
        let message = if stderr.is_empty() { DEFAULT_BLOCK_MESSAGE.to_string() } else { stderr };
        return Some(json!({"action": "block", "message": message}));
    }
    if run.exit_code != Some(0) && directive.is_none() {
        let code = run.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "None".into());
        let tail = if stderr.is_empty() { String::new() } else { format!(": {stderr}") };
        return failed(format!("exited {code}{tail}"));
    }
    if directive.is_none() && hook.fail_closed && !run.stdout.trim().is_empty() {
        return failed("printed output that is not a directive".into());
    }
    directive
}

/// The bus callback for one hook.
pub fn make_callback(hook: ShellHook) -> HookFn {
    Arc::new(move |args: &HookArgs| {
        if TOOL_EVENTS.contains(&hook.event.as_str())
            && !hook.matches_tool(args.get("tool_name").and_then(Value::as_str))
        {
            return Ok(None);
        }
        Ok(evaluate(&hook, &run_hook(&hook, args)))
    })
}

/// Register `hooks` on `paths`' bus under `owner`, after dropping what `owner` had there.
/// A hook whose own timeout would outlast the bus's is cut short, so its policy decides.
pub fn register_hooks(paths: &Paths, owner: &str, hooks: &[ShellHook]) {
    let bus = bus_for(&paths.home);
    bus.unregister_plugin(owner);
    for hook in hooks {
        let mut hook = hook.clone();
        if let Some(limit) = bus.timeout()
            && hook.timeout >= limit.as_secs_f64()
        {
            hook.timeout = (limit.as_secs_f64() - 1.0).max(1.0);
        }
        let label = format!("shell_hook[{}:{}]", hook.event, hook.command);
        let event = hook.event.clone();
        if let Err(e) = bus.register(&event, owner, &label, make_callback(hook)) {
            tracing::warn!("{e}");
        }
    }
}

/// (Re)register the configured hooks. Returns `(registered, pending)`: hooks that now run, and
/// hooks waiting for `hooks approve`.
pub fn register_shell_hooks(paths: &Paths, config: &Config) -> (Vec<ShellHook>, Vec<ShellHook>) {
    let (approved, pending): (Vec<ShellHook>, Vec<ShellHook>) =
        configured_hooks(config).into_iter().partition(|h| is_approved(paths, h));
    register_hooks(paths, SHELL_HOOKS_OWNER, &approved);
    if !pending.is_empty() {
        tracing::warn!(
            "{} shell hook(s) are configured but not approved; run `clite-rust hooks approve`",
            pending.len()
        );
    }
    (approved, pending)
}
