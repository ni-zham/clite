//! `terminal`: run a shell command in the task's environment (port of `builtin/terminal.py`).

use async_trait::async_trait;
use clite_core::{Config, Tool, ToolContext};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};

use crate::env::{self, ExecOptions};
use crate::environments::{self, Remote};
use crate::guard;
use crate::util::{arg_bool, arg_int, arg_nonempty, error, error_with};

pub const MAX_TIMEOUT_SECONDS: i64 = 3600;

static ANSI: Lazy<Regex> = Lazy::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap());

/// Remove terminal colour and title escape sequences.
pub fn strip_ansi(text: &str) -> String {
    ANSI.replace_all(text, "").into_owned()
}

/// Keep the first two thirds and the last third of `max_lines` lines of very long output.
pub fn clip_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return text.to_string();
    }
    let lines = crate::util::splitlines(text);
    if lines.len() <= max_lines {
        return text.to_string();
    }
    let head = max_lines * 2 / 3;
    let tail = max_lines / 3;
    let omitted = lines.len() - head - tail;
    let mut out: Vec<String> = lines[..head].iter().map(|s| s.to_string()).collect();
    out.push(format!("[... {omitted} lines omitted ...]"));
    out.extend(lines[lines.len() - tail..].iter().map(|s| s.to_string()));
    out.join("\n")
}

/// `transform_terminal_output`: a plugin may replace what a command printed (before it is
/// redacted and shown to the model).
async fn transform_output(command: &str, output: String, exit_code: i32, ctx: &ToolContext) -> String {
    let home = &ctx.paths.home;
    if !clite_core::hooks::has_hook(home, "transform_terminal_output") {
        return output;
    }
    let call = clite_core::hooks::hook_args([
        ("command", json!(command)),
        ("output", json!(output)),
        ("exit_code", json!(exit_code)),
        ("session_id", json!(ctx.session_id)),
    ]);
    let results = clite_core::hooks::invoke_hook_async(home, "transform_terminal_output", call).await;
    clite_core::hooks::first_string(&results).unwrap_or(output)
}

pub(crate) fn max_lines(config: &Config) -> usize {
    config.get_u64("tool_output.max_lines").map(|v| v as usize).unwrap_or(2000)
}

pub struct TerminalTool;

#[async_trait]
impl Tool for TerminalTool {
    fn name(&self) -> &str {
        "terminal"
    }
    fn toolset(&self) -> &str {
        "terminal"
    }
    fn winds_down(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "Run a shell command. The working directory persists between calls, so `cd` carries over. \
         Output is stdout and stderr merged. For long-running work (servers, watchers, builds over a \
         few minutes) set background=true and manage it with the process tool. Prefer read_file, \
         write_file, patch and search_files over cat, echo >, sed and grep: they are safer and \
         return structured results. Commands that can destroy data need the user's approval."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command line to run."},
                "timeout": {"type": "integer", "description": "Seconds before the command is killed (default from config)."},
                "workdir": {"type": "string", "description": "Run in this directory instead of the current one."},
                "background": {"type": "boolean", "description": "Start and return immediately with a process_id."},
            },
            "required": ["command"],
        })
    }
    /// Offer the `host` argument, naming each machine, when the `hosts` inventory has any.
    fn parameters_for(&self, config: &Config) -> Value {
        let mut schema = self.parameters();
        let hosts = environments::inventory(config);
        if !hosts.is_empty() {
            let lines: Vec<String> = hosts.iter().map(|h| h.line()).collect();
            schema["properties"]["host"] = json!({
                "type": "string",
                "enum": environments::hosts::names(config),
                "description": format!(
                    "Run the command on this machine over SSH instead of here. The machines you can reach:\n{}",
                    lines.join("\n")
                ),
            });
        }
        schema
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let command = match args.get("command") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            _ => return error("command is required"),
        };
        let workdir = arg_nonempty(&args, "workdir");
        let remote = match arg_nonempty(&args, "host") {
            Some(host) => environments::host_environment(ctx, &host).map(Some),
            None => environments::environment_for(ctx),
        };
        match remote {
            Err(message) => return error(message),
            Ok(Some(environment)) => return remote_call(&environment, &command, workdir, &args, ctx).await,
            Ok(None) => {}
        }
        let key = env::task_key(ctx);
        let cwd = match &workdir {
            Some(w) => env::resolve_path(ctx, w),
            None => env::session_cwd(ctx),
        };

        let decision = guard::check_command(&command, &cwd, false, ctx).await;
        if !decision.approved {
            return error_with(decision.reason, json!({"status": "blocked"}));
        }

        if arg_bool(&args, "background") {
            return match crate::tools::process::spawn(&command, &cwd, &key, ctx) {
                Ok(id) => json!({
                    "process_id": id,
                    "status": "running",
                    "hint": "Use the process tool to poll, wait or kill it.",
                })
                .to_string(),
                Err(e) => error(format!("could not start background process: {e}")),
            };
        }

        let timeout = match arg_int(&args, "timeout") {
            Ok(v) => {
                v.unwrap_or(env::default_timeout(&ctx.config) as i64).clamp(1, MAX_TIMEOUT_SECONDS) as u64
            }
            Err(()) => return error("timeout must be an integer number of seconds"),
        };
        let opts = ExecOptions {
            cwd,
            track_key: workdir.is_none().then_some(key),
            timeout,
            stdin: None,
            max_output_chars: env::max_output_chars(&ctx.config),
            env: env::child_env(ctx),
        };
        let result = env::execute(&command, opts, &ctx.cancel).await;
        let output = clip_lines(&strip_ansi(&result.output), max_lines(&ctx.config));
        let output = transform_output(&command, output, result.exit_code, ctx).await;
        let mut payload = json!({"output": guard::redact(&output), "exit_code": result.exit_code});
        if result.timed_out {
            payload["error"] = json!(format!("timed out after {timeout}s"));
        } else if result.interrupted {
            payload["error"] = json!("interrupted");
        }
        payload.to_string()
    }
}

