//! SSH execution: one connection per task to a configured host (port of
//! `environments/ssh.py`).
//!
//! Commands run on the remote host over the system `ssh` binary (no extra dependency),
//! reusing ControlMaster so the whole session shares one authenticated connection. The file
//! tools reach the remote files over the same connection with POSIX tools (`cat`, `base64`,
//! `ls`-like loops, `mkdir`): they still decide what to read and write and how to validate
//! it, and this backend only transports the bytes. `search_files` runs its whole walk as one
//! `remote_search` program on the host's `python3`.
//!
//! Config (`terminal.ssh.*`): `host` (required), `port`, `key`, `known_hosts`, `cwd`, and
//! `binary` (clite-rust only: the client to run, default `ssh` on PATH). The key is a path,
//! passed as `-i`. Nothing from `.env` or a provider key is forwarded: `SendEnv` is never set.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use clite_core::{CancellationToken, Config};
use serde::Serialize;
use serde_json::Value;

use super::client::{self, ClientRun, expand_user, quote};
use super::hosts::Host;
use crate::env::{ExecResult, Stop};

/// The `search_files` walk as a standalone Python program, sent to the remote `python3`.
pub const REMOTE_SEARCH_SOURCE: &str = include_str!("remote_search.py");
pub const RESULT_MARKER: &str = "clite-remote-search-result:";
const LIST_MARKER: &str = "clite-ls-entry";
/// A search reply holds at most 500 lines of 300 characters plus their paths.
const SEARCH_REPLY_CHARS: usize = 4_000_000;
/// The remote walk stops itself at the deadline; the ssh call gets this much longer.
const SEARCH_TIMEOUT_MARGIN_SECS: u64 = 30;
/// Room for a file operation's reply (an 8 MB read is about 11 MB of base64).
const FILE_OUTPUT_CHARS: usize = 64_000_000;

/// Where an SSH environment connects.
#[derive(Debug, Clone, Default)]
pub struct SshSettings {
    /// `user@host` or a `~/.ssh/config` alias.
    pub host: String,
    pub port: String,
    pub key: String,
    pub known_hosts: String,
    /// The `ssh` client to run.
    pub binary: String,
}

impl SshSettings {
    /// The single `terminal.ssh` host; an empty host is refused.
    pub fn from_config(config: &Config) -> Result<(Self, String), String> {
        let host = config.get_str("terminal.ssh.host").trim().to_string();
        if host.is_empty() {
            return Err("terminal.ssh.host is empty; set it in config.yaml \
                        (e.g. `terminal.ssh.host: me@build-box`) to use the SSH backend"
                .into());
        }
        let settings = SshSettings {
            host,
            port: config.get_str("terminal.ssh.port"),
            key: config.get_str("terminal.ssh.key"),
            known_hosts: config.get_str("terminal.ssh.known_hosts"),
            binary: client::binary(&config.get_str("terminal.ssh.binary"), "ssh"),
        };
        Ok((settings, config.get_str("terminal.ssh.cwd")))
    }

    /// A machine of the `hosts` inventory.
    pub fn for_host(host: &Host, config: &Config) -> (Self, String) {
        let settings = SshSettings {
            host: host.target(),
            port: host.port.clone(),
            key: host.key.clone(),
            known_hosts: host.known_hosts.clone(),
            binary: client::binary(&config.get_str("terminal.ssh.binary"), "ssh"),
        };
        (settings, host.cwd.clone())
    }
}

/// An entry of a remote directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub size: u64,
}

/// What a remote path is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileInfo {
    pub exists: bool,
    pub is_dir: bool,
    pub is_file: bool,
    pub size: u64,
}

/// A remote file's text: `size` in bytes, `binary` when a NUL byte showed in its first 4 KiB.
#[derive(Debug, Clone, Default)]
pub struct FileRead {
    pub content: String,
    pub size: u64,
    pub binary: bool,
}

