//! Background processes: started with `terminal(background=true)`, managed with `process`
//! (port of `builtin/process.py`). The registry is process-wide; each process belongs to the
//! task that started it, and only that task can see it.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use clite_core::process::{EndGroup, kill_group, own_group};
use clite_core::{Tool, ToolContext};
use once_cell::sync::Lazy;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::env;
use crate::guard;
use crate::patching::py_repr;
use crate::util::{arg_int, arg_str, error};

const BUFFER_CHARS: usize = 200_000;
const MAX_PROCESSES: usize = 32;
/// Processes that have ended and are still remembered, with what they printed.
const MAX_ENDED: usize = 32;
/// How long a process that was asked to end, or was ended, gets for it.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long after a process ended its last output is waited for: only something it left running
/// still holds it open by then.
const LAST_OUTPUT: Duration = Duration::from_secs(2);
/// How long 'write' waits for the process to take its input.
const WRITE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Buffer {
    text: String,
    chars: usize,
    dropped: usize,
}

/// Text on its way into a process, and who waits to hear that it arrived.
type Typed = (Vec<u8>, oneshot::Sender<std::io::Result<()>>);

/// One background process.
pub struct ManagedProcess {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub task_id: String,
    pid: u32,
    started_at: SystemTime,
    child: Mutex<Child>,
    /// Handed over in order by a thread of its own: a process that does not read its input would
    /// hold up whoever writes to it.
    input: mpsc::Sender<Typed>,
    /// How it ended, and when that was seen.
    exit: Mutex<Option<(i32, Instant)>>,
    buffer: Mutex<Buffer>,
    drained: AtomicBool,
}

impl ManagedProcess {
    fn exit(&self) -> Option<(i32, Instant)> {
        let mut exit = self.exit.lock().unwrap();
        if exit.is_none()
            && let Ok(Some(status)) = self.child.lock().unwrap().try_wait()
        {
            *exit = Some((env::exit_code_of(status), Instant::now()));
        }
        *exit
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit().map(|(code, _)| code)
    }

    pub fn status(&self) -> &'static str {
        if self.exit_code().is_none() { "running" } else { "exited" }
    }

    fn append(&self, text: &str) {
        let mut b = self.buffer.lock().unwrap();
        b.text.push_str(text);
        b.chars += text.chars().count();
        if b.chars > BUFFER_CHARS {
            let excess = b.chars - BUFFER_CHARS;
            let cut = b.text.char_indices().nth(excess).map(|(i, _)| i).unwrap_or(b.text.len());
            b.text.drain(..cut);
            b.chars -= excess;
            b.dropped += excess;
        }
    }

    /// The buffered output (the last `tail_lines` lines when given), redacted.
    pub fn output(&self, tail_lines: Option<usize>) -> String {
        let (mut text, dropped) = {
            let b = self.buffer.lock().unwrap();
            (b.text.clone(), b.dropped)
        };
        if let Some(n) = tail_lines.filter(|n| *n > 0) {
            let lines = crate::util::splitlines(&text);
            let start = lines.len().saturating_sub(n);
            text = lines[start..].join("\n");
        }
        let prefix =
            if dropped > 0 { format!("[{dropped} earlier characters dropped]\n") } else { String::new() };
        guard::redact(&format!("{prefix}{text}"))
    }

    pub fn summary(&self) -> Map<String, Value> {
        let uptime = self.started_at.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let mut m = Map::new();
        m.insert("process_id".into(), json!(self.id));
        m.insert("command".into(), json!(self.command));
        m.insert("status".into(), json!(self.status()));
        m.insert("exit_code".into(), json!(self.exit_code()));
        m.insert("uptime_seconds".into(), json!((uptime * 10.0).round() / 10.0));
        m
    }

    /// Ended, and everything it printed is in.
    fn finished(&self) -> bool {
        self.exit()
            .is_some_and(|(_, seen)| self.drained.load(Ordering::SeqCst) || seen.elapsed() >= LAST_OUTPUT)
    }

    /// Whether there is anything left to stop: the process, or something it started that still
    /// holds its output. A process long gone is left alone, since its number can be another
    /// program's by now.
    fn stoppable(&self) -> bool {
        self.exit_code().is_none() || !self.drained.load(Ordering::SeqCst)
    }

    /// Stop the process and everything it started: SIGTERM, then SIGKILL after two seconds.
    pub fn kill(self: &Arc<Self>) {
        end(std::slice::from_ref(self));
    }
}

