//! `clite-rust rpc`: JSON-RPC over stdin and stdout, one JSON document per line (port of
//! `rpc/entry.py`). The terminal UI spawns this process and talks to it.
//!
//! Stdout is the wire: nothing but protocol messages may be written to it. Logging goes to a
//! file or to stderr.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::hub::Hub;
use crate::server::RpcServer;
use crate::transport::ChannelTransport;

/// Serve one client on `input` and `output` until the input ends.
pub async fn serve<R, W>(hub: Arc<Hub>, platform: &str, input: R, mut output: W) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (transport, mut rx) = ChannelTransport::new();
    let server = RpcServer::new(hub.clone(), transport, platform);
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if output.write_all(&line).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    server.announce();
    let mut lines = BufReader::new(input).lines();
    let stop = clite_core::process::stop_requested();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => server.handle_line(&line),
                _ => break,
            },
            _ = &mut stop => break,
        }
    }
    server.wait_idle(Duration::from_secs(2)).await;
    server.close();
    // A stdio client does not come back: there is no one to hold a session for.
    hub.shut_down().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}
