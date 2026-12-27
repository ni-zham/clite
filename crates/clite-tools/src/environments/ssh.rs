//! SSH execution: one connection per task to a configured host (port of
//! `environments/ssh.py`).
//!
//! Commands run on the remote host over the system `ssh` binary (no extra dependency),
//! reusing ControlMaster so the whole session shares one authenticated connection. The file
//! tools reach the remote files over the same connection with small `sh` scripts (`base64`,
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
use base64::engine::general_purpose::STANDARD as BASE64;
use clite_core::{CancellationToken, Config};
use serde::Serialize;
use serde_json::Value;

use super::client::{self, ClientRun, expand_user, quote};
use super::hosts::Host;
use crate::checkpoints::{Before, RemoteRef};
use crate::edits::{Files, too_large};
use crate::env::{ExecResult, Stop};
use crate::tools::file::FileRead;

/// The `search_files` walk as a standalone Python program, sent to the remote `python3`.
pub const REMOTE_SEARCH_SOURCE: &str = include_str!("remote_search.py");
pub const RESULT_MARKER: &str = "clite-remote-search-result:";
/// The line before a file script's answer: what the login shell prints comes before it.
const ANSWER_MARKER: &str = "clite-answer";
/// A search reply holds at most 500 lines of 300 characters plus their paths.
const SEARCH_REPLY_CHARS: usize = 4_000_000;
/// The remote walk stops itself at the deadline; the ssh call gets this much longer.
const SEARCH_TIMEOUT_MARGIN_SECS: u64 = 30;
/// How long looking at a file or directory may take, and how long moving its content.
const LOOK_LIMIT: Duration = Duration::from_secs(30);
const TRANSFER_LIMIT: Duration = Duration::from_secs(120);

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

    /// Open the shared connection once (blocking).
    pub fn start(&self, stop: &CancellationToken) -> Result<(), String> {
        self.start_with("true", stop)
    }

    /// [`SshEnvironment::start`] with another first command: `exit 0` for a Windows host,
    /// whose shell has no `true`.
    pub fn start_with(&self, probe: &str, stop: &CancellationToken) -> Result<(), String> {
        let mut connected = self.connected.lock().unwrap();
        if *connected {
            return Ok(());
        }
        let argv = self.command_argv(probe);
        let timeout = Duration::from_secs(30);
        let probe = client::run_blocking(ClientRun {
            label: "ssh",
            argv: &argv,
            env: None,
            stdin: None,
            timeout,
            stop,
        });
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
            stop: &CancellationToken::new(),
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

    /// Run `command` in `workdir` (else the working directory) on the host and wait for it:
    /// output merged, capped, and stopped on timeout or interrupt by killing the client.
    pub async fn execute(
        &self,
        command: &str,
        workdir: Option<&str>,
        timeout: u64,
        stdin: Option<String>,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        self.run(&self.remote_script(workdir, command), timeout, stdin, max_output_chars, cancel).await
    }

    async fn run(
        &self,
        remote_command: &str,
        timeout: u64,
        stdin: Option<String>,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        let (me, stop) = (self.clone(), cancel.clone());
        match tokio::task::spawn_blocking(move || me.start(&stop)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) if cancel.is_cancelled() => return client::interrupted(),
            Ok(Err(message)) => return client::result(message, 126),
            Err(e) => return client::result(format!("could not run ssh: {e}"), 126),
        }
        let argv = self.command_argv(remote_command);
        let child = match client::spawn(&argv, None, stdin.is_some()) {
            Ok(c) => c,
            Err(e) => return client::result(format!("could not run ssh: {e}"), 126),
        };
        crate::env::capture(child, stdin, timeout, max_output_chars, cancel, Stop::Client).await
    }

    /// The command line of a background process: its own connection (a shared master would
    /// mix its stream with the session's foreground commands). Opens the shared connection
    /// first so a host that cannot be reached is reported.
    pub fn background_argv(
        &self,
        command: &str,
        cwd: &str,
        stop: &CancellationToken,
    ) -> Result<Vec<String>, String> {
        self.start(stop)?;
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

    /// Run `script` in the host's `sh`, whatever the login shell is, and return what it prints
    /// (blocking); `Err` holds why it failed. It runs in the login directory, which is what the
    /// paths of [`SshEnvironment::resolve_path`] are relative to.
    fn script(&self, script: &str, stdin: Option<&[u8]>, timeout: Duration) -> Result<String, String> {
        let stop = CancellationToken::new();
        self.start(&stop)?;
        let argv =
            self.command_argv(&format!("exec sh -c {}", quote(&format!("echo {ANSWER_MARKER}; {script}"))));
        let run = ClientRun { label: "ssh", argv: &argv, env: None, stdin, timeout, stop: &stop };
        let (code, stdout, stderr) = client::run_apart(run).map_err(|failed| failed.output)?;
        let stdout = String::from_utf8_lossy(&stdout);
        let answer = stdout.split_once(&format!("{ANSWER_MARKER}\n")).map(|(_, answer)| answer);
        match answer {
            Some(answer) if code == 0 => Ok(answer.to_string()),
            _ => {
                let said = [String::from_utf8_lossy(&stderr).trim(), answer.unwrap_or(&stdout).trim()]
                    .into_iter()
                    .find(|said| !said.is_empty())
                    .map(String::from);
                Err(said.unwrap_or_else(|| format!("{} ended with exit code {code}", self.settings.host)))
            }
        }
    }

    async fn ask(&self, script: String, timeout: Duration) -> Result<String, String> {
        let me = self.clone();
        let answer = tokio::task::spawn_blocking(move || me.script(&script, None, timeout)).await;
        answer.map_err(|e| e.to_string())?
    }

    /// Whether `path` exists and what it is. A host that does not answer is an error, not a
    /// file that is missing.
    pub async fn stat(&self, path: &str) -> Result<FileInfo, String> {
        let q = quote(path);
        let script = format!(
            "if [ -d {q} ]; then echo dir; elif [ -f {q} ]; then echo file $(wc -c < {q}); \
             elif [ -e {q} ]; then echo other; else echo missing; fi"
        );
        let answer = self.ask(script, LOOK_LIMIT).await?;
        let mut words = answer.split_whitespace();
        let kind = words.next().unwrap_or_default();
        Ok(FileInfo {
            exists: kind != "missing",
            is_dir: kind == "dir",
            is_file: kind == "file",
            size: words.next().and_then(|size| size.parse().ok()).unwrap_or(0),
        })
    }

    /// Read `path` as text, its first `max_bytes` bytes.
    pub(crate) async fn read_file(&self, path: &str, max_bytes: u64) -> Result<FileRead, String> {
        let q = quote(path);
        let script = format!(
            "[ -r {q} ] || {{ echo 'permission denied' >&2; exit 1; }}; \
             echo $(wc -c < {q}); head -c {max_bytes} < {q} | base64"
        );
        let answer = self.ask(script, TRANSFER_LIMIT).await?;
        let (size, content) = answer.split_once('\n').unwrap_or_default();
        Ok(FileRead::of(&decode(content)?, size.trim().parse().unwrap_or(0)))
    }

    /// The script that writes stdin (base64 of `size` bytes) to `path` through a temp file
    /// beside it: a transfer that is cut off never replaces a good file, nor leaves the temp
    /// file. An existing file keeps its mode and owner, and a link stays a link; a new file gets
    /// the mode the host gives new files.
    fn write_script(path: &str, size: usize) -> String {
        let name = format!(".clite-write-{}", uuid::Uuid::new_v4().simple());
        format!(
            "mkdir -p {parent} || exit 1; file=$(readlink -f {path} 2>/dev/null); \
             [ -e \"$file\" ] || file={path}; tmp=$(dirname \"$file\")/{name}; \
             trap 'rm -f \"$tmp\"' EXIT; trap 'exit 1' HUP INT TERM; \
             if [ -f \"$file\" ]; then cp -p \"$file\" \"$tmp\" 2>/dev/null; \
             elif [ -e \"$file\" ]; then echo 'it is not a regular file' >&2; exit 1; fi; \
             locked=; if [ -f \"$tmp\" ] && [ ! -w \"$tmp\" ]; then locked=1; chmod u+w \"$tmp\"; fi; \
             base64 -d > \"$tmp\" || exit 1; \
             [ $(wc -c < \"$tmp\") -eq {size} ] || {{ echo 'the file did not arrive whole' >&2; exit 1; }}; \
             [ -z \"$locked\" ] || chmod u-w \"$tmp\"; mv -f \"$tmp\" \"$file\"",
            parent = quote(&posix_parent(path)),
            path = quote(path),
        )
    }

    /// Direct children of the directory `path`.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>, String> {
        let script = format!(
            "cd {} && for f in * .[!.]*; do [ -e \"$f\" ] || continue; \
             if [ -d \"$f\" ]; then printf 'd\\t0\\t%s\\n' \"$f\"; \
             else printf 'f\\t%s\\t%s\\n' $(wc -c < \"$f\" 2>/dev/null || echo 0) \"$f\"; fi; done",
            quote(path)
        );
        let answer = self.ask(script, LOOK_LIMIT).await?;
        let entry = |line: &str| {
            let mut parts = line.splitn(3, '\t');
            let (kind, size, name) = (parts.next()?, parts.next()?, parts.next()?);
            Some(DirEntry {
                name: name.to_string(),
                is_dir: kind == "d",
                is_file: kind == "f",
                size: size.trim().parse().ok()?,
            })
        };
        Ok(answer.lines().filter_map(entry).collect())
    }

    /// The remote command of a search: the walk runs on the host's `python3`, the program
    /// itself comes on stdin.
    pub fn search_command(request: &SearchRequest) -> String {
        let payload = BASE64.encode(serde_json::to_string(request).unwrap_or_default());
        format!("command -v python3 >/dev/null 2>&1 || exit 127; exec python3 - {payload}")
    }

    /// The whole walk in one ssh call. `None` (walk file by file instead) when the host has no
    /// `python3` or the reply cannot be read.
    pub async fn search(&self, request: &SearchRequest, cancel: &CancellationToken) -> Option<SearchReply> {
        let timeout = request.deadline_secs + SEARCH_TIMEOUT_MARGIN_SECS;
        let result = self
            .run(
                &Self::search_command(request),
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

/// The host's files, over the shared connection.
impl Files for SshEnvironment {
    fn machine(&self) -> &str {
        &self.settings.host
    }

    fn look(&self, path: &Path, limit: u64) -> Result<Before, String> {
        let q = quote(&path.to_string_lossy());
        let script = format!(
            "if [ -d {q} ]; then echo 'it is a directory' >&2; exit 1; \
             elif [ -f {q} ] && [ -r {q} ]; then size=$(wc -c < {q}); echo file $size; \
             if [ $size -le {limit} ]; then base64 < {q}; fi; \
             elif [ -f {q} ]; then echo unreadable; \
             elif [ -e {q} ]; then echo 'it is not a regular file' >&2; exit 1; else echo missing; fi"
        );
        let answer = self.script(&script, None, TRANSFER_LIMIT)?;
        let (about, content) = answer.split_once('\n').unwrap_or_default();
        let bytes = match about.split_once(' ') {
            None if about == "missing" => Ok(None),
            None if about == "unreadable" => Err("permission denied".to_string()),
            Some(("file", size)) => match size.trim().parse::<u64>() {
                Ok(size) if size > limit => Err(too_large(size, limit)),
                Ok(size) => match decode(content) {
                    Ok(bytes) if bytes.len() as u64 == size => Ok(Some(bytes)),
                    Ok(_) => Err("it changed while it was read".into()),
                    Err(e) => Err(e),
                },
                Err(e) => return Err(e.to_string()),
            },
            _ => return Err(format!("unexpected answer from {}: {about}", self.settings.host)),
        };
        Ok(Before { path: path.to_path_buf(), bytes, remote: Some(RemoteRef::ssh(self)) })
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let script = Self::write_script(&path.to_string_lossy(), bytes.len());
        self.script(&script, Some(BASE64.encode(bytes).as_bytes()), TRANSFER_LIMIT).map(drop)
    }

    fn remove(&self, path: &Path) -> Result<(), String> {
        let script = format!("rm -f -- {}", quote(&path.to_string_lossy()));
        self.script(&script, None, LOOK_LIMIT).map(drop)
    }
}

fn decode(lines: &str) -> Result<Vec<u8>, String> {
    let compact: String = lines.split_whitespace().collect();
    BASE64.decode(compact).map_err(|e| format!("it did not arrive whole: {e}"))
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
