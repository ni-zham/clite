//! C-lite as an MCP server: `clite-rust mcp serve` exposes the agent (`clite_chat`) and its
//! skills (`clite_skills_search`, `clite_skill_read`, the `clite://skills/...` resources and
//! the `clite_task` prompt) to other MCP clients, over stdio or authenticated Streamable HTTP.

pub mod http;
pub mod process;
pub mod protocol;
pub mod service;
pub mod settings;
pub mod stdio;
pub mod worker;

use std::path::PathBuf;

use clite_core::{Config, Paths};

pub use service::{ChatControl, ChatError, ChatTurn, McpService, WorkerCommand, chat_result};
pub use settings::{McpSettings, Overrides};

/// What `mcp serve` was asked for.
#[derive(Debug, Clone, Default)]
pub struct ServeOptions {
    pub cwd: Option<PathBuf>,
    pub max_turns: Option<u32>,
    /// Provider and model for the chats instead of the configured ones.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub overrides: Overrides,
    /// Run each chat in a worker process started with this command (`clite-rust mcp
    /// worker`); None runs chats in this process.
    pub worker: Option<WorkerCommand>,
}

/// Build the service for `paths`/`config` and serve it on the configured transport.
pub async fn serve(paths: Paths, config: Config, options: ServeOptions) -> anyhow::Result<()> {
    let cwd = match options.cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir()?,
    };
    if !cwd.is_dir() {
        anyhow::bail!("Working directory does not exist: {}", cwd.display());
    }
    if options.max_turns == Some(0) {
        anyhow::bail!("--max-turns must be at least one");
    }
    let settings = McpSettings::from_config(&config, &options.overrides).map_err(anyhow::Error::msg)?;
    let service = McpService::with(
        paths,
        cwd,
        config,
        settings.clone(),
        options.max_turns,
        options.provider,
        options.model,
    );
    if let Some(worker) = options.worker {
        service.set_worker(worker);
    }
    let transport = async {
        if settings.transport == "http" {
            // Fail before binding when the token is missing.
            http::load_token(&service).map_err(anyhow::Error::msg)?;
            let listener = tokio::net::TcpListener::bind((settings.host.as_str(), settings.port)).await?;
            tracing::info!(
                "MCP server listening on http://{}:{}{}",
                settings.host,
                settings.port,
                settings.http_path
            );
            http::serve_http(service.clone(), listener).await
        } else {
            stdio::serve_stdio(service.clone()).await
        }
    };
    // SIGTERM or Ctrl-C: the chats are stopped and their sessions closed before the server
    // exits, rather than left to die with it.
    let stop = async {
        clite_core::process::stop_requested().await;
        service.interrupt_for(service::end_reason::SHUTDOWN);
    };
    tokio::select! {
        served = transport => served,
        _ = stop => {
            service.shutdown().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
