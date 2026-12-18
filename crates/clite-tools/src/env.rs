//! The local execution environment (port of `environments/local.py`, `base.py`, `capture.py`):
//! one working directory per task that persists between commands, and running a command to
//! completion in its own process group with timeout, interrupt and capped output.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::{CancellationToken, Config, ToolContext};
use once_cell::sync::Lazy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 180;
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 50_000;
const KILL_GRACE: Duration = Duration::from_secs(2);
const READER_JOIN: Duration = Duration::from_secs(2);

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub output: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub interrupted: bool,
    pub truncated: bool,
}

impl ExecResult {
    fn failed(output: impl Into<String>, exit_code: i32) -> Self {
        ExecResult {
            output: output.into(),
            exit_code,
            timed_out: false,
            interrupted: false,
            truncated: false,
        }
    }
}

// ── per-task working directory ────────────────────────────────────────────────────────────

static CWDS: Lazy<Mutex<HashMap<String, PathBuf>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// The key of the task's environment: `task_id`, else `session_id`, else `"default"`.
pub fn task_key(ctx: &ToolContext) -> String {
    if !ctx.task_id.is_empty() {
        ctx.task_id.clone()
    } else if !ctx.session_id.is_empty() {
        ctx.session_id.clone()
    } else {
        "default".to_string()
    }
}

fn expand_user(path: &str) -> PathBuf {
    if path == "~"
        && let Some(h) = dirs::home_dir()
    {
        return h;
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(h) = dirs::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(path)
}

fn initial_cwd(ctx: &ToolContext) -> PathBuf {
    if !ctx.cwd.as_os_str().is_empty() {
        return ctx.cwd.clone();
    }
    let configured = ctx.config.get_str("terminal.cwd");
    if !configured.trim().is_empty() {
        return expand_user(configured.trim());
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The task's current directory. The first call for a task decides where it starts
/// (`ctx.cwd`, else `terminal.cwd`, else the process's); `cd` in the terminal moves it.
pub fn session_cwd(ctx: &ToolContext) -> PathBuf {
    let key = task_key(ctx);
    let mut map = CWDS.lock().unwrap();
    map.entry(key).or_insert_with(|| initial_cwd(ctx)).clone()
}

pub(crate) fn set_session_cwd(key: &str, cwd: PathBuf) {
    CWDS.lock().unwrap().insert(key.to_string(), cwd);
}

/// Forget a task's environment: its working directory, its background processes, and its
/// container or remote connections.
pub fn reset_environment(task_id: &str) {
    let key = if task_id.is_empty() { "default" } else { task_id };
    CWDS.lock().unwrap().remove(key);
    crate::tools::process::kill_all(Some(key));
    crate::environments::cleanup_environment(key);
}

/// Absolute form of `path` as the file tools see it: `~` expanded, relative to the task cwd.
pub fn resolve_path(ctx: &ToolContext, path: &str) -> PathBuf {
    let expanded = expand_user(path);
    if expanded.is_absolute() { expanded } else { normalize(&session_cwd(ctx).join(expanded)) }
}

/// Lexically drop `.` components (keeps `..`, like `Path(cwd) / p` in Python).
fn normalize(path: &Path) -> PathBuf {
    path.components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect()
}

/// `terminal.timeout` (default 180).
pub fn default_timeout(config: &Config) -> u64 {
    config.get_u64("terminal.timeout").filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_SECONDS)
}

/// `tool_output.max_chars` (default 50 000).
pub fn max_output_chars(config: &Config) -> usize {
    config
        .get_u64("tool_output.max_chars")
        .filter(|t| *t > 0)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_OUTPUT_CHARS)
}

/// `bash` from PATH, else `/bin/sh`.
#[cfg(unix)]
pub fn find_shell() -> PathBuf {
    static SHELL: Lazy<PathBuf> = Lazy::new(|| which("bash").unwrap_or_else(|| PathBuf::from("/bin/sh")));
    SHELL.clone()
}

/// Git Bash (from PATH, next to `git`, or under Program Files), else `%COMSPEC%` (cmd.exe).
/// `System32\bash.exe` is the WSL launcher, not Git Bash, and is never picked.
#[cfg(windows)]
pub fn find_shell() -> PathBuf {
    static SHELL: Lazy<PathBuf> = Lazy::new(|| {
        let mut candidates: Vec<PathBuf> = which("bash").into_iter().collect();
        if let Some(git) = which("git")
            && let Some(root) = git.parent().and_then(Path::parent)
        {
            candidates.push(root.join("bin").join("bash.exe"));
        }
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(var).filter(|d| !d.is_empty()) {
                candidates.push(PathBuf::from(dir).join("Git").join("bin").join("bash.exe"));
            }
        }
        let in_system32 = |p: &Path| {
            p.components().any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("system32"))
        };
        candidates.into_iter().find(|p| p.is_file() && !in_system32(p)).unwrap_or_else(|| {
            std::env::var_os("COMSPEC")
                .filter(|c| !c.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("cmd.exe"))
        })
    });
    SHELL.clone()
}

