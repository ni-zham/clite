//! Execution environments beyond the host (port of `tools/environments/`): where the
//! `terminal` tool (and, for SSH, the file tools) actually work.
//!
//! `terminal.backend` picks one per task: `local` (the default, `crate::env`), `docker` (a
//! container with the working directory bind-mounted) or `ssh` (a remote host over the system
//! `ssh`). The first call for a task decides; every tool of that task then shares the
//! environment. The terminal's `host` argument reaches a machine of the `hosts` inventory
//! instead, over SSH, one connection per task and machine.
//!
//! Every command still goes through the same approval gate before it runs, wherever it runs.

pub mod client;
pub mod docker;
pub mod hosts;
pub mod ssh;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_core::{CancellationToken, Config, ToolContext};
use once_cell::sync::Lazy;

pub use docker::DockerEnvironment;
pub use hosts::{Host, describe, inventory};
pub use ssh::SshEnvironment;

use crate::env::{ExecResult, Stop};

/// The backends `terminal.backend` may name.
pub const BACKENDS: &[&str] = &["docker", "local", "ssh"];

/// A client command line and its whole environment (`None`: this process's).
pub type ClientCommand = (Vec<String>, Option<Vec<(String, String)>>);

/// A non-local environment.
#[derive(Debug, Clone)]
pub enum Remote {
    Docker(DockerEnvironment),
    Ssh(SshEnvironment),
}

impl Remote {
    pub fn name(&self) -> &'static str {
        match self {
            Remote::Docker(_) => "docker",
            Remote::Ssh(_) => "ssh",
        }
    }

    /// The working directory commands start in.
    pub fn cwd(&self) -> String {
        match self {
            Remote::Docker(d) => d.cwd(),
            Remote::Ssh(s) => s.cwd(),
        }
    }

    pub fn default_timeout(&self) -> u64 {
        match self {
            Remote::Docker(d) => d.default_timeout(),
            Remote::Ssh(s) => s.default_timeout(),
        }
    }

    /// `path` as this environment sees it; a strict sandbox refuses one outside its mounts.
    pub fn resolve_path(&self, path: &str) -> Result<String, String> {
        match self {
            Remote::Docker(d) => d.resolve_path(path),
            Remote::Ssh(s) => Ok(s.resolve_path(path)),
        }
    }

    /// Run `command` in `workdir` (else the working directory) and wait for it.
    pub async fn execute(
        &self,
        command: &str,
        workdir: Option<&str>,
        timeout: u64,
        stdin: Option<String>,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        match self {
            Remote::Ssh(s) => s.execute(command, workdir, timeout, stdin, max_output_chars, cancel).await,
            Remote::Docker(d) => {
                let me = d.clone();
                let container = match tokio::task::spawn_blocking(move || me.ensure_container()).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(message)) => return client::failed(message, 126),
                    Err(e) => return client::failed(format!("could not run docker exec: {e}"), 126),
                };
                let dir = match workdir {
                    Some(w) => match d.resolve_path(w) {
                        Ok(p) => p,
                        Err(message) => return client::failed(message, 126),
                    },
                    None => d.cwd(),
                };
                let argv = d.exec_argv(&container, &dir, command);
                let env = docker::client_env();
                let child = match client::spawn(&argv, Some(&env), stdin.is_some()) {
                    Ok(c) => c,
                    Err(e) => return client::failed(format!("could not run docker exec: {e}"), 126),
                };
                // Killing the client stops the wait; the container keeps its state and is
                // removed when the session closes.
                crate::env::capture(child, stdin, timeout, max_output_chars, cancel, Stop::Client).await
            }
        }
    }

    /// The client command line of a background process in `cwd`, and its environment
    /// (`None`: this process's). Blocking: it may start the container or the connection.
    pub fn background_command(&self, command: &str, cwd: &str) -> Result<ClientCommand, String> {
        match self {
            Remote::Docker(d) => {
                let container = d.ensure_container()?;
                let dir = d.resolve_path(cwd)?;
                Ok((d.exec_argv(&container, &dir, command), Some(docker::client_env())))
            }
            Remote::Ssh(s) => Ok((s.background_argv(command, cwd)?, None)),
        }
    }

    /// Release the container or the connection (blocking).
    pub fn cleanup(&self) {
        match self {
            Remote::Docker(d) => d.cleanup(),
            Remote::Ssh(s) => s.cleanup(),
        }
    }

    pub fn as_ssh(&self) -> Option<&SshEnvironment> {
        match self {
            Remote::Ssh(s) => Some(s),
            Remote::Docker(_) => None,
        }
    }
}

