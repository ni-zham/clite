//! The worker side of a chat (`clite-rust mcp worker`, port of `mcp_server/worker.py`): read
//! one JSON request line, run the turn in this process, and answer in JSON lines on the wire:
//! `{"session_id", "tools"}` once the session exists, then `{"result": ...}`. SIGTERM
//! interrupts the turn, which still closes its session before the worker exits. Nothing but
//! those lines goes to the wire: on Unix the process's own stdout is pointed at stderr first,
//! so a tool or hook that prints cannot corrupt it.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_core::{Config, Paths};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::service::{ChatControl, McpService, chat_result};
use crate::settings::McpSettings;

/// `exit_reason` of a worker that failed before it had a turn result.
pub const WORKER_ERROR: &str = "worker_error";

/// What the parent sends a worker.
pub fn request(service: &McpService, prompt: &str, session_id: Option<&str>) -> Value {
    json!({
        "home": service.paths.home,
        "legacy_home": service.paths.legacy_home,
        "cwd": service.cwd,
        "prompt": prompt,
        "session_id": session_id,
        "config": serde_json::to_value(service.config.root()).unwrap_or(Value::Null),
        "max_turns": service.max_turns,
        "provider": service.provider,
        "model": service.model,
        "cancel_grace": service.settings.cancel_grace,
    })
}

fn text(request: &Value, key: &str) -> Option<String> {
    request.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The in-process service a request describes.
fn service_for(request: &Value) -> anyhow::Result<Arc<McpService>> {
    let home = text(request, "home").ok_or_else(|| anyhow::anyhow!("the worker request has no home"))?;
    let paths =
        Paths { home: PathBuf::from(home), legacy_home: text(request, "legacy_home").map(PathBuf::from) };
    let cwd = text(request, "cwd").map(PathBuf::from).unwrap_or_else(|| paths.home.clone());
    let config = match request.get("config") {
        Some(root) if root.is_object() => Config::from_yaml(&serde_yaml::to_string(root)?)?,
        _ => Config::load(&paths.config_file())?,
    };
    let mut settings = McpSettings::default();
    if let Some(grace) = request.get("cancel_grace").and_then(Value::as_f64).filter(|g| *g > 0.0) {
        settings.cancel_grace = grace;
    }
    let max_turns = request.get("max_turns").and_then(Value::as_u64).map(|n| n as u32);
    Ok(McpService::with(
        paths,
        cwd,
        config,
        settings,
        max_turns,
        text(request, "provider"),
        text(request, "model"),
    ))
}

fn send<W: Write>(wire: &Mutex<W>, message: Value) {
    let mut wire = wire.lock().unwrap_or_else(|p| p.into_inner());
    let _ = writeln!(wire, "{message}");
    let _ = wire.flush();
}

/// Serve one request from `reader`, answering on `wire`; `terminate` resolves when the
/// worker is asked to stop.
pub async fn run<R, W>(
    reader: R,
    wire: W,
    terminate: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: Write + Send + 'static,
{
    let wire = Arc::new(Mutex::new(wire));
    let mut line = String::new();
    BufReader::new(reader).read_line(&mut line).await?;
    let request: Value = serde_json::from_str(&line)?;
    let control = Arc::new(ChatControl::default());
    let stopper = {
        let control = control.clone();
        tokio::spawn(async move {
            terminate.await;
            control.stop();
        })
    };
    let announced = Arc::new(Mutex::new(String::new()));
    let outcome = match service_for(&request) {
        Err(e) => Err(format!("{e:#}")),
        Ok(service) => {
            let (wire, announced) = (wire.clone(), announced.clone());
            let started = move |session_id: &str, tools: Vec<String>| {
                *announced.lock().unwrap() = session_id.to_string();
                send(&wire, json!({"session_id": session_id, "tools": tools}));
            };
            let prompt = text(&request, "prompt").unwrap_or_default();
            service
                .run_in_process(prompt, text(&request, "session_id"), &control, None, Some(&started))
                .await
                .map_err(|e| e.to_string())
        }
    };
    stopper.abort();
    let result = match outcome {
        Ok(turn) => chat_result(&turn),
        Err(e) => {
            tracing::error!("MCP agent worker failed: {e}");
            json!({
                "session_id": announced.lock().unwrap().clone(),
                "response": "",
                "completed": false,
                "interrupted": false,
                "exit_reason": WORKER_ERROR,
                "error": clite_tools::gate::redact(&e),
            })
        }
    };
    send(&wire, json!({"result": result}));
    Ok(())
}

/// `clite-rust mcp worker`: serve the request on stdin, answering on stdout.
pub async fn serve_worker() -> anyhow::Result<()> {
    let wire = wire()?;
    run(tokio::io::stdin(), wire, terminated()).await
}

/// The protocol stream: on Unix a copy of stdout, with stdout itself then pointed at stderr.
#[cfg(unix)]
fn wire() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    // SAFETY: dup/dup2 on the process's own standard descriptors; the duplicate is owned by
    // the returned File alone.
    unsafe {
        let copy = libc::dup(libc::STDOUT_FILENO);
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            let error = std::io::Error::last_os_error();
            libc::close(copy);
            return Err(error);
        }
        Ok(std::fs::File::from_raw_fd(copy))
    }
}

#[cfg(not(unix))]
fn wire() -> std::io::Result<std::io::Stdout> {
    Ok(std::io::stdout())
}

/// Resolves when the process is asked to stop (SIGTERM, or Ctrl-C).
pub async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