/// Whether `shell` is cmd.exe, which takes `/c` and batch syntax instead of `-c`.
pub(crate) fn is_cmd_shell(shell: &Path) -> bool {
    cfg!(windows)
        && shell
            .file_name()
            .map(|n| {
                let n = n.to_string_lossy();
                n.eq_ignore_ascii_case("cmd") || n.eq_ignore_ascii_case("cmd.exe")
            })
            .unwrap_or(false)
}

/// The first executable `name` on PATH (on Windows also `name` plus each `%PATHEXT%` suffix).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        for ext in path_extensions() {
            let mut with_ext = candidate.clone().into_os_string();
            with_ext.push(&ext);
            let with_ext = PathBuf::from(with_ext);
            if is_executable(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

/// The program to start for a bare command name. On Windows `Command::new` looks for
/// `name.exe` only, so `npx` (npx.cmd) and other scripts on PATH are found here first;
/// elsewhere, and for a path or a name with an extension, `name` is returned as is.
pub fn program(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let path = Path::new(name);
        if path.extension().is_none()
            && path.components().count() == 1
            && let Some(found) = which(name)
        {
            return found;
        }
    }
    PathBuf::from(name)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Windows has no execute bit: a file with an extension from `%PATHEXT%` runs.
#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    let Some(ext) = path.extension() else { return false };
    let ext = format!(".{}", ext.to_string_lossy());
    path.is_file() && path_extensions().iter().any(|e| e.eq_ignore_ascii_case(&ext))
}

#[cfg(windows)]
fn path_extensions() -> Vec<String> {
    let raw = std::env::var("PATHEXT").ok().filter(|v| !v.trim().is_empty());
    raw.as_deref()
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(str::trim)
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .map(String::from)
        .collect()
}

/// The environment of a child process: the gate's scrubbed environment plus the pager and
/// terminal settings every command gets.
pub(crate) fn child_env(ctx: &ToolContext) -> Vec<(String, String)> {
    let mut env = crate::guard::scrubbed_env(ctx);
    if !env.iter().any(|(k, _)| k == "TERM") {
        env.push(("TERM".into(), "dumb".into()));
    }
    env.retain(|(k, _)| k != "PAGER" && k != "GIT_PAGER");
    env.push(("PAGER".into(), "cat".into()));
    env.push(("GIT_PAGER".into(), "cat".into()));
    env
}

/// Signal a whole process group (every command starts its own: its pid is the group id).
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: killpg only sends a signal; a stale group id fails with ESRCH, which is ignored.
    unsafe {
        libc::killpg(pid as libc::pid_t, signal);
    }
}

/// End the command's whole process tree: Windows has no process-group signals, and no gentle
/// stop for a console program, so both steps force it.
#[cfg(windows)]
pub(crate) fn kill_group(pid: u32, _force: bool) {
    clite_core::process::kill_tree(pid);
}

/// Merged output, kept up to a byte budget.
struct Sink {
    data: Vec<u8>,
    cap: usize,
    dropped: bool,
}

