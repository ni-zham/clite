//! `execute_code`: run a short Python program the model wrote (port of `builtin/code.py`).
//!
//! The program reaches `python3` on stdin through a small bootstrap runner that tags every
//! write with its stream, so stdout and stderr come back separately and output printed before
//! a timeout is kept. It goes through the same gate as a shell command (`python = true`) and
//! runs with the same scrubbed environment.

use std::path::PathBuf;

use async_trait::async_trait;
use base64::Engine;
use clite_core::{Config, Tool, ToolContext};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use crate::env::{self, ExecOptions};
use crate::guard;
use crate::util::{arg_int, error, error_with};

pub const MAX_TIMEOUT_SECONDS: i64 = 600;
pub const MAX_CODE_CHARS: usize = 100_000;
const OUTPUT_HEADROOM: usize = 4096;
const ENVIRONMENT_NOTES: [&str; 3] =
    ["\n[command timed out after ", "\n[command interrupted]", "\n[output truncated at "];

const RUNNER: &str = r#"import base64 as _b64, io as _io, json as _json, sys as _sys, traceback as _tb

class _Stream(_io.TextIOBase):
    """Forward writes to the real stream at once, tagged, stopping after `limit` characters."""
    def __init__(self, real, limit, tag):
        self._real, self._limit, self._tag, self.written, self.truncated = real, limit, tag, 0, False
    def write(self, text):
        if not isinstance(text, str):
            text = str(text)
        if not text:
            return 0
        room = self._limit - self.written
        if room <= 0:
            self.truncated = True
            return len(text)
        kept = text[:room]
        self.truncated = self.truncated or len(kept) < len(text)
        self.written += len(kept)
        self._real.write(self._tag + kept)
        self._real.flush()
        return len(text)
    def flush(self):
        self._real.flush()
    def writable(self):
        return True

_limit = @LIMIT@
_real_out, _real_err = _sys.stdout, _sys.stderr
_out = _Stream(_real_out, _limit, @STDOUT_TAG@)
_err = _Stream(_real_out, _limit, @STDERR_TAG@)
_program = _b64.b64decode(@CODE_B64@).decode("utf-8", "replace")
_sys.stdout, _sys.stderr = _out, _err
_status = 0
try:
    exec(compile(_program, "<execute_code>", "exec"), {"__name__": "__main__", "__file__": "<execute_code>"})
except SystemExit as _exit:
    _status = _exit.code if isinstance(_exit.code, int) else (0 if _exit.code is None else 1)
except BaseException:
    _tb.print_exc(file=_err)
    _status = 1
finally:
    _sys.stdout, _sys.stderr = _real_out, _real_err
_report = _json.dumps({"exit_code": _status, "stdout_truncated": _out.truncated, "stderr_truncated": _err.truncated})
_real_out.write(@REPORT_MARKER@ + _b64.b64encode(_report.encode("utf-8")).decode("ascii") + "\n")
_real_out.flush()
"#;

/// The Python interpreter on PATH (`python3`, else `python`).
pub fn interpreter() -> Option<PathBuf> {
    static PYTHON: Lazy<Option<PathBuf>> =
        Lazy::new(|| env::which("python3").or_else(|| env::which("python")));
    PYTHON.clone()
}

struct Runner {
    source: String,
    stdout_tag: String,
    stderr_tag: String,
    report_marker: String,
}

fn runner_source(code: &str, limit: usize) -> Runner {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let lit = |kind: &str| format!("'\\x00clite-{kind}:{nonce}\\x00'");
    let real = |kind: &str| format!("\0clite-{kind}:{nonce}\0");
    let b64 = base64::engine::general_purpose::STANDARD.encode(code.as_bytes());
    let source = RUNNER
        .replace("@LIMIT@", &limit.to_string())
        .replace("@STDOUT_TAG@", &lit("out"))
        .replace("@STDERR_TAG@", &lit("err"))
        .replace("@REPORT_MARKER@", &lit("report"))
        .replace("@CODE_B64@", &format!("'{b64}'"));
    Runner { source, stdout_tag: real("out"), stderr_tag: real("err"), report_marker: real("report") }
}

/// The merged stream as (stdout, stderr), reading the tag before each write. Untagged text
/// (a child process writing straight to the descriptor) counts as stdout.
fn split_streams(merged: &str, stdout_tag: &str, stderr_tag: &str) -> (String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut to_err = false;
    let mut rest = merged;
    loop {
        let next_out = rest.find(stdout_tag);
        let next_err = rest.find(stderr_tag);
        let (pos, is_err, tag_len) = match (next_out, next_err) {
            (None, None) => break,
            (Some(o), None) => (o, false, stdout_tag.len()),
            (None, Some(e)) => (e, true, stderr_tag.len()),
            (Some(o), Some(e)) => {
                if o < e {
                    (o, false, stdout_tag.len())
                } else {
                    (e, true, stderr_tag.len())
                }
            }
        };
        if to_err {
            stderr.push_str(&rest[..pos])
        } else {
            stdout.push_str(&rest[..pos])
        }
        to_err = is_err;
        rest = &rest[pos + tag_len..];
    }
    if to_err {
        stderr.push_str(rest)
    } else {
        stdout.push_str(rest)
    }
    (stdout, stderr)
}