/// One `search_files` walk, handed whole to the remote host (fields in Python's order).
#[derive(Debug, Clone, Serialize)]
pub struct SearchRequest {
    pub target: String,
    pub root: String,
    pub base: String,
    pub pattern: String,
    pub limit: usize,
    pub ignore_case: bool,
    pub file_glob: String,
    pub skip_dirs: Vec<String>,
    pub max_depth: usize,
    pub max_file_bytes: u64,
    pub max_line_chars: usize,
    pub line_check_interval: usize,
    pub deadline_secs: u64,
    pub max_files: usize,
}

/// What the remote search found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchReply {
    pub files: Vec<String>,
    pub matches: Vec<(String, u64, String)>,
    pub note: String,
    pub error: String,
}

/// Commands and file operations on a remote host over one ssh connection.
#[derive(Debug, Clone)]
pub struct SshEnvironment {
    pub settings: SshSettings,
    cwd: String,
    timeout: u64,
    control_path: String,
    connected: Arc<Mutex<bool>>,
}

impl SshEnvironment {
    /// `cwd` empty: the login directory. The control socket lives in `<home>/ssh`.
    pub fn new(settings: SshSettings, cwd: &str, timeout: u64, home: &Path) -> Self {
        let dir = home.join("ssh");
        let _ = std::fs::create_dir_all(&dir);
        let control = dir.join(format!("conn-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]));
        SshEnvironment {
            settings,
            cwd: if cwd.trim().is_empty() { ".".into() } else { cwd.to_string() },
            timeout,
            control_path: control.to_string_lossy().into_owned(),
            connected: Arc::new(Mutex::new(false)),
        }
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn default_timeout(&self) -> u64 {
        self.timeout
    }

    pub fn host(&self) -> &str {
        &self.settings.host
    }

    pub fn control_path(&self) -> &str {
        &self.control_path
    }

    fn port_and_key(&self, argv: &mut Vec<String>) {
        let port = self.settings.port.trim();
        if !port.is_empty() && port != "22" {
            argv.extend(["-p".to_string(), port.to_string()]);
        }
        if !self.settings.key.is_empty() {
            argv.extend(["-i".to_string(), expand_user(&self.settings.key)]);
        }
    }

    fn known_hosts(&self, argv: &mut Vec<String>) {
        if !self.settings.known_hosts.is_empty() {
            argv.extend([
                "-o".to_string(),
                format!("UserKnownHostsFile={}", expand_user(&self.settings.known_hosts)),
            ]);
        }
    }

    /// `ssh` with the shared-connection options. Windows' OpenSSH cannot share a connection
    /// (its control socket is a Unix socket), so there each command connects on its own.
    pub fn base_argv(&self) -> Vec<String> {
        let mut argv: Vec<String> = vec![self.settings.binary.clone(), "-o".into(), "BatchMode=yes".into()];
        if cfg!(windows) {
            argv.extend(["-o".to_string(), "ControlMaster=no".to_string()]);
        } else {
            argv.extend([
                "-o".to_string(),
                "ControlMaster=auto".to_string(),
                "-o".to_string(),
                format!("ControlPath={}", self.control_path),
                "-o".to_string(),
                "ControlPersist=600".to_string(),
            ]);
        }
        self.port_and_key(&mut argv);
        self.known_hosts(&mut argv);
        argv
    }

    /// The full command line running `remote_command` on the host.
    pub fn command_argv(&self, remote_command: &str) -> Vec<String> {
        let mut argv = self.base_argv();
        argv.extend(["--".to_string(), self.settings.host.clone(), remote_command.to_string()]);
        argv
    }

    /// `cd <workdir>; <command>` as the remote shell runs it.
    pub fn remote_script(&self, workdir: Option<&str>, command: &str) -> String {
        let workdir = match workdir {
            Some(w) => self.resolve_path(w),
            None => self.cwd.clone(),
        };
        format!("cd {} 2>/dev/null; {command}", quote(&workdir))
    }

    /// Run `remote_command` over the shared connection to completion (blocking); stdout then
    /// stderr.
    pub fn run_ssh(&self, remote_command: &str, timeout: Duration, stdin: Option<&[u8]>) -> ExecResult {
        let argv = self.command_argv(remote_command);
        client::run_blocking(ClientRun { label: "ssh", argv: &argv, env: None, stdin, timeout })
    }

    /// Open the shared connection once (blocking).
    pub fn start(&self) -> Result<(), String> {
        let mut connected = self.connected.lock().unwrap();
        if *connected {
            return Ok(());
        }
        let probe = self.run_ssh("true", Duration::from_secs(30), None);
        if probe.exit_code != 0 {
            return Err(format!("could not connect to {}: {}", self.settings.host, probe.output.trim()));
        }
        *connected = true;
        Ok(())
    }

    /// Close the shared master connection (blocking): `ssh -O exit`.
    pub fn cleanup(&self) {
        {
            let mut connected = self.connected.lock().unwrap();
            if !*connected {
                return;
            }
            *connected = false;
        }
        if cfg!(windows) {
            // No shared master connection to close.
            return;
        }
        let mut argv = self.base_argv();
        argv.extend(["-O".to_string(), "exit".to_string(), "--".to_string(), self.settings.host.clone()]);
        client::run_blocking(ClientRun {
            label: "ssh",
            argv: &argv,
            env: None,
            stdin: None,
            timeout: Duration::from_secs(10),
        });
    }

    /// A remote path made absolute against the working directory (`~` is expanded on this
    /// machine, as the Python backend does).
    pub fn resolve_path(&self, path: &str) -> String {
        let expanded = expand_user(path);
        if expanded.starts_with('/') {
            return expanded;
        }
        posix_join(&self.cwd, &expanded)
    }

    /// Run `command` on the host and wait for it: output merged, capped, and stopped on
    /// timeout or interrupt by killing the client.
    pub async fn execute(
        &self,
        command: &str,
        workdir: Option<&str>,
        timeout: u64,
        stdin: Option<String>,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        let me = self.clone();
        match tokio::task::spawn_blocking(move || me.start()).await {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return client::failed(message, 126),
            Err(e) => return client::failed(format!("could not run ssh: {e}"), 126),
        }
        let argv = self.command_argv(&self.remote_script(workdir, command));
        let child = match client::spawn(&argv, None, stdin.is_some()) {
            Ok(c) => c,
            Err(e) => return client::failed(format!("could not run ssh: {e}"), 126),
        };
        crate::env::capture(child, stdin, timeout, max_output_chars, cancel, Stop::Client).await
    }

    async fn run(&self, command: &str, timeout: u64) -> ExecResult {
        self.execute(command, None, timeout, None, FILE_OUTPUT_CHARS, &CancellationToken::new()).await
    }

    /// The command line of a background process: its own connection (a shared master would
    /// mix its stream with the session's foreground commands). Opens the shared connection
    /// first so a host that cannot be reached is reported.
    pub fn background_argv(&self, command: &str, cwd: &str) -> Result<Vec<String>, String> {
        self.start()?;
        let mut argv: Vec<String> = vec![
            self.settings.binary.clone(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ControlMaster=no".into(),
        ];
        self.port_and_key(&mut argv);
        self.known_hosts(&mut argv);
        argv.extend(["--".to_string(), self.settings.host.clone(), self.remote_script(Some(cwd), command)]);
        Ok(argv)
    }

    // ── file operations ──────────────────────────────────────────────────────────────────

    /// Whether `path` exists and what it is.
    pub async fn stat(&self, path: &str) -> FileInfo {
        let q = quote(path);
        let script = format!(
            "if [ -d {q} ]; then echo dir; elif [ -f {q} ]; then echo file; echo \"$(wc -c < {q} 2>/dev/null)\"; \
             elif [ -e {q} ]; then echo other; else echo missing; fi"
        );
        let result = self.run(&script, 30).await;
        let lines: Vec<&str> = result.output.lines().collect();
        match lines.first().copied().unwrap_or("missing") {
            "dir" => FileInfo { exists: true, is_dir: true, ..FileInfo::default() },
            "file" | "other" => {
                let size = lines.get(1).and_then(|l| l.trim().parse().ok()).unwrap_or(0);
                FileInfo { exists: true, is_dir: false, is_file: lines[0] == "file", size }
            }
            _ => FileInfo::default(),
        }
    }

    /// Read `path` as text (the first `max_bytes` bytes when given).
    pub async fn read_file(&self, path: &str, max_bytes: Option<u64>) -> Result<FileRead, String> {
        let info = self.stat(path).await;
        let q = quote(path);
        let probe = self.run(&format!("head -c 4096 {q} | cat"), 30).await;
        if probe.output.contains('\0') {
            return Ok(FileRead { content: String::new(), size: info.size, binary: true });
        }
        let raw = self.read_bytes(path, max_bytes).await?;
        Ok(FileRead { content: String::from_utf8_lossy(&raw).into_owned(), size: info.size, binary: false })
    }

    /// The bytes of `path` as they are (the first `max_bytes` when given), binary or not.
    pub async fn read_bytes(&self, path: &str, max_bytes: Option<u64>) -> Result<Vec<u8>, String> {
        let q = quote(path);
        let command = match max_bytes {
            Some(max) => format!("head -c {} {q} | base64", max * 4 / 3 + 8),
            None => format!("base64 {q}"),
        };
        let result = self.run(&command, 60).await;
        if result.exit_code != 0 {
            let message = result.output.trim();
            return Err(if message.is_empty() {
                format!("could not read {path}")
            } else {
                message.to_string()
            });
        }
        let compact: String = result.output.split_whitespace().collect();
        let mut raw = base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|e| format!("could not read {path}: {e}"))?;
        if let Some(max) = max_bytes {
            raw.truncate(max as usize);
        }
        Ok(raw)
    }

    /// The command that writes stdin (base64) to `path` through a temp file in the same
    /// directory: a partial transfer never replaces a good file.
    pub fn write_script(path: &str) -> String {
        let parent = posix_parent(path);
        let qp = quote(&parent);
        format!(
            "mkdir -p {qp} && tmp=$(mktemp {qp}/clite-write-XXXXXX) && base64 -d > \"$tmp\" && mv -f \"$tmp\" {}",
            quote(path)
        )
    }

    /// Create or replace `path` with `content`; parent directories are created.
    pub async fn write_file(&self, path: &str, content: &str) -> Result<(), String> {
        let me = self.clone();
        let path = path.to_string();
        let bytes = content.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || me.write_bytes_blocking(&path, &bytes))
            .await
            .map_err(|e| e.to_string())?
    }

    /// Create or replace `path` with `bytes` and wait (blocking): the write half of
    /// `write_file`, also used by `/rollback`, which runs outside any tool call.
    pub fn write_bytes_blocking(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.start()?;
        let result =
            self.run_ssh(&Self::write_script(path), Duration::from_secs(120), Some(encoded.as_bytes()));
        if result.exit_code != 0 {
            let message = result.output.trim();
            return Err(if message.is_empty() {
                format!("could not write {path}")
            } else {
                message.to_string()
            });
        }
        Ok(())
    }

    /// Remove the file `path` and wait (blocking), for `/rollback`.
    pub fn remove_file_blocking(&self, path: &str) -> Result<(), String> {
        self.start()?;
        let result = self.run_ssh(&format!("rm -f -- {}", quote(path)), Duration::from_secs(30), None);
        if result.exit_code != 0 {
            return Err(format!("could not delete {path}: {}", result.output.trim()));
        }
        Ok(())
    }

    /// Remove the file `path`.
    pub async fn remove_file(&self, path: &str) -> Result<(), String> {
        let result = self.run(&format!("rm -f -- {}", quote(path)), 30).await;
        if result.exit_code != 0 {
            return Err(format!("could not delete {path}: {}", result.output.trim()));
        }
        Ok(())
    }

    /// Direct children of the directory `path`.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>, String> {
        let script = format!(
            "cd {} && for f in * .[!.]*; do [ -e \"$f\" ] || continue; \
             if [ -d \"$f\" ]; then printf '{LIST_MARKER}\\td\\t%s\\t0\\n' \"$f\"; \
             else printf '{LIST_MARKER}\\tf\\t%s\\t%s\\n' \"$f\" \"$(wc -c < \"$f\" 2>/dev/null || echo 0)\"; fi; done",
            quote(path)
        );
        let result = self.run(&script, 60).await;
        if result.exit_code != 0 {
            let message = result.output.trim();
            return Err(if message.is_empty() {
                format!("could not list {path}")
            } else {
                message.to_string()
            });
        }
        let mut entries = Vec::new();
        for line in result.output.lines() {
            if !line.starts_with(LIST_MARKER) {
                continue;
            }
            let parts: Vec<&str> = line.splitn(4, '\t').collect();
            if parts.len() < 4 {
                continue;
            }
            let is_dir = parts[1] == "d";
            entries.push(DirEntry {
                name: parts[2].to_string(),
                is_dir,
                is_file: !is_dir,
                size: parts[3].trim().parse().unwrap_or(0),
            });
        }
        Ok(entries)
    }

    /// The remote command of a search: the walk runs on the host's `python3`, the program
    /// itself comes on stdin.
    pub fn search_command(request: &SearchRequest) -> String {
        let payload = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(request).unwrap_or_default().as_bytes());
        format!("command -v python3 >/dev/null 2>&1 || exit 127; exec python3 - {payload}")
    }

