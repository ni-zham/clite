//! Execution environments beyond the host (port of `tools/environments/`): where the
//! `terminal` tool (and, for SSH, the file tools) actually work.
//!
//! `terminal.backend` picks one per task: `local` (the default, `crate::env`), `docker` (a
//! container with the working directory bind-mounted) or `ssh` (a remote host over the system
//! `ssh`). The first call for a task decides; every tool of that task then shares the
//! environment. The `host` argument of the terminal and of the file tools (`read_file`,
//! `write_file`, `patch`, `search_files`) reaches a machine of the `hosts` inventory instead,
//! over SSH, one connection per task and machine ([`host_environment`]), shared by the terminal
//! and the file tools; file changes there are checkpointed like the SSH backend's and found
//! again for `/rollback` by [`ssh_for_checkpoint`].
//!
//! A machine of the inventory with `transport: winrm` or `os: windows` is a
//! [`windows::WindowsEnvironment`]: PowerShell (or cmd) over WinRM ([`winrm`]) or over
//! Windows' OpenSSH, with the file tools' operations as PowerShell scripts. Its password comes
//! from the process environment or the OS keyring ([`credentials`]), never from a file.
//!
//! Every command still goes through the same approval gate before it runs, wherever it runs;
//! on another machine a switch to root or administrator is asked about every time, and a
//! Windows command is read by the PowerShell/cmd reader (`gate::check_remote_command`).

pub mod client;
pub mod credentials;
pub mod docker;
pub mod hosts;
pub mod ssh;
pub mod windows;
pub mod winrm;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_core::{CancellationToken, Config, ToolContext};
use once_cell::sync::Lazy;

pub use docker::DockerEnvironment;
pub use hosts::{Host, describe, inventory};
pub use ssh::SshEnvironment;

use crate::env::ExecResult;

/// The backends `terminal.backend` may name.
pub const BACKENDS: &[&str] = &["docker", "local", "ssh"];

/// A client command line and its whole environment (`None`: this process's).
pub type ClientCommand = (Vec<String>, Option<Vec<(String, String)>>);

/// A non-local environment.
#[derive(Debug, Clone)]
pub enum Remote {
    Docker(DockerEnvironment),
    Ssh(SshEnvironment),
    /// A Windows machine of the `hosts` inventory (WinRM, or OpenSSH with PowerShell).
    Windows(windows::WindowsEnvironment),
}