/// Stop `processes`, all at the same time.
fn end(processes: &[Arc<ManagedProcess>]) {
    let left: Vec<_> = processes.iter().filter(|p| p.stoppable()).collect();
    for force in [false, true] {
        // The second time also after a leader that did as asked: it can end before a child that
        // did not.
        for p in &left {
            kill_group(p.pid, force);
        }
        let deadline = Instant::now() + KILL_GRACE;
        while left.iter().any(|p| p.exit_code().is_none()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

static REGISTRY: Lazy<Mutex<HashMap<String, Arc<ManagedProcess>>>> = Lazy::new(|| Mutex::new(HashMap::new()));
/// Held from counting the running processes to entering a new one: two starts at once would
/// both see room for the last.
static STARTING: Mutex<()> = Mutex::new(());

/// Incremental UTF-8 decoding with `\r\n`/`\r` turned into `\n`.
fn decode_chunk(pending: &mut Vec<u8>, data: &[u8], last_cr: &mut bool) -> String {
    pending.extend_from_slice(data);
    let mut out = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                out.push_str(s);
                pending.clear();
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                out.push_str(std::str::from_utf8(&pending[..valid]).unwrap());
                match e.error_len() {
                    Some(bad) => {
                        out.push('\u{fffd}');
                        pending.drain(..valid + bad);
                    }
                    None => {
                        pending.drain(..valid);
                        break;
                    }
                }
            }
        }
    }
    let mut text = String::with_capacity(out.len());
    for c in out.chars() {
        if c == '\n' && *last_cr {
            *last_cr = false;
            continue;
        }
        *last_cr = c == '\r';
        text.push(if c == '\r' { '\n' } else { c });
    }
    text
}

/// Start `command` in the background for task `task_id`; returns its process id.
pub fn spawn(command: &str, cwd: &Path, task_id: &str, ctx: &ToolContext) -> Result<String, String> {
    let _starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
    room_for_one()?;
    if !cwd.is_dir() {
        return Err(format!("working directory does not exist: {}", cwd.display()));
    }
    let shell = env::find_shell();
    #[cfg(windows)]
    if env::is_cmd_shell(&shell) {
        return spawn_cmd(&shell, command, cwd, task_id, ctx);
    }
    let mut cmd = Command::new(&shell);
    cmd.arg("-c")
        .arg(format!("exec 2>&1\n{command}"))
        .current_dir(cwd)
        .env_clear()
        .envs(env::child_env(ctx))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    own_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let output = child.stdout.take().ok_or("no output pipe")?;
    register(child, Box::new(output), command, &cwd.to_string_lossy(), task_id)
}

/// Refuse another process when too many run, and forget the ones that ended longest ago.
fn room_for_one() -> Result<(), String> {
    let mut registry = REGISTRY.lock().unwrap();
    let mut ended: Vec<(Instant, String)> =
        registry.values().filter_map(|p| p.exit().map(|(_, seen)| (seen, p.id.clone()))).collect();
    if registry.len() - ended.len() >= MAX_PROCESSES {
        return Err(format!("too many background processes ({MAX_PROCESSES}); kill one first"));
    }
    ended.sort();
    for (_, id) in ended.iter().rev().skip(MAX_ENDED) {
        registry.remove(id);
    }
    Ok(())
}

/// [`spawn`] under cmd.exe: the command goes on the command line as is (cmd.exe does not
/// follow the C runtime's quoting), and stdout and stderr share one pipe as `2>&1` would.
#[cfg(windows)]
fn spawn_cmd(
    shell: &Path,
    command: &str,
    cwd: &Path,
    task_id: &str,
    ctx: &ToolContext,
) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let writer2 = writer.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(shell);
    cmd.args(["/d", "/s", "/c"])
        .raw_arg(format!("chcp 65001 >nul & {command}"))
        .current_dir(cwd)
        .env_clear()
        .envs(env::child_env(ctx))
        .stdin(Stdio::piped())
        .stdout(writer)
        .stderr(writer2);
    own_group(&mut cmd);
    let child = cmd.spawn().map_err(|e| e.to_string());
    drop(cmd);
    let mut child = child?;
    child.stdout = None;
    register(child, Box::new(reader), command, &cwd.to_string_lossy(), task_id)
}

