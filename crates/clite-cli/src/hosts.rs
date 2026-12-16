//! `clite-rust hosts`: the machines the agent may run commands on (port of
//! `cli/subcommands/hosts.py`; see `clite_tools::environments::hosts`).

use clite_core::{CancellationToken, Config, Paths};
use clite_tools::environments::SshEnvironment;
use clite_tools::environments::hosts::{self, Host};
use clite_tools::environments::ssh::SshSettings;

use crate::cli::HostsAction;

pub async fn command(paths: &Paths, config: &Config, action: Option<HostsAction>) -> i32 {
    match action.unwrap_or(HostsAction::List) {
        HostsAction::List => list(config),
        HostsAction::Check { names } => check(paths, config, names).await,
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
    let (settings, cwd): (SshSettings, String) = SshSettings::for_host(host, config);
    let environment = SshEnvironment::new(settings, &cwd, 30, &paths.home);
    let result =
        environment.execute("hostname && uptime", None, 30, None, 50_000, &CancellationToken::new()).await;
    let _ = tokio::task::spawn_blocking(move || environment.cleanup()).await;
    result
}
