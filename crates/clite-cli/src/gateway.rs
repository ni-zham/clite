//! `clite-rust gateway ...`: run the messaging gateway, or manage it as a user service.

use std::sync::Arc;
use std::time::Duration;

use clite_core::{Config, Paths};
use clite_gateway::service;
use tokio_util::sync::CancellationToken;

use crate::cli::{GatewayAction, GlobalArgs, PairAction};

fn profile(global: &GlobalArgs) -> String {
    global.profile.clone().unwrap_or_default()
}

fn runner(paths: &Paths, global: &GlobalArgs) -> Arc<clite_gateway::Runner> {
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = global.provider.clone();
    factory.max_turns = global.max_turns;
    clite_gateway::Runner::new(clite_gateway::RunnerOptions {
        paths: paths.clone(),
        factory: Arc::new(factory),
    })
}

/// Cancel `stop` on Ctrl+C, or on SIGTERM where there is one (what a service manager sends).
pub(crate) fn stop_on_signal(stop: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            match signal(SignalKind::terminate()) {
                Ok(mut term) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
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
        stop.cancel();
    });
}

/// The gateway beside the server (`serve --gateway`): runs until `stop` is cancelled.
pub async fn run_in_process(
    paths: Paths,
    global: GlobalArgs,
    stop: CancellationToken,
) -> anyhow::Result<i32> {
    let scheduler = stop.child_token();
    crate::cron::spawn_scheduler(paths.clone(), &global, true, scheduler.clone());
    let result = service::run_service(runner(&paths, &global), stop, Duration::from_secs(30)).await;
    scheduler.cancel();
    result
}

fn run_manager(args: Vec<String>) -> anyhow::Result<i32> {
    let Some((program, rest)) = args.split_first() else { return Ok(1) };
    match std::process::Command::new(program).args(rest).status() {
        Ok(status) => Ok(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("Could not run {program}: {e}. Run it yourself: {}", args.join(" "));
            Ok(1)
        }
    }
}

pub async fn command(
    paths: Paths,
    config: Config,
    global: &GlobalArgs,
    action: GatewayAction,
) -> anyhow::Result<i32> {
    let profile = profile(global);
    let user_home = dirs::home_dir().unwrap_or_else(|| paths.home.clone());
    match action {
        GatewayAction::Run { drain } => {
            let stop = CancellationToken::new();
            stop_on_signal(stop.clone());
            // Scheduled jobs run beside the gateway, and deliver through it.
            let scheduler = stop.child_token();
            crate::cron::spawn_scheduler(paths.clone(), global, true, scheduler.clone());
            let result = service::run_service(runner(&paths, global), stop, Duration::from_secs(drain)).await;
            scheduler.cancel();
            match result {
                Ok(code) => Ok(code),
                Err(e) => {
                    eprintln!("{e:#}");
                    Ok(1)
                }
            }
        }
        GatewayAction::Status => {
            println!("{}", service::status_report(&paths, &config));
            Ok(0)
        }
        GatewayAction::Install => {
            let executable = std::env::current_exe()?.display().to_string();
            let path = service::install(&executable, &profile, &user_home)?;
            println!("Wrote {}.", path.display());
            if cfg!(target_os = "macos") {
                println!("Start it with: clite-rust gateway start");
            } else {
                println!(
                    "Load it with: systemctl --user daemon-reload && systemctl --user enable --now {}.service",
                    service::service_name(&profile)
                );
                println!("To keep it running after you log out: loginctl enable-linger $USER");
            }
            Ok(0)
        }
        GatewayAction::Uninstall => {
            if !cfg!(target_os = "macos") {
                let _ = run_manager(service::service_command("stop", &profile, &user_home));
            }
            let path = service::uninstall(&profile, &user_home)?;
            println!("Removed {}.", path.display());
            Ok(0)
        }
        GatewayAction::Start => run_manager(service::service_command("start", &profile, &user_home)),
        GatewayAction::Stop => run_manager(service::service_command("stop", &profile, &user_home)),
        GatewayAction::Restart => run_manager(service::service_command("restart", &profile, &user_home)),
        GatewayAction::Logs => match service::logs_command(&profile) {
            Some(args) => run_manager(args),
            None => {
                println!("{}", paths.logs_dir().join("gateway.log").display());
                Ok(0)
            }
        },
        GatewayAction::Pair { action } => Ok(pair(&paths, action.unwrap_or(PairAction::List))),
    }
}

fn pair(paths: &Paths, action: PairAction) -> i32 {
    let store = clite_gateway::store::PairingStore::new(&paths.home);
    match action {
        PairAction::List => {
            let (pending, approved) = store.list(None);
            let mut any = false;
            for (title, value) in [("Waiting for approval", &pending), ("Approved", &approved)] {
                let Some(platforms) = value.as_object() else { continue };
                for (platform, entries) in platforms {
                    let Some(entries) = entries.as_object() else { continue };
                    for (key, entry) in entries {
                        any = true;
                        let name = entry.get("user_name").and_then(|v| v.as_str()).unwrap_or("");
                        let user = entry.get("user_id").and_then(|v| v.as_str()).unwrap_or(key);
                        if title == "Approved" {
                            println!("{title}: {platform} {user} {name}");
                        } else {
                            println!("{title}: {platform} code {key} from {user} {name}");
                        }
                    }
                }
            }
            if !any {
                println!("Nobody is paired or waiting.");
            }
            0
        }
        PairAction::Approve { platform, code } => match store.approve(&platform, &code, None) {
            Ok(Some(user)) => {
                println!("Approved {} ({}) on {platform}.", user.user_name, user.user_id);
                0
            }
            Ok(None) => {
                eprintln!("No live code {code} on {platform}.");
                1
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        PairAction::Revoke { platform, user_id } => {
            if store.revoke(&platform, &user_id) {
                println!("Revoked {user_id} on {platform}.");
                0
            } else {
                eprintln!("{user_id} was not approved on {platform}.");
                1
            }
        }
    }
}