/// Start a client (`docker exec`, `ssh`) that runs `command` elsewhere in the background
/// for task `task_id`; returns its process id. `env` is the client's whole environment
/// (`None`: this process's). Its stderr is merged into the output; killing it ends the wait.
pub fn spawn_client(
    argv: &[String],
    client_env: Option<&[(String, String)]>,
    command: &str,
    cwd: &str,
    task_id: &str,
) -> Result<String, String> {
    let _starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
    room_for_one()?;
    let (program, args) = argv.split_first().ok_or("empty command")?;
    // stdout and stderr share one pipe, as a shell's `2>&1` would.
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let writer2 = writer.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::piped()).stdout(writer).stderr(writer2);
    own_group(&mut cmd);
    if let Some(vars) = client_env {
        cmd.env_clear().envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let child = cmd.spawn().map_err(|e| e.to_string());
    // Close this side's copies of the write end so the reader sees the end of the stream.
    drop(cmd);
    let mut child = child?;
    child.stdout = None;
    register(child, Box::new(reader), command, cwd, task_id)
}

/// Enter a started process and read its output from now on. The caller holds [`STARTING`].
fn register(
    mut child: Child,
    mut output: Box<dyn Read + Send>,
    command: &str,
    cwd: &str,
    task_id: &str,
) -> Result<String, String> {
    let pid = child.id();
    // Until it is in the registry, nobody else could stop it.
    let mut group = EndGroup::new(pid);
    let id = format!("proc_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let (input, typed) = mpsc::channel();
    let stdin = child.stdin.take();
    let managed = Arc::new(ManagedProcess {
        id: id.clone(),
        command: command.to_string(),
        cwd: cwd.to_string(),
        task_id: task_id.to_string(),
        pid,
        started_at: SystemTime::now(),
        child: Mutex::new(child),
        input,
        exit: Mutex::new(None),
        buffer: Mutex::default(),
        drained: AtomicBool::new(false),
    });
    let thread = |job: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new().name(format!("clite-{id}")).spawn(job).map_err(|e| e.to_string())
    };
    if let Some(stdin) = stdin {
        thread(Box::new(move || type_into(stdin, typed)))?;
    }
    let pump = managed.clone();
    thread(Box::new(move || {
        let mut buf = vec![0u8; 8192];
        let mut pending = Vec::new();
        let mut last_cr = false;
        loop {
            match output.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let text = decode_chunk(&mut pending, &buf[..n], &mut last_cr);
                    if !text.is_empty() {
                        pump.append(&text);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if !pending.is_empty() {
            pump.append(&String::from_utf8_lossy(&pending));
        }
        pump.drained.store(true, Ordering::SeqCst);
    }))?;
    REGISTRY.lock().unwrap().insert(id.clone(), managed);
    group.let_go();
    Ok(id)
}

/// Write what is typed into a process, until it is forgotten or takes no more.
fn type_into(mut stdin: ChildStdin, typed: mpsc::Receiver<Typed>) {
    for (text, done) in typed {
        let written = stdin.write_all(&text).and_then(|()| stdin.flush());
        let failed = written.is_err();
        let _ = done.send(written);
        if failed {
            return;
        }
    }
}

pub fn get(process_id: &str) -> Option<Arc<ManagedProcess>> {
    REGISTRY.lock().unwrap().get(process_id).cloned()
}

/// Processes of `task_id` (all when `None`), oldest first.
pub fn list(task_id: Option<&str>) -> Vec<Arc<ManagedProcess>> {
    let mut v: Vec<Arc<ManagedProcess>> = REGISTRY
        .lock()
        .unwrap()
        .values()
        .filter(|p| task_id.is_none_or(|t| p.task_id == t))
        .cloned()
        .collect();
    v.sort_by_key(|p| p.started_at);
    v
}

/// Stop and forget every background process of `task_id`.
pub fn end_all(task_id: &str) {
    forget(|p| p.task_id == task_id);
}

/// Stop and forget every background process (at shutdown).
pub fn clear() {
    forget(|_| true);
}

fn forget(which: impl Fn(&ManagedProcess) -> bool) {
    let gone: Vec<_> = REGISTRY.lock().unwrap().extract_if(|_, p| which(p)).map(|(_, p)| p).collect();
    end(&gone);
}

pub struct ProcessTool;

fn with(mut summary: Map<String, Value>, extra: Value) -> String {
    if let Value::Object(extra) = extra {
        summary.extend(extra);
    }
    Value::Object(summary).to_string()
}

#[async_trait]
impl Tool for ProcessTool {
    fn name(&self) -> &str {
        "process"
    }
    fn toolset(&self) -> &str {
        "terminal"
    }
    fn description(&self) -> &str {
        "Manage background processes started with terminal(background=true). Actions: \
         'list' shows them; 'poll' returns status and recent output; 'log' returns the full buffered \
         output; 'wait' blocks until exit or timeout; 'kill' stops it; 'write' sends text to stdin."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "poll", "log", "wait", "kill", "write"]},
                "process_id": {"type": "string", "description": "Id returned by terminal(background=true)."},
                "timeout": {"type": "integer", "description": "Seconds to block for 'wait' (default 60)."},
                "data": {"type": "string", "description": "Text for 'write'. Add a trailing newline to submit a line."},
                "lines": {"type": "integer", "description": "For 'poll': how many trailing lines (default 40)."},
            },
            "required": ["action"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let key = env::task_key(ctx);
        let action = arg_str(&args, "action");
        if action.as_deref() == Some("list") {
            let processes: Vec<Value> = list(Some(&key)).iter().map(|p| Value::Object(p.summary())).collect();
            return json!({"processes": processes}).to_string();
        }
        let id = arg_str(&args, "process_id").unwrap_or_default();
        let Some(managed) = get(&id).filter(|p| p.task_id == key) else {
            return error("Unknown process_id. Use action='list' to see running processes.");
        };
        match action.as_deref() {
            Some("poll") => {
                let lines = arg_int(&args, "lines").ok().flatten().unwrap_or(40).max(1) as usize;
                with(managed.summary(), json!({"output": managed.output(Some(lines))}))
            }
            Some("log") => with(managed.summary(), json!({"output": managed.output(None)})),
            Some("wait") => {
                let timeout = args
                    .get("timeout")
                    .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                    .filter(|t| *t > 0.0)
                    .unwrap_or(60.0);
                let deadline = Instant::now() + clite_core::seconds(timeout);
                let finished = loop {
                    if managed.finished() {
                        break true;
                    }
                    if Instant::now() > deadline || ctx.interrupted() {
                        break false;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        _ = ctx.cancel.cancelled() => {}
                    }
                };
                with(managed.summary(), json!({"finished": finished, "output": managed.output(Some(40))}))
            }
            Some("kill") => {
                let m = managed.clone();
                let _ = tokio::task::spawn_blocking(move || m.kill()).await;
                Value::Object(managed.summary()).to_string()
            }
            Some("write") => {
                let data = arg_str(&args, "data").unwrap_or_default().into_bytes();
                let (done, written) = oneshot::channel();
                if managed.exit_code().is_some() || managed.input.send((data, done)).is_err() {
                    return error("The process has exited; nothing to write to.");
                }
                tokio::select! {
                    written = written => match written {
                        Ok(Ok(())) => with(managed.summary(), json!({"written": true})),
                        Ok(Err(e)) => error(format!("write failed: {e}")),
                        Err(_) => error("The process has exited; nothing to write to."),
                    },
                    _ = tokio::time::sleep(WRITE_LIMIT) => with(
                        managed.summary(),
                        json!({
                            "written": false,
                            "note": "The process is not reading its input. The text is kept and goes in when it does.",
                        }),
                    ),
                    _ = ctx.cancel.cancelled() => error("interrupted"),
                }
            }
            other => error(format!(
                "Unknown action {}. Use list, poll, log, wait, kill or write.",
                other.map(py_repr).unwrap_or_else(|| "None".into())
            )),
        }
    }
}