async fn drain<R: tokio::io::AsyncRead + Unpin>(mut reader: R, sink: Arc<Mutex<Sink>>) {
    let mut buf = vec![0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut s = sink.lock().unwrap();
                let room = s.cap.saturating_sub(s.data.len());
                let take = room.min(n);
                s.data.extend_from_slice(&buf[..take]);
                if take < n {
                    s.dropped = true;
                }
            }
        }
    }
}

/// What to run and how.
pub struct ExecOptions {
    pub cwd: PathBuf,
    /// Task key whose cwd follows where the command leaves the shell (`None`: an explicit workdir).
    pub track_key: Option<String>,
    pub timeout: u64,
    pub stdin: Option<String>,
    pub max_output_chars: usize,
    pub env: Vec<(String, String)>,
}

/// Run `command` through the shell to completion (port of `LocalEnvironment.execute` and
/// `capture`): stdout and stderr merged, output capped at `max_output_chars`, the process group
/// stopped on timeout (exit 124) or interrupt (exit 130).
pub async fn execute(command: &str, opts: ExecOptions, cancel: &CancellationToken) -> ExecResult {
    if !opts.cwd.is_dir() {
        return ExecResult::failed(format!("working directory does not exist: {}", opts.cwd.display()), 1);
    }
    let cwd_file = opts
        .track_key
        .as_ref()
        .map(|_| std::env::temp_dir().join(format!("clite-cwd-{}", uuid::Uuid::new_v4().simple())));
    let shell = find_shell();
    let mut cmd = tokio::process::Command::new(&shell);
    // cmd.exe (Windows without Git Bash) runs the command from a batch file instead.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut batch_file: Option<PathBuf> = None;
    if is_cmd_shell(&shell) {
        #[cfg(windows)]
        match write_batch(command, cwd_file.as_deref()) {
            Ok(file) => {
                cmd.args(["/d", "/s", "/c"])
                    .raw_arg(format!("chcp 65001 >nul & call \"{}\"", file.display()));
                batch_file = Some(file);
            }
            Err(e) => return ExecResult::failed(format!("could not start command: {e}"), 126),
        }
    } else {
        let mut script = format!("exec 2>&1\n{command}");
        if let Some(file) = &cwd_file {
            let quoted = shell_words::quote(&shell_path(file)).into_owned();
            let pwd = if cfg!(windows) { "pwd -W" } else { "pwd -P" };
            script = format!("{script}\n__clite_ec=$?\n{pwd} > {quoted} 2>/dev/null\nexit $__clite_ec");
        }
        cmd.arg("-c").arg(&script);
    }
    cmd.current_dir(&opts.cwd)
        .env_clear()
        .envs(opts.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(if opts.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(clite_core::process::CREATE_NEW_PROCESS_GROUP);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            for f in cwd_file.iter().chain(&batch_file) {
                let _ = std::fs::remove_file(f);
            }
            return ExecResult::failed(format!("could not start command: {e}"), 126);
        }
    };
    let pid = child.id().unwrap_or(0);
    let result =
        capture(child, opts.stdin.clone(), opts.timeout, opts.max_output_chars, cancel, Stop::Group(pid))
            .await;
    let (timed_out, interrupted) = (result.timed_out, result.interrupted);
    if let Some(file) = &cwd_file {
        if !(timed_out || interrupted)
            && let (Ok(text), Some(key)) = (std::fs::read_to_string(file), &opts.track_key)
        {
            let new_cwd = PathBuf::from(text.trim());
            if !text.trim().is_empty() && new_cwd.is_dir() {
                set_session_cwd(key, new_cwd);
            }
        }
        let _ = std::fs::remove_file(file);
    }
    if let Some(file) = &batch_file {
        let _ = std::fs::remove_file(file);
    }
    result
}

/// `path` as a POSIX shell writes it: forward slashes, which Git Bash also takes on Windows.
fn shell_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) { text.replace('\\', "/") } else { text.into_owned() }
}