fn report(merged: &str, marker: &str) -> Option<(usize, Value)> {
    let index = merged.rfind(marker)?;
    let encoded = merged[index + marker.len()..].trim();
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.is_object().then_some((index, value))
}

fn output_limit(config: &Config) -> usize {
    env::max_output_chars(config)
}

pub struct ExecuteCodeTool;

#[async_trait]
impl Tool for ExecuteCodeTool {
    fn name(&self) -> &str {
        "execute_code"
    }
    fn toolset(&self) -> &str {
        "terminal"
    }
    fn winds_down(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "Run a short Python program and get back its stdout, stderr and exit code. Use it to \
         compute, parse or reshape data in one step instead of chaining shell commands. The \
         program runs in the session's working directory through the active terminal backend, \
         so it sees the same files the other tools do; it cannot read stdin. A program that \
         deletes or overwrites things needs the user's approval, exactly like a shell command."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "The Python program to run."},
                "timeout": {"type": "integer", "description": "Seconds before it is killed (default from config)."},
            },
            "required": ["code"],
        })
    }
    fn is_available(&self, _config: &Config) -> bool {
        interpreter().is_some()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let code = match args.get("code") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            _ => return error("code is required: pass the Python program to run."),
        };
        let chars = code.chars().count();
        if chars > MAX_CODE_CHARS {
            return error(format!(
                "code is too long ({chars} characters); the limit is {MAX_CODE_CHARS}. \
                 Write the data to a file and have the program read it instead."
            ));
        }
        // A container or remote host runs the program with its own `python3`.
        let remote = match crate::environments::environment_for(ctx) {
            Ok(r) => r,
            Err(message) => return error(message),
        };
        let python = match (&remote, interpreter()) {
            (Some(_), _) => std::path::PathBuf::from("python3"),
            (None, Some(p)) => p,
            (None, None) => return error("no Python interpreter (python3) was found on PATH"),
        };
        let cwd = match &remote {
            Some(environment) => std::path::PathBuf::from(environment.cwd()),
            None => env::session_cwd(ctx),
        };
        let decision = guard::check_command(&code, &cwd, true, ctx).await;
        if !decision.approved {
            return error_with(decision.reason, json!({"status": "blocked"}));
        }
        let timeout = match arg_int(&args, "timeout") {
            Ok(v) => {
                v.unwrap_or(env::default_timeout(&ctx.config) as i64).clamp(1, MAX_TIMEOUT_SECONDS) as u64
            }
            Err(()) => return error("timeout must be an integer number of seconds"),
        };
        let limit = output_limit(&ctx.config);
        let runner = runner_source(&code, limit);
        let command = format!("{} -", shell_words::quote(&python.to_string_lossy()));
        let result = match &remote {
            Some(environment) => {
                let stdin = Some(runner.source.clone());
                environment
                    .execute(&command, None, timeout, stdin, 2 * limit + OUTPUT_HEADROOM, &ctx.cancel)
                    .await
            }
            None => {
                let opts = ExecOptions {
                    cwd,
                    track_key: None,
                    timeout,
                    stdin: Some(runner.source.clone()),
                    max_output_chars: 2 * limit + OUTPUT_HEADROOM,
                    env: env::child_env(ctx),
                };
                env::execute(&command, opts, &ctx.cancel).await
            }
        };

        let rep = report(&result.output, &runner.report_marker);
        let mut merged: &str = match &rep {
            Some((index, _)) => &result.output[..*index],
            None => &result.output,
        };
        for note in ENVIRONMENT_NOTES {
            if let Some(i) = merged.find(note) {
                merged = &merged[..i];
            }
        }
        let (mut stdout, mut stderr) = split_streams(merged, &runner.stdout_tag, &runner.stderr_tag);
        let rep = rep.map(|(_, v)| v).unwrap_or_else(|| json!({}));
        if rep.get("stdout_truncated").and_then(Value::as_bool).unwrap_or(false) || result.truncated {
            stdout.push_str(&format!("\n[stdout truncated at {limit} characters]"));
        }
        if rep.get("stderr_truncated").and_then(Value::as_bool).unwrap_or(false) {
            stderr.push_str(&format!("\n[stderr truncated at {limit} characters]"));
        }
        let exit_code = rep.get("exit_code").and_then(Value::as_i64).unwrap_or(result.exit_code as i64);
        let mut payload = json!({"stdout": guard::redact(&stdout), "stderr": guard::redact(&stderr), "exit_code": exit_code});
        if result.timed_out {
            payload["error"] =
                json!(format!("timed out after {timeout}s; the program and its child processes were killed"));
            payload["exit_code"] = json!(124);
        } else if result.interrupted {
            payload["error"] = json!("interrupted");
            payload["exit_code"] = json!(130);
        }
        payload.to_string()
    }
}