/// The terminal on a container or a remote host: the same gate, background processes through
/// the client, the same result shape.
async fn remote_call(
    environment: &std::sync::Arc<Remote>,
    command: &str,
    workdir: Option<String>,
    args: &Value,
    ctx: &ToolContext,
) -> String {
    let cwd = match &workdir {
        Some(w) => match environment.resolve_path(w) {
            Ok(p) => p,
            Err(message) => return error(message),
        },
        None => environment.cwd(),
    };
    // The gate sees the command and where it will run, as it does for a local command.
    let decision = guard::check_command(command, std::path::Path::new(&cwd), false, ctx).await;
    if !decision.approved {
        return error_with(decision.reason, json!({"status": "blocked"}));
    }

    if arg_bool(args, "background") {
        let env2 = environment.clone();
        let (command2, cwd2, key) = (command.to_string(), cwd.clone(), env::task_key(ctx));
        let stop = ctx.cancel.clone();
        let started = tokio::task::spawn_blocking(move || {
            let (argv, client_env) = env2.background_command(&command2, &cwd2, &stop)?;
            crate::tools::process::spawn_client(&argv, client_env.as_deref(), &command2, &cwd2, &key)
        })
        .await;
        return match started {
            Ok(Ok(id)) => json!({
                "process_id": id,
                "status": "running",
                "hint": "Use the process tool to poll, wait or kill it.",
            })
            .to_string(),
            Ok(Err(e)) => error(format!("could not start background process: {e}")),
            Err(e) => error(format!("could not start background process: {e}")),
        };
    }

    let timeout = match arg_int(args, "timeout") {
        Ok(v) => v.unwrap_or(environment.default_timeout() as i64).clamp(1, MAX_TIMEOUT_SECONDS) as u64,
        Err(()) => return error("timeout must be an integer number of seconds"),
    };
    let result = environment
        .execute(command, workdir.as_deref(), timeout, None, env::max_output_chars(&ctx.config), &ctx.cancel)
        .await;
    let output = clip_lines(&strip_ansi(&result.output), max_lines(&ctx.config));
    let output = transform_output(command, output, result.exit_code, ctx).await;
    let mut payload = json!({"output": guard::redact(&output), "exit_code": result.exit_code});
    if result.timed_out {
        payload["error"] = json!(format!("timed out after {timeout}s"));
    } else if result.interrupted {
        payload["error"] = json!("interrupted");
    }
    payload.to_string()
}
