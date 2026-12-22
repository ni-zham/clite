//! Running a client program (`docker`, `ssh`) whose real work happens elsewhere: quoting for
//! the remote shell, a blocking run for container and connection management, and a started
//! client for [`crate::env::capture`].

use std::process::{Command, Stdio};
use std::time::Duration;

use clite_core::{CancellationToken, process};

use crate::env::ExecResult;

/// `shlex.quote`: a word the POSIX shell reads back unchanged.
pub fn quote(word: &str) -> String {
    if word.is_empty() {
        return "''".into();
    }
    let safe = word.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe { word.to_string() } else { format!("'{}'", word.replace('\'', "'\"'\"'")) }
}

/// `os.path.expanduser` for a path on this machine (`~` and `~/...`).
pub fn expand_user(path: &str) -> String {
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = dirs::home_dir()
    {
        return format!("{}{}", home.to_string_lossy(), &path[1..]);
    }
    path.to_string()
}

/// A configured client binary, else `name` found on PATH, else the bare `name`.
pub fn binary(configured: &str, name: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return expand_user(configured);
    }
    crate::env::which(name).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string())
}

/// How a client run is set up.
pub struct ClientRun<'a> {
    /// The client's name in messages ("docker", "ssh").
    pub label: &'a str,
    pub argv: &'a [String],
    /// The whole environment of the client; `None` inherits this process's.
    pub env: Option<&'a [(String, String)]>,
    pub stdin: Option<&'a [u8]>,
    pub timeout: Duration,
    /// Ends the client when it fires.
    pub stop: &'a CancellationToken,
}

/// Run a client to completion and return its stdout followed by its stderr (port of
/// `subprocess.run(..., capture_output=True)` in the Docker and SSH backends).
pub fn run_blocking(run: ClientRun<'_>) -> ExecResult {
    match run_apart(run) {
        Ok((code, stdout, stderr)) => result(String::from_utf8_lossy(&[stdout, stderr].concat()), code),
        Err(result) => result,
    }
}

/// [`run_blocking`] with the exit code, stdout and stderr each by itself; `Err` when the client
/// could not run, ran out of time or was stopped.
pub fn run_apart(run: ClientRun<'_>) -> Result<(i32, Vec<u8>, Vec<u8>), ExecResult> {
    let Some((program, args)) = run.argv.split_first() else {
        return Err(result("empty command", 126));
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(env) = run.env {
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let done = match process::run_until(&mut cmd, run.stdin.map(<[u8]>::to_vec), run.timeout, run.stop) {
        Ok(done) => done,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(result(format!("{} is not installed or not on PATH", run.label), 127));
        }
        Err(e) => return Err(result(format!("could not run {}: {e}", run.label), 126)),
    };
    match done.status {
        Some(status) => Ok((crate::env::exit_code_of(status), done.stdout, done.stderr)),
        None if run.stop.is_cancelled() => Err(interrupted()),
        None => {
            let message = format!("{} command timed out after {}s", run.label, run.timeout.as_secs());
            Err(ExecResult { timed_out: true, ..result(message, 124) })
        }
    }
}

/// The result of a command that was stopped before it could start.
pub fn interrupted() -> ExecResult {
    ExecResult { interrupted: true, ..result("[command interrupted]", 130) }
}

pub fn result(output: impl Into<String>, exit_code: i32) -> ExecResult {
    ExecResult { output: output.into(), exit_code, timed_out: false, interrupted: false, truncated: false }
}

/// Start a client whose output [`crate::env::capture`] collects.
pub fn spawn(
    argv: &[String],
    env: Option<&[(String, String)]>,
    with_stdin: bool,
) -> std::io::Result<tokio::process::Child> {
    let (program, args) = argv.split_first().ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(if with_stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process::own_group(cmd.as_std_mut());
    if let Some(env) = env {
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    cmd.spawn()
}
