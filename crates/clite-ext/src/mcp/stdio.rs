//! An MCP server as a process of ours: one JSON message per line on its input and output.

use std::collections::VecDeque;
use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::CancellationToken;
use clite_core::process::{EndGroup, kill_group, own_group};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::client::{McpError, McpServer};
use super::connection::{Inbox, Reply};
use super::http::clip;
use super::{MAX_MESSAGE_BYTES, py_str};

/// How long a server gets to end by itself once its input is closed, and again once it was
/// asked to.
const GOODBYE: Duration = Duration::from_secs(1);
/// The last lines of its stderr that are kept, and how much of each.
const STDERR_LINES: usize = 20;
const STDERR_LINE_BYTES: u64 = 4096;

pub(super) struct StdioTransport {
    outgoing: mpsc::UnboundedSender<String>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// Its stderr was read to the end.
    said_all: CancellationToken,
    /// The process is gone, with everything it started.
    pub gone: CancellationToken,
}

impl StdioTransport {
    pub fn start(server: &McpServer, inbox: &Arc<Inbox>) -> Result<Self, McpError> {
        let name = &server.name;
        let text = |key: &str| server.spec.get(key).map(py_str).filter(|v| !v.is_empty() && v != "None");
        let Some(command) = text("command") else {
            return Err(McpError(format!("mcp server '{name}' has no command and no url")));
        };
        let args = server.spec.get("args").and_then(Value::as_array).into_iter().flatten().map(py_str);
        let mut cmd = tokio::process::Command::new(clite_tools::env::program(&command));
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .envs(server.child_env()?);
        if let Some(cwd) = text("cwd") {
            cmd.current_dir(cwd);
        }
        own_group(cmd.as_std_mut());
        let mut child =
            cmd.spawn().map_err(|e| McpError(format!("could not start mcp server '{name}': {e}")))?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(McpError(format!("mcp server '{name}': no pipes to it")));
        };
        let (outgoing, mut queue) = mpsc::unbounded_channel::<String>();
        let transport = StdioTransport {
            outgoing: outgoing.clone(),
            stderr: Arc::default(),
            said_all: CancellationToken::new(),
            gone: CancellationToken::new(),
        };

        let ending = inbox.clone();
        let writing = async move {
            while let Some(mut line) = queue.recv().await {
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        };
        // Whatever ends this drops `stdin`, which closes the server's input.
        tokio::spawn(async move {
            if ending.closed.run_until_cancelled(writing).await.is_some() {
                ending.end_soon().await; // it ended, or closed its input
            }
        });

        let incoming = inbox.clone();
        tokio::spawn(async move {
            let send = move |message: Value| {
                let _ = outgoing.send(message.to_string());
            };
            let reply = Arc::new(Reply { send: Box::new(send), request: None });
            let mut stdout = BufReader::new(stdout);
            let mut line = Vec::new();
            while let Ok(true) = read_line(&mut stdout, &mut line, MAX_MESSAGE_BYTES as u64).await {
                if line.len() >= MAX_MESSAGE_BYTES {
                    tracing::warn!(
                        "mcp server {} sent a message that is too long; it is ended",
                        incoming.name
                    );
                    break;
                }
                let line = String::from_utf8_lossy(&line);
                match serde_json::from_str::<Value>(line.trim()) {
                    Ok(message) if message.is_object() => incoming.receive(message, &reply),
                    Ok(_) => {}
                    Err(_) if line.trim().is_empty() => {}
                    Err(_) => {
                        tracing::debug!(
                            "mcp server {} wrote a non-JSON line: {}",
                            incoming.name,
                            clip(line.trim(), 200)
                        )
                    }
                }
            }
            // The server is gone, or says nothing any more.
            incoming.end();
        });

        let (tail, said_all) = (transport.stderr.clone(), transport.said_all.clone().drop_guard());
        tokio::spawn(async move {
            let _said_all = said_all;
            let mut stderr = BufReader::new(stderr);
            let mut line = Vec::new();
            while let Ok(true) = read_line(&mut stderr, &mut line, STDERR_LINE_BYTES).await {
                let mut tail = tail.lock().unwrap();
                tail.push_back(String::from_utf8_lossy(&line).trim_end().to_string());
                if tail.len() > STDERR_LINES {
                    tail.pop_front();
                }
            }
        });

        let (watched, gone) = (inbox.clone(), transport.gone.clone().drop_guard());
        tokio::spawn(async move {
            let _gone = gone;
            let pid = child.id().unwrap_or(0);
            let everything = EndGroup::new(pid);
            if watched.closed.run_until_cancelled(child.wait()).await.is_none()
                && tokio::time::timeout(GOODBYE, child.wait()).await.is_err()
            {
                kill_group(pid, false);
                let _ = tokio::time::timeout(GOODBYE, child.wait()).await;
            }
            drop(everything);
            let _ = child.wait().await;
            watched.end_soon().await;
        });
        Ok(transport)
    }

    /// Queue a message. A server that is gone does not get it; the end of its output has told
    /// whoever waits.
    pub fn send(&self, message: &Value) {
        let _ = self.outgoing.send(message.to_string());
    }

    /// The last lines it wrote on stderr, for an error message.
    pub async fn last_words(&self) -> String {
        // The end of its output can come before the last of its errors.
        let _ = tokio::time::timeout(Duration::from_secs(1), self.said_all.cancelled()).await;
        let tail = self.stderr.lock().unwrap();
        let last: Vec<&str> = tail.iter().skip(tail.len().saturating_sub(3)).map(String::as_str).collect();
        if last.is_empty() { String::new() } else { format!(" (stderr: {})", last.join(" | ")) }
    }
}

/// Read the next line into `line`; false at the end. One longer than `max` comes in pieces.
async fn read_line(from: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>, max: u64) -> io::Result<bool> {
    line.clear();
    Ok(from.take(max).read_until(b'\n', line).await? > 0)
}
