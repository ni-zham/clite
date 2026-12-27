//! `clite-rust hosts`: the machines the agent may run commands on (port of
//! `cli/subcommands/hosts.py`; see `clite_tools::environments::hosts`).

use clite_core::{CancellationToken, Config, Paths};
use clite_tools::environments::hosts::{self, Host};
use clite_tools::environments::{connect, credentials};

use crate::cli::HostsAction;

pub async fn command(paths: &Paths, config: &Config, action: Option<HostsAction>) -> i32 {
    match action.unwrap_or(HostsAction::List) {
        HostsAction::List => list(config),
        HostsAction::Check { names } => check(paths, config, names).await,
        HostsAction::Login { name } => login(config, &name).await,
        HostsAction::Logout { name } => logout(config, &name).await,
    }
}

/// `hosts login <name>`: the password, typed without echo, into the OS keyring.
async fn login(config: &Config, name: &str) -> i32 {
    let Some(host) = hosts::find(config, name) else {
        eprintln!("unknown host {name} (not in hosts:)");
        return 1;
    };
    if host.user.trim().is_empty() {
        eprintln!("hosts.{name} has no user; add one (DOMAIN\\user, user@domain or user) first");
        return 1;
    }
    let prompt = format!("Password for {} on {name}: ", host.user);
    let (name, user) = (host.name.clone(), host.user.clone());
    let stored = tokio::task::spawn_blocking(move || {
        let password =
            credentials::prompt_hidden(&prompt).map_err(|e| format!("could not read the password: {e}"))?;
        credentials::store(&name, &user, &password)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match stored {
        Ok(()) => {
            println!("Stored in the OS keyring as {}.", credentials::keyring_account(&host.name, &host.user));
            if host.password_source != "keyring" {
                println!("Set `password_source: keyring` under hosts.{} to use it.", host.name);
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `hosts logout <name>`: forget the keyring entry.
async fn logout(config: &Config, name: &str) -> i32 {
    let Some(host) = hosts::find(config, name) else {
        eprintln!("unknown host {name} (not in hosts:)");
        return 1;
    };
    let (name, user) = (host.name.clone(), host.user.clone());
    match tokio::task::spawn_blocking(move || credentials::delete(&name, &user))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    {
        Ok(()) => {
            println!("Removed {} from the OS keyring.", credentials::keyring_account(&host.name, &host.user));
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn list(config: &Config) -> i32 {
    let inventory = hosts::inventory(config);
    if inventory.is_empty() {
        println!("No hosts configured. Add them under `hosts:` in config.yaml, for example:");
        println!("  hosts:\n    vm-db: {{address: vm-db, user: deploy, role: database}}");
        return 0;
    }
    for host in &inventory {
        println!("{}", host.line());
    }
    0
}

/// Connect to each machine (or the named ones) and run `hostname && uptime`.
async fn check(paths: &Paths, config: &Config, names: Vec<String>) -> i32 {
    let inventory = hosts::inventory(config);
    let names = if names.is_empty() { hosts::names(config) } else { names };
    let mut status = 0;
    for name in names {
        let Some(host) = inventory.iter().find(|h| h.name == name) else {
            println!("{name:<20} unknown (not in hosts:)");
            status = 1;
            continue;
        };
        let result = run_check(paths, config, host).await;
        if result.exit_code == 0 {
            let line = result.output.split_whitespace().collect::<Vec<_>>().join(" ");
            println!("{name:<20} ok   {}", line.chars().take(100).collect::<String>());
        } else {
            println!("{name:<20} FAIL {}", result.output.trim().chars().take(200).collect::<String>());
            status = 1;
        }
    }
    status
}

async fn run_check(paths: &Paths, config: &Config, host: &Host) -> clite_tools::env::ExecResult {
    let environment = match connect(host, config, &paths.home) {
        Ok(environment) => environment,
        Err(output) => {
            return clite_tools::env::ExecResult {
                output,
                exit_code: 1,
                timed_out: false,
                interrupted: false,
                truncated: false,
            };
        }
    };
    let command = if host.is_windows() && host.shell == "cmd" {
        "hostname & ver"
    } else if host.is_windows() {
        "hostname; (Get-CimInstance Win32_OperatingSystem).Caption"
    } else {
        "hostname && uptime"
    };
    let result = environment.execute(command, None, 30, None, 50_000, &CancellationToken::new()).await;
    let _ = tokio::task::spawn_blocking(move || environment.cleanup()).await;
    result
}

/// Before `relaydesk install` reaches a Windows machine over WinRM: when neither the
/// environment nor the keyring has its password, ask for it without echo and hold it for this
/// process only (never written anywhere). SSH uses keys, so nothing is asked for it.
#[cfg(feature = "relaydesk")]
pub fn ask_password_if_needed(
    request: &clite_relaydesk::install::Request,
    config: &Config,
) -> Result<(), String> {
    use std::io::IsTerminal;
    let host: Host = clite_relaydesk::install::host_of(request, config)?;
    if !host.is_winrm() {
        return Ok(());
    }
    let source = credentials::Source::parse(&host.password_source)?;
    if credentials::lookup(&host.name, &host.user, source, &host.password_env).is_ok() {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "no password for {} on {}: export {} or store it with `clite-rust hosts login {}`",
            host.user, host.name, host.password_env, host.name
        ));
    }
    let password = credentials::prompt_hidden(&format!(
        "Password for {} on {} (kept for this run only): ",
        host.user, host.name
    ))
    .map_err(|e| format!("could not read the password: {e}"))?;
    credentials::hold_for_session(&host.name, &host.user, password)
}