    /// The whole walk in one ssh call. `None` (walk file by file instead) when the host has no
    /// `python3` or the reply cannot be read.
    pub async fn search(&self, request: &SearchRequest, cancel: &CancellationToken) -> Option<SearchReply> {
        let timeout = request.deadline_secs + SEARCH_TIMEOUT_MARGIN_SECS;
        let result = self
            .execute(
                &Self::search_command(request),
                None,
                timeout,
                Some(REMOTE_SEARCH_SOURCE.to_string()),
                SEARCH_REPLY_CHARS,
                cancel,
            )
            .await;
        if result.interrupted {
            return Some(SearchReply {
                note: "search cancelled (interrupted)".into(),
                ..SearchReply::default()
            });
        }
        if result.timed_out {
            return Some(SearchReply {
                note: format!("search stopped: {} did not answer within {timeout}s", self.settings.host),
                ..SearchReply::default()
            });
        }
        let line = result.output.lines().find(|l| l.starts_with(RESULT_MARKER))?;
        let Ok(reply) = serde_json::from_str::<Value>(&line[RESULT_MARKER.len()..]) else {
            tracing::debug!(
                "unreadable remote search reply from {}; walking file by file",
                self.settings.host
            );
            return None;
        };
        let text = |key: &str| reply.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let files = reply
            .get("files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect()
            })
            .unwrap_or_default();
        let matches = reply
            .get("matches")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        let m = m.as_array()?;
                        Some((
                            m.first()?.as_str()?.to_string(),
                            m.get(1)?.as_u64()?,
                            m.get(2)?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(SearchReply { files, matches, note: text("note"), error: text("error") })
    }
}

/// `str(PurePosixPath(base) / name)`.
pub fn posix_join(base: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    let absolute = base.starts_with('/');
    for part in base.split('/').chain(name.split('/')) {
        if !part.is_empty() && part != "." {
            parts.push(part);
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// `str(PurePosixPath(path).parent)`.
pub fn posix_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => trimmed[..i].to_string(),
        None if path.starts_with('/') => "/".into(),
        None => ".".into(),
    }
}
