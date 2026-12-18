//! An expendable worker process per chat, with bounded interruption and process-tree cleanup
//! (port of `mcp_server/process.py`).
//!
//! The parent writes one request line to the worker and reads its JSON lines. The worker runs
//! until it answers, the chat's timeout passes, or the chat is stopped from outside. To stop
//! it, the parent sends SIGTERM (the worker interrupts the turn and closes its session), waits
//! `cancel_grace`, then kills the worker and every process below it, and waits `cancel_grace`
//! once more at most for the output, so a detached descendant holding the pipe cannot turn the
//! deadline into an unbounded wait. Each worker starts its own process group.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_agent::TurnReport;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use crate::service::{ChatControl, ChatError, ChatTurn, McpService, WorkerCommand, end_reason};
use crate::worker;

/// What the worker said so far.
#[derive(Default)]
struct Heard {
    session_id: String,
    result: Option<Value>,
}

/// Run one chat in a worker process.
pub(crate) async fn isolated_turn(
    service: &McpService,
    command: &WorkerCommand,
    prompt: String,
    session_id: Option<String>,
    control: &ChatControl,
) -> Result<ChatTurn, ChatError> {
    let mut line = worker::request(service, &prompt, session_id.as_deref()).to_string();
    line.push('\n');
    let mut cmd = Command::new(&command.program);
    cmd.args(&command.args)
        .envs(command.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    // CREATE_NEW_PROCESS_GROUP: like its own process group on Unix, the console's Ctrl+C
    // does not reach the worker; the server stops it.
    #[cfg(windows)]
    cmd.creation_flags(clite_core::process::CREATE_NEW_PROCESS_GROUP);
    let mut child =
        cmd.spawn().map_err(|e| ChatError::Failed(format!("could not start the MCP agent worker: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A worker that dies at once closes the pipe; its exit says the rest.
        let _ = stdin.write_all(line.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let heard = Arc::new(Mutex::new(Heard::default()));
    let reader = child.stdout.take().map(|stdout| {
        let heard = heard.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<String>>();
        let task = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    tracing::debug!("MCP worker wrote a line that is not JSON");
                    continue;
                };
                let mut heard = heard.lock().unwrap();
                if let Some(id) = message.get("session_id").and_then(Value::as_str) {
                    heard.session_id = id.to_string();
                }
                if let Some(names) = message.get("tools").and_then(Value::as_array) {
                    let _ = tx.send(names.iter().filter_map(Value::as_str).map(str::to_string).collect());
                }
                if let Some(result) = message.get("result") {
                    heard.result = Some(result.clone());
                }
            }
        });
        (task, rx)
    });
    let timeout = Duration::from_secs_f64(service.settings.timeout);
    let grace = Duration::from_secs_f64(service.settings.cancel_grace);
    let (stopped, timed_out) = tokio::select! {
        _ = child.wait() => (false, false),
        _ = control.cancel.cancelled() => (true, false),
        _ = tokio::time::sleep(timeout) => (true, true),
    };
    if stopped {
        stop(&mut child, grace).await;
    }
    if let Some((task, rx)) = reader {
        let abort = task.abort_handle();
        if tokio::time::timeout(grace, task).await.is_err() {
            abort.abort();
        }
        if let Some(names) = rx.try_iter().last() {
            service.capture_tools(names);
        }
    }
    let heard = std::mem::take(&mut *heard.lock().unwrap());
    // The worker records how its session ended; a worker the server had to stop, or one that
    // died, cannot say, so the server records it after the worker is gone.
    if timed_out {
        service.record_end(&heard.session_id, end_reason::TIMEOUT).await;
        return Err(ChatError::Timeout);
    }
    if stopped {
        service.record_end(&heard.session_id, control.reason().unwrap_or(end_reason::CANCELLED)).await;
        let report =
            TurnReport { interrupted: true, exit_reason: "interrupted".into(), ..TurnReport::default() };
        return Ok(ChatTurn { session_id: heard.session_id, report });
    }
    let Some(result) = heard.result else {
        service.record_end(&heard.session_id, end_reason::ERROR).await;
        return Err(ChatError::Failed(
            "MCP agent worker exited without a result; see stderr or profile logs".into(),
        ));
    };
    Ok(turn_from_result(&result))
}

/// The turn a worker's `result` describes.
pub(crate) fn turn_from_result(result: &Value) -> ChatTurn {
    let text = |key: &str| result.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let flag = |key: &str| result.get(key).and_then(Value::as_bool).unwrap_or(false);
    ChatTurn {
        session_id: text("session_id"),
        report: TurnReport {
            final_text: text("response"),
            completed: flag("completed"),
            interrupted: flag("interrupted"),
            error: result.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()).map(str::to_string),
            exit_reason: text("exit_reason"),
            ..TurnReport::default()
        },
    }
}

/// SIGTERM, `grace` to exit, then the whole tree is killed; descendants seen at the start are
/// killed in any case.
pub(crate) async fn stop(child: &mut Child, grace: Duration) {
    let Some(pid) = child.id() else { return };
    let mut tree = descendants(pid);
    terminate(pid, child);
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        for found in descendants(pid) {
            if !tree.contains(&found) {
                tree.push(found);
            }
        }
        kill_all(&tree);
        kill_group(pid);
        let _ = child.start_kill();
        if tokio::time::timeout(grace, child.wait()).await.is_err() {
            tracing::warn!("the MCP agent worker {pid} did not exit after it was killed");
        }
    }
    kill_all(&tree);
}

#[cfg(unix)]
fn terminate(pid: u32, _child: &mut Child) {
    // SAFETY: kill only sends a signal to the worker this process started.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

/// Windows has no SIGTERM for a console program: end the worker and everything it started.
#[cfg(windows)]
fn terminate(pid: u32, child: &mut Child) {
    clite_core::process::kill_tree(pid);
    let _ = child.start_kill();
}

#[cfg(not(any(unix, windows)))]
fn terminate(_pid: u32, child: &mut Child) {
    let _ = child.start_kill();
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    // SAFETY: the worker leads its own process group; a stale group id fails with ESRCH.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_group(pid: u32) {
    clite_core::process::kill_tree(pid);
}

#[cfg(not(any(unix, windows)))]
fn kill_group(_pid: u32) {}

/// Deepest first.
fn kill_all(pids: &[u32]) {
    for pid in pids.iter().rev() {
        #[cfg(unix)]
        // SAFETY: only sends a signal; a process that is gone fails with ESRCH.
        unsafe {
            libc::kill(*pid as libc::pid_t, libc::SIGKILL);
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
}

/// Every process below `root`, parents before their children.
#[cfg(target_os = "linux")]
pub(crate) fn descendants(root: u32) -> Vec<u32> {
    let mut parents: Vec<(u32, u32)> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        // "pid (comm) state ppid ...": comm may hold spaces and parentheses.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else { continue };
        if let Some(ppid) = rest.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) {
            parents.push((pid, ppid));
        }
    }
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, _) in parents.iter().filter(|(_, ppid)| *ppid == parent) {
            if *pid != root && !found.contains(pid) {
                found.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    found
}

/// Without /proc the process group stands for the tree.
#[cfg(not(target_os = "linux"))]
pub(crate) fn descendants(_root: u32) -> Vec<u32> {
    Vec::new()
}