/// A batch file that runs `command` under cmd.exe and keeps its exit code; with `cwd_file`,
/// it also records the directory the command left the shell in (port of the Python
/// `LocalEnvironment.execute` for cmd.exe: `ERRORLEVEL` and `CD` expand on later lines).
#[cfg(windows)]
fn write_batch(command: &str, cwd_file: Option<&Path>) -> std::io::Result<PathBuf> {
    let file = std::env::temp_dir().join(format!("clite-command-{}.cmd", uuid::Uuid::new_v4().simple()));
    let mut text = format!("@echo off\n{command}\nset \"__clite_ec=%errorlevel%\"\n");
    if let Some(cwd) = cwd_file {
        text.push_str(&format!("cd > \"{}\"\n", cwd.display()));
    }
    text.push_str("exit /b %__clite_ec%\n");
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    std::fs::write(&file, text)?;
    Ok(file)
}

/// How [`capture`] ends a command that timed out or was interrupted.
pub(crate) enum Stop {
    /// A local shell: signal its whole process group (SIGTERM, then SIGKILL).
    Group(u32),
    /// A client (`docker exec`, `ssh`) whose command lives elsewhere: kill the client only;
    /// the remote side keeps its own state.
    Client,
}

/// Wait for a started command (port of `capture.capture`): feed `stdin`, collect stdout and
/// stderr merged up to `limit` characters, and stop it on timeout (exit 124) or interrupt
/// (exit 130). Every backend waits the same way, so the result reads the same on all of them.
pub(crate) async fn capture(
    mut child: tokio::process::Child,
    stdin: Option<String>,
    timeout: u64,
    limit: usize,
    cancel: &CancellationToken,
    stop: Stop,
) -> ExecResult {
    // Characters are at most 4 bytes; keep enough bytes for `limit` characters plus one.
    let sink = Arc::new(Mutex::new(Sink {
        data: Vec::new(),
        cap: limit.saturating_mul(4).saturating_add(4),
        dropped: false,
    }));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(tokio::spawn(drain(out, sink.clone())));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(tokio::spawn(drain(err, sink.clone())));
    }
    if let (Some(data), Some(mut stdin)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(data.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let timeout = timeout.max(1);
    let mut timed_out = false;
    let mut interrupted = false;
    let mut status = None;
    tokio::select! {
        s = child.wait() => status = s.ok(),
        _ = tokio::time::sleep(Duration::from_secs(timeout)) => timed_out = true,
        _ = cancel.cancelled() => interrupted = true,
    }
    if timed_out || interrupted {
        match stop {
            Stop::Group(pid) => {
                kill_group(pid, false);
                match tokio::time::timeout(KILL_GRACE, child.wait()).await {
                    Ok(s) => {
                        status = s.ok();
                        // A cooperative leader can exit before a child that ignores SIGTERM.
                        kill_group(pid, true);
                    }
                    Err(_) => {
                        kill_group(pid, true);
                        status = child.wait().await.ok();
                    }
                }
            }
            Stop::Client => {
                // A client that does not die in time is left to the system, not the turn.
                let _ = child.start_kill();
                if let Ok(s) = tokio::time::timeout(KILL_GRACE, child.wait()).await {
                    status = s.ok();
                }
            }
        }
    }
    for reader in readers {
        let abort = reader.abort_handle();
        if tokio::time::timeout(READER_JOIN, reader).await.is_err() {
            abort.abort();
        }
    }

    let (bytes, dropped) = {
        let s = sink.lock().unwrap();
        (s.data.clone(), s.dropped)
    };
    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
    let mut truncated = dropped;
    let mut output = if crate::util::char_len(&text) > limit {
        truncated = true;
        crate::util::take_chars(&text, limit).to_string()
    } else {
        text
    };
    if truncated {
        output.push_str(&format!("\n[output truncated at {limit} characters]"));
    }
    let mut exit_code = status.map(exit_code_of).unwrap_or(-1);
    if timed_out {
        output.push_str(&format!("\n[command timed out after {timeout}s and was killed]"));
        exit_code = 124;
    } else if interrupted {
        output.push_str("\n[command interrupted]");
        exit_code = 130;
    }

    ExecResult { output, exit_code, timed_out, interrupted, truncated }
}

pub(crate) fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.code().unwrap_or_else(|| status.signal().map(|s| -s).unwrap_or(-1))
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}