static ACTIVE: Lazy<Mutex<HashMap<String, Arc<Remote>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// `terminal.backend`, `local` when unset.
pub fn backend(config: &Config) -> String {
    let backend = config.get_str("terminal.backend").trim().to_string();
    if backend.is_empty() { "local".into() } else { backend }
}

fn unknown_backend(name: &str) -> String {
    let available: Vec<String> = BACKENDS.iter().map(|b| crate::patching::py_repr(b)).collect();
    format!(
        "unknown terminal.backend {}; available: [{}]",
        crate::patching::py_repr(name),
        available.join(", ")
    )
}

fn create(ctx: &ToolContext, backend: &str) -> Result<Remote, String> {
    let timeout = crate::env::default_timeout(&ctx.config);
    match backend {
        "docker" => {
            let settings = docker::DockerSettings::from_config(&ctx.config);
            let cwd = if settings.strict {
                // The sandbox's workspace is fixed by its config, never by where the process started.
                let configured = ctx.config.get_str("terminal.cwd");
                if configured.trim().is_empty() {
                    sandbox_workspace(ctx)
                } else {
                    crate::gate::file_safety::expand_user(configured.trim())
                }
            } else {
                crate::env::session_cwd(ctx)
            };
            Ok(Remote::Docker(DockerEnvironment::new(
                settings,
                &cwd,
                timeout,
                docker::Protected::from_ctx(ctx),
            )))
        }
        "ssh" => {
            let (settings, cwd) = ssh::SshSettings::from_config(&ctx.config)?;
            Ok(Remote::Ssh(SshEnvironment::new(settings, &cwd, timeout, &ctx.paths.home)))
        }
        other => Err(unknown_backend(other)),
    }
}

/// Where the strict sandbox works: `autonomy.workspace`, else `<home>/workspace`.
pub fn sandbox_workspace(ctx: &ToolContext) -> PathBuf {
    let configured = ctx.config.get_str("autonomy.workspace");
    if configured.trim().is_empty() {
        ctx.paths.home.join("workspace")
    } else {
        crate::gate::file_safety::expand_user(configured.trim())
    }
}

/// The task's environment: `None` for the local backend (the tools' own code path), else the
/// container or connection, created on first use and shared by every tool of the task.
pub fn environment_for(ctx: &ToolContext) -> Result<Option<Arc<Remote>>, String> {
    let backend = backend(&ctx.config);
    if backend == "local" {
        return Ok(None);
    }
    let key = crate::env::task_key(ctx);
    if let Some(existing) = ACTIVE.lock().unwrap().get(&key) {
        return Ok(Some(existing.clone()));
    }
    let created = Arc::new(create(ctx, &backend)?);
    let mut active = ACTIVE.lock().unwrap();
    let env = active.entry(key.clone()).or_insert(created).clone();
    if let Remote::Docker(d) = env.as_ref()
        && d.settings.strict
    {
        // The file tools resolve relative paths in the sandbox's workspace too.
        crate::env::set_session_cwd(&key, PathBuf::from(d.cwd()));
    }
    Ok(Some(env))
}