impl Remote {
    pub fn name(&self) -> &'static str {
        match self {
            Remote::Docker(_) => "docker",
            Remote::Ssh(_) => "ssh",
            Remote::Windows(w) => w.transport_name(),
        }
    }

    /// The working directory commands start in.
    pub fn cwd(&self) -> String {
        match self {
            Remote::Docker(d) => d.cwd(),
            Remote::Ssh(s) => s.cwd(),
            Remote::Windows(w) => w.cwd(),
        }
    }

    pub fn default_timeout(&self) -> u64 {
        match self {
            Remote::Docker(d) => d.default_timeout(),
            Remote::Ssh(s) => s.default_timeout(),
            Remote::Windows(w) => w.default_timeout(),
        }
    }

    /// `path` as this environment sees it; a strict sandbox refuses one outside its mounts.
    pub fn resolve_path(&self, path: &str) -> Result<String, String> {
        match self {
            Remote::Docker(d) => d.resolve_path(path),
            Remote::Ssh(s) => Ok(s.resolve_path(path)),
            Remote::Windows(w) => Ok(w.resolve_path(path)),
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
            Remote::Windows(w) => w.execute(command, workdir, timeout, max_output_chars, cancel).await,
            Remote::Docker(d) => {
                let dir = match workdir.map(|w| d.resolve_path(w)).transpose() {
                    Ok(dir) => dir.unwrap_or_else(|| d.cwd()),
                    Err(message) => return client::result(message, 126),
                };
                d.execute(command, &dir, timeout, stdin, max_output_chars, cancel).await
            }
        }
    }

    /// The client command line of a background process in `cwd`, and its environment
    /// (`None`: this process's). Blocking: it may start the container or the connection, and
    /// gives up on that when `stop` fires.
    pub fn background_command(
        &self,
        command: &str,
        cwd: &str,
        stop: &CancellationToken,
    ) -> Result<ClientCommand, String> {
        match self {
            Remote::Docker(d) => {
                let container = d.ensure_container(stop)?;
                let dir = d.resolve_path(cwd)?;
                Ok((d.exec_argv(&container, &dir, command), Some(docker::client_env())))
            }
            Remote::Ssh(s) => Ok((s.background_argv(command, cwd, stop)?, None)),
            Remote::Windows(w) => Err(format!(
                "background processes are not supported on the Windows machine {}; run the command in the \
                 foreground, or start it detached there (Start-Process)",
                w.name
            )),
        }
    }

    /// Run a script written for this machine's own shell, `input` reaching it unseen by the
    /// command line: on a POSIX machine the script runs in `sh` with `input` on its stdin; on a
    /// Windows machine the script is PowerShell (whatever the host's `shell`), with `input` in
    /// `$global:CliteData` as base64, and its exit code is `$global:CliteExit`. For programs
    /// that provision the machine (the RelayDesk installer), not for the model's commands, which
    /// go through [`Remote::execute`] and the gate.
    pub async fn run_script(
        &self,
        script: &str,
        input: Option<&str>,
        timeout: u64,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        match self {
            Remote::Ssh(s) => {
                s.execute(script, None, timeout, input.map(str::to_string), max_output_chars, cancel).await
            }
            Remote::Windows(w) => {
                w.execute_powershell(script, input.map(str::as_bytes), timeout, max_output_chars, cancel)
                    .await
            }
            Remote::Docker(_) => client::result("a container is not a machine to provision", 126),
        }
    }

    /// Put `bytes` at `path` (absolute, on that machine) through a temporary file beside it,
    /// so a transfer cut off on the way never leaves half a file. Missing folders are made.
    pub async fn upload(&self, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        let me = self.clone();
        let path = std::path::PathBuf::from(path);
        let wrote = tokio::task::spawn_blocking(move || match &me {
            Remote::Ssh(s) => crate::edits::Files::write(s, &path, &bytes),
            Remote::Windows(w) => crate::edits::Files::write(w, &path, &bytes),
            Remote::Docker(_) => Err("a container is not a machine to provision".to_string()),
        })
        .await;
        wrote.map_err(|e| format!("the upload stopped: {e}"))?
    }

    /// Release the container or the connection (blocking).
    pub fn cleanup(&self) {
        match self {
            Remote::Docker(d) => d.cleanup(),
            Remote::Ssh(s) => s.cleanup(),
            Remote::Windows(w) => w.cleanup(),
        }
    }

    pub fn as_ssh(&self) -> Option<&SshEnvironment> {
        match self {
            Remote::Ssh(s) => Some(s),
            Remote::Docker(_) | Remote::Windows(_) => None,
        }
    }

    pub fn as_windows(&self) -> Option<&windows::WindowsEnvironment> {
        match self {
            Remote::Windows(w) => Some(w),
            Remote::Docker(_) | Remote::Ssh(_) => None,
        }
    }

    /// The shell the gate reads this environment's commands as.
    pub fn shell(&self) -> crate::gate::RemoteShell {
        match self {
            Remote::Windows(w) if w.shell == windows::Shell::Cmd => crate::gate::RemoteShell::Cmd,
            Remote::Windows(_) => crate::gate::RemoteShell::PowerShell,
            Remote::Docker(_) | Remote::Ssh(_) => crate::gate::RemoteShell::Posix,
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
    if !host.problem.is_empty() {
        return Err(host.problem);
    }
    let key = format!("{}@{name}", crate::env::task_key(ctx));
    if let Some(existing) = ACTIVE.lock().unwrap().get(&key) {
        return Ok(existing.clone());
    }
    let created = Arc::new(connect(&host, &ctx.config, &ctx.paths.home)?);
    let mut active = ACTIVE.lock().unwrap();
    Ok(active.entry(key).or_insert(created).clone())
}

/// The environment of machine `host` of the inventory: SSH for a POSIX machine, else a
/// Windows one over WinRM (its password looked up now) or over SSH. Nothing is sent yet.
pub fn connect(host: &Host, config: &Config, home: &std::path::Path) -> Result<Remote, String> {
    if !host.problem.is_empty() {
        return Err(host.problem.clone());
    }
    let timeout = crate::env::default_timeout(config);
    let (settings, cwd) = ssh::SshSettings::for_host(host, config);
    if !host.is_windows() {
        return Ok(Remote::Ssh(SshEnvironment::new(settings, &cwd, timeout, home)));
    }
    let shell = if host.shell == "cmd" { windows::Shell::Cmd } else { windows::Shell::PowerShell };
    let transport = if host.is_winrm() {
        windows::Transport::WinRm(Arc::new(winrm_client(host)?))
    } else {
        windows::Transport::Ssh(SshEnvironment::new(settings, "", timeout, home))
    };
    Ok(Remote::Windows(windows::WindowsEnvironment::new(&host.name, transport, shell, &host.cwd, timeout)))
}

/// The WinRM client of `host`, with its password from where the host says (registered with
/// the redactor, so it never shows in what the model reads).
pub fn winrm_client(host: &Host) -> Result<winrm::WinRmClient, String> {
    let https = host.scheme != "http";
    let port = match host.port.trim() {
        "" if https => 5986,
        "" => 5985,
        p => p.parse::<u16>().map_err(|_| format!("hosts.{}.port {p:?} is not a port", host.name))?,
    };
    if host.user.trim().is_empty() {
        return Err(format!("hosts.{}: WinRM needs a user (DOMAIN\\user, user@domain or user)", host.name));
    }
    let source = credentials::Source::parse(&host.password_source)?;
    let password = credentials::lookup(&host.name, &host.user, source, &host.password_env)?;
    crate::gate::register_credential_value(password.expose());
    let settings = winrm::WinRmSettings {
        name: host.name.clone(),
        address: host.address.clone(),
        port,
        https,
        auth: if host.auth == "basic" { winrm::Auth::Basic } else { winrm::Auth::Ntlm },
        login: host.user.clone(),
        ca_cert: host.ca_cert.clone(),
        cert_sha256: host.cert_sha256.clone(),
        channel_binding: host.channel_binding,
    };
    winrm::WinRmClient::new(settings, password)
}

/// A fresh environment to the Windows machine a checkpoint was recorded on, by its name in the
/// current inventory.
pub fn windows_for_checkpoint(
    config: &Config,
    name: &str,
    home: &std::path::Path,
) -> Result<windows::WindowsEnvironment, String> {
    let Some(host) = hosts::find(config, name).filter(Host::is_windows) else {
        return Err(format!("the Windows host {name} is no longer configured"));
    };
    match connect(&host, config, home)? {
        Remote::Windows(w) => Ok(w),
        _ => Err(format!("the Windows host {name} is no longer configured")),
    }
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
    hosts::inventory(config)
        .into_iter()
        .find(|h| !h.is_windows() && h.target() == host && same_port(&h.port))
        .map(|h| {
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
            // A backend is never a Windows machine; were it one, its files are over its
            // connection too.
            Remote::Ssh(_) | Remote::Windows(_) => Ok(FileAccess::Ssh(env)),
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
