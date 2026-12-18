//! A plugin's own sources of work for the autonomous loop (the Python build's
//! `clite.cron.discovery.register_discoverer`, called from a plugin's `register(ctx)`).
//!
//! A plugin for this runtime declares them in `plugin.yaml`, as commands:
//!
//! ```yaml
//! discoverers:
//!   - command: "./find-work.sh"   # relative to the plugin's directory
//!     timeout: 30                 # seconds (default 30, at most 300)
//!   - "./other-source"
//! ```
//!
//! On every tick of the loop each command gets one JSON object on stdin,
//! `{"hook_event_name": "discover", "cwd": <plugin dir>, "extra": {"now": .., "home": ..}}`,
//! and prints what it found: `{"tasks": [..]}` or a bare list. A task is
//! `{"prompt": "..", "title": "..", "priority": "high", "dedupe_key": "..", "proposed": false,
//! "reason": ".."}`; only `prompt` is required. The same finding should carry the same
//! `dedupe_key` (without one, the prompt itself is the key), so it is queued once. A task is
//! queued with source `plugin:<name>`; a `proposed` one waits for a person like any other
//! proposal. Enabling the plugin (`plugins.enabled`) is the consent for its commands to run,
//! as for its hooks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clite_core::Paths;
use clite_core::hooks::HookArgs;
use clite_cron::Autonomy;
use clite_cron::settings::AutonomySettings;
use clite_cron::tasks::NewTask;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::shell_hooks::{DEFAULT_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS, ShellHook, run_hook};

pub const EVENT: &str = "discover";

/// The `discoverers:` commands of a manifest; malformed entries are logged and skipped.
pub fn parse_discoverers(section: Option<&Value>, plugin_dir: &Path) -> Vec<ShellHook> {
    let list = match section {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(other) => vec![other.clone()],
    };
    let mut found = Vec::new();
    for (index, raw) in list.iter().enumerate() {
        let raw = match raw {
            Value::String(s) => json!({"command": s}),
            other => other.clone(),
        };
        let command = raw.get("command").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty());
        let timeout = match raw.get("timeout") {
            None | Some(Value::Null) => Some(DEFAULT_TIMEOUT_SECONDS),
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        };
        let (Some(command), Some(timeout)) = (command, timeout) else {
            tracing::warn!(
                "plugin discoverers[{index}] is not a command or a mapping with `command`; skipped"
            );
            continue;
        };
        let timeout = if timeout == 0.0 { DEFAULT_TIMEOUT_SECONDS } else { timeout };
        found.push(ShellHook {
            event: EVENT.into(),
            command: command.to_string(),
            matcher: String::new(),
            timeout: timeout.clamp(1.0, MAX_TIMEOUT_SECONDS),
            fail_closed: false,
            base_dir: Some(plugin_dir.to_path_buf()),
        });
    }
    found
}

/// The name a plugin's discoverer is registered under (one per plugin and home).
pub fn registered_name(paths: &Paths, plugin: &str) -> String {
    format!("plugin:{plugin}@{}", paths.home.display())
}

/// The tasks a discoverer command printed (`{"tasks": [..]}` or a list).
pub fn parse_output(stdout: &str) -> Vec<Value> {
    let text = stdout.trim();
    if text.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(tasks)) => tasks,
        Ok(Value::Object(mut map)) => match map.remove("tasks") {
            Some(Value::Array(tasks)) => tasks,
            _ => Vec::new(),
        },
        _ => {
            tracing::warn!("a plugin discoverer printed something that is not JSON; ignored");
            Vec::new()
        }
    }
}

/// Queue what one run of a plugin's discoverer found; answers how many tasks were queued.
pub fn queue_found(
    home: &Autonomy,
    settings: &AutonomySettings,
    plugin: &str,
    found: &[Value],
    now: f64,
) -> usize {
    let mut added = 0;
    for task in found {
        let Some(prompt) =
            task.get("prompt").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty())
        else {
            continue;
        };
        let field = |key: &str| task.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let key = match field("dedupe_key") {
            k if k.is_empty() => {
                let digest = Sha256::digest(prompt.as_bytes());
                digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
            }
            k => k,
        };
        let proposed = task.get("proposed").and_then(Value::as_bool).unwrap_or(false);
        let new = NewTask {
            title: field("title"),
            priority: task
                .get("priority")
                .cloned()
                .filter(|p| !p.is_null())
                .unwrap_or_else(|| json!("normal")),
            source: format!("plugin:{plugin}"),
            dedupe_key: Some(format!("plugin:{plugin}:{key}")),
            proposed,
            reason: field("reason"),
            max_open: Some(if proposed { settings.max_proposals } else { settings.max_open_tasks }.max(1)),
            ..NewTask::new(prompt)
        };
        match home.queue.add(new, now) {
            Ok(task) => added += usize::from(task.is_some()),
            Err(e) => {
                tracing::info!("a task from plugin {plugin} was not queued: {e}");
                break;
            }
        }
    }
    added
}

/// Run each command once and queue what it found.
pub fn run_discoverers(
    home: &Autonomy,
    settings: &AutonomySettings,
    plugin: &str,
    commands: &[ShellHook],
    home_dir: &Path,
    now: f64,
) -> usize {
    let mut added = 0;
    for command in commands {
        let mut args = HookArgs::new();
        if let Some(dir) = &command.base_dir {
            args.insert("cwd".into(), json!(dir.to_string_lossy()));
        }
        args.insert("now".into(), json!(now));
        args.insert("home".into(), json!(home_dir.to_string_lossy()));
        let run = run_hook(command, &args);
        if !run.error.is_empty() || run.exit_code != Some(0) {
            tracing::warn!(
                "plugin {plugin} discoverer {:?} failed: {}",
                command.command,
                if run.error.is_empty() { run.stderr.trim().to_string() } else { run.error }
            );
            continue;
        }
        added += queue_found(home, settings, plugin, &parse_output(&run.stdout), now);
    }
    added
}

/// Register `commands` as plugin `plugin`'s discoverer for the loop of `paths` (replacing an
/// earlier one; none registered when there are no commands).
pub fn register(paths: &Paths, plugin: &str, commands: Vec<ShellHook>) {
    let name = registered_name(paths, plugin);
    if commands.is_empty() {
        clite_cron::discovery::unregister_discoverer(&name);
        return;
    }
    let autonomy_dir: PathBuf = clite_cron::cron_dir(paths).join("autonomy");
    let home_dir = paths.home.clone();
    let plugin = plugin.to_string();
    clite_cron::discovery::register_discoverer(
        &name,
        Arc::new(move |home: &Autonomy, settings: &AutonomySettings, now: f64| {
            if home.queue.directory != autonomy_dir {
                return 0; // another home's loop
            }
            run_discoverers(home, settings, &plugin, &commands, &home_dir, now)
        }),
    );
}

pub fn unregister(paths: &Paths, plugin: &str) {
    clite_cron::discovery::unregister_discoverer(&registered_name(paths, plugin));
}
