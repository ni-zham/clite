//! Running a client program (`docker`, `ssh`) whose real work happens elsewhere: quoting for
//! the remote shell, a blocking run for container and connection management, and a started
//! client for [`crate::env::capture`].

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
}

/// Run a client to completion and return its stdout followed by its stderr (port of
/// `subprocess.run(..., capture_output=True)` in the Docker and SSH backends).
pub fn run_blocking(run: ClientRun<'_>) -> ExecResult {
    let Some((program, args)) = run.argv.split_first() else {
        return failed("empty command", 126);
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if run.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = run.env {
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return failed(format!("{} is not installed or not on PATH", run.label), 127);
        }
        Err(e) => return failed(format!("could not run {}: {e}", run.label), 126),
    };
    let writer = match (run.stdin, child.stdin.take()) {
        (Some(data), Some(mut pipe)) => {
            let data = data.to_vec();
            Some(std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            }))
        }
        _ => None,
    };
    let readers: Vec<_> = [
        child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>),
        child.stderr.take().map(|e| Box::new(e) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .map(|pipe| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut out);
            }
            out
        })
    })
    .collect();
    let deadline = Instant::now() + run.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let mut output = Vec::new();
    for reader in readers {
        output.extend(reader.join().unwrap_or_default());
    }
    let Some(status) = status else {
        let mut result =
            failed(format!("{} command timed out after {}s", run.label, run.timeout.as_secs()), 124);
        result.timed_out = true;
        return result;
    };
    ExecResult {
        output: String::from_utf8_lossy(&output).into_owned(),
        exit_code: crate::env::exit_code_of(status),
        timed_out: false,
        interrupted: false,
        truncated: false,
    }
}

pub fn failed(output: impl Into<String>, exit_code: i32) -> ExecResult {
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
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    if let Some(env) = env {
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    cmd.spawn()
}
