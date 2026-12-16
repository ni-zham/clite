//! The stdio transport: newline-delimited JSON-RPC on stdin and stdout. Requests run
//! concurrently (a `ping` is answered while a chat runs; chats themselves queue), and a
//! `notifications/cancelled` for a running chat interrupts it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::protocol::{self, PARSE_ERROR};
use crate::service::McpService;

fn id_key(id: &Value) -> String {
    id.to_string()
}

/// Serve one client on `reader`/`writer` until the reader closes.
pub async fn serve_io<R, W>(service: Arc<McpService>, reader: R, writer: W) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(message) = rx.recv().await {
            let mut line = serde_json::to_string(&message).unwrap_or_default();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    let chats: Arc<Mutex<HashSet<String>>> = Arc::default();
    let cancelled: Arc<Mutex<HashSet<String>>> = Arc::default();
    let mut tasks = JoinSet::new();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(_) => {
                let _ = tx.send(protocol::error_reply(Value::Null, PARSE_ERROR, "Parse error"));
                continue;
            }
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "notifications/cancelled" {
            if let Some(id) = message.pointer("/params/requestId") {
                let key = id_key(id);
                cancelled.lock().unwrap().insert(key.clone());
                if chats.lock().unwrap().contains(&key) {
                    service.interrupt();
                }
            }
            continue;
        }
        let key = message.get("id").map(id_key);
        let is_chat = method == "tools/call"
            && message.pointer("/params/name").and_then(Value::as_str) == Some("clite_chat");
        if let (true, Some(key)) = (is_chat, &key) {
            chats.lock().unwrap().insert(key.clone());
        }
        let (service, tx, chats, cancelled) = (service.clone(), tx.clone(), chats.clone(), cancelled.clone());
        tasks.spawn(async move {
            let reply = protocol::handle(&service, message).await;
            if let Some(key) = &key {
                chats.lock().unwrap().remove(key);
                if cancelled.lock().unwrap().remove(key) {
                    return; // the client gave up on it: no reply
                }
            }
            if let Some(reply) = reply {
                let _ = tx.send(reply);
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    // Input is closed: what runs gets the grace period to answer, then is interrupted and
    // gets it once more to close.
    let grace = Duration::from_secs_f64(service.settings.cancel_grace);
    if tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await.is_err() {
        service.interrupt();
        let _ = tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await;
    }
    tasks.abort_all();
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
    Ok(())
}

/// Serve on this process's stdin and stdout.
pub async fn serve_stdio(service: Arc<McpService>) -> anyhow::Result<()> {
    serve_io(service, tokio::io::stdin(), tokio::io::stdout()).await
}