/// The SSH environment of machine `name` of the `hosts` inventory, one per task.
pub fn host_environment(ctx: &ToolContext, name: &str) -> Result<Arc<Remote>, String> {
    let Some(host) = hosts::find(&ctx.config, name) else {
        let known = hosts::names(&ctx.config);
        let known = if known.is_empty() {
            "none configured (hosts: in config.yaml)".to_string()
        } else {
            known.join(", ")
        };
        return Err(format!("unknown host {}; known hosts: {known}", crate::patching::py_repr(name)));
    };
    let key = format!("{}@{name}", crate::env::task_key(ctx));
    let mut active = ACTIVE.lock().unwrap();
    let env = active.entry(key).or_insert_with(|| {
        let (settings, cwd) = ssh::SshSettings::for_host(&host, &ctx.config);
        Arc::new(Remote::Ssh(SshEnvironment::new(
            settings,
            &cwd,
            crate::env::default_timeout(&ctx.config),
            &ctx.paths.home,
        )))
    });
    Ok(env.clone())
}

/// A fresh SSH environment to the host a checkpoint was recorded on, built from the current
/// config: `terminal.ssh`, else a machine of the `hosts` inventory with the same address and
/// port. `None` when no configured host matches (the manifest never names the client to run).
pub fn ssh_for_checkpoint(
    config: &Config,
    host: &str,
    port: &str,
    home: &std::path::Path,
) -> Option<SshEnvironment> {
    let same_port = |p: &str| normal_port(p) == normal_port(port);
    let timeout = crate::env::default_timeout(config);
    if let Ok((settings, cwd)) = ssh::SshSettings::from_config(config)
        && settings.host == host
        && same_port(&settings.port)
    {
        return Some(SshEnvironment::new(settings, &cwd, timeout, home));
    }
    hosts::inventory(config).into_iter().find(|h| h.target() == host && same_port(&h.port)).map(|h| {
        let (settings, cwd) = ssh::SshSettings::for_host(&h, config);
        SshEnvironment::new(settings, &cwd, timeout, home)
    })
}

fn normal_port(port: &str) -> &str {
    match port.trim() {
        "" => "22",
        p => p,
    }
}

/// Where the file tools of a task read and write.
pub enum FileAccess {
    /// The host filesystem (local, and Docker's bind-mounted workspace).
    Host,
    /// The host filesystem confined to a strict sandbox's mounts.
    Confined(Arc<Remote>),
    /// Over the SSH connection.
    Ssh(Arc<Remote>),
}

/// The file tools' view of the task's environment.
pub fn file_access(ctx: &ToolContext) -> Result<FileAccess, String> {
    match environment_for(ctx)? {
        None => Ok(FileAccess::Host),
        Some(env) => match env.as_ref() {
            Remote::Ssh(_) => Ok(FileAccess::Ssh(env)),
            Remote::Docker(d) if d.settings.strict => Ok(FileAccess::Confined(env)),
            Remote::Docker(_) => Ok(FileAccess::Host),
        },
    }
}

/// Refuse a host path the task's strict sandbox does not mount.
pub fn confine(ctx: &ToolContext, path: &std::path::Path) -> Result<(), String> {
    match file_access(ctx)? {
        FileAccess::Confined(env) => env.resolve_path(&path.to_string_lossy()).map(|_| ()),
        _ => Ok(()),
    }
}

/// Release the environments of `task_id` (its own and its `hosts` connections).
pub fn cleanup_environment(task_id: &str) {
    let key = if task_id.is_empty() { "default" } else { task_id };
    let prefix = format!("{key}@");
    let released: Vec<Arc<Remote>> = {
        let mut active = ACTIVE.lock().unwrap();
        let names: Vec<String> =
            active.keys().filter(|k| k.as_str() == key || k.starts_with(&prefix)).cloned().collect();
        names.into_iter().filter_map(|k| active.remove(&k)).collect()
    };
    for env in released {
        env.cleanup();
    }
}

/// Release every environment (at shutdown).
pub fn cleanup_all() {
    let released: Vec<Arc<Remote>> = ACTIVE.lock().unwrap().drain().map(|(_, v)| v).collect();
    for env in released {
        env.cleanup();
    }
}

// The fake clients are shell scripts.
#[cfg(all(test, unix))]
mod tests;
