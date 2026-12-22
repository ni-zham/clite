//! `clite-rust gateway ...`: run the messaging gateway, or manage it as a user service.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::{Config, Paths};
use clite_gateway::platform::Backoff;
use clite_gateway::service::{self, RESTART_EXIT_CODE, Service};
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

/// Cancel `stop` when the process is asked to stop.
pub(crate) fn stop_on_signal(stop: CancellationToken) {
    tokio::spawn(async move {
        clite_core::process::stop_requested().await;
        stop.cancel();
    });
}

/// `command` as it is typed for this profile.
fn typed(global: &GlobalArgs, command: &str) -> String {
    match profile(global).as_str() {
        "" => format!("clite-rust {command}"),
        profile => format!("clite-rust --profile {profile} {command}"),
    }
}

/// The gateway beside the server (`serve --gateway`), until `stop`. `/restart` starts it again,
/// and one that could not start (no network yet, say) is tried again.
pub async fn run_in_process(paths: Paths, global: GlobalArgs, stop: CancellationToken) {
    let beside = stop.child_token();
    let background = crate::cron::spawn_background(paths.clone(), &global, beside.clone());
    let agents = crate::agents::spawn_beside_gateway(&paths, &global, beside.clone());
    let how = Service { drain: Duration::from_secs(30), console: typed(&global, "serve --gateway") };
    let (mut backoff, mut said) = (Backoff::default(), String::new());
    while !stop.is_cancelled() {
        let began = Instant::now();
        match service::run_service(runner(&paths, &global), stop.clone(), how.clone()).await {
            Ok(RESTART_EXIT_CODE) => continue,
            Ok(_) => break,
            Err(e) => {
                let why = format!("{e:#}");
                if why != said {
                    tracing::error!("the gateway did not start, trying again: {why}");
                    eprintln!("clite-rust: gateway: {why}");
                    said = why;
                }
            }
        }
        let wait = tokio::time::sleep(backoff.after(began.elapsed()));
        let _ = stop.run_until_cancelled(wait).await;
    }
    beside.cancel();
    let _ = tokio::join!(agents, background.ended());
}

/// What the gateway's process does after `/restart`: the same command again, in its own place.
/// So it comes back with or without a service manager, and as the version that is installed now.
/// Returns only when that failed; the exit code then asks the service manager for it.
#[cfg(unix)]
pub fn start_again(executable: &Path) {
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(executable).args(std::env::args_os().skip(1)).exec();
    tracing::error!("could not start {} again: {error}", executable.display());
    eprintln!("clite-rust: could not start {} again: {error}", executable.display());
}

#[cfg(not(unix))]
pub fn start_again(_executable: &Path) {}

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
    let manages_service = matches!(
        action,
        GatewayAction::Install
            | GatewayAction::Uninstall
            | GatewayAction::Start
            | GatewayAction::Stop
            | GatewayAction::Restart
    );
    if manages_service && !service::service_supported() {
        eprintln!("{}", service::SERVICE_UNSUPPORTED);
        return Ok(1);
    }
    match action {
        GatewayAction::Run { drain } => {
            let stop = CancellationToken::new();
            stop_on_signal(stop.clone());
            // Scheduled jobs run beside the gateway, and deliver through it.
            let beside = stop.child_token();
            let background = crate::cron::spawn_background(paths.clone(), global, beside.clone());
            // Other agents' tasks run beside the gateway, so approvals reach the operator chat.
            let agents = crate::agents::spawn_beside_gateway(&paths, global, beside.clone());
            let installed = service::service_path(&profile, &user_home).exists();
            let console = typed(global, if installed { "gateway restart" } else { "gateway run" });
            let how = Service { drain: Duration::from_secs(drain), console };
            let result = service::run_service(runner(&paths, global), stop, how).await;
            beside.cancel();
            let _ = tokio::join!(agents, background.ended());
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
            let executable = clite_core::process::own_program()?.display().to_string();
            let path = service::install(&executable, &profile, &user_home)?;
            println!("Wrote {}.", path.display());
            println!("{}", seal_first_deploy(&paths, &config));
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
                println!("{}", paths.log_file().display());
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
        PairAction::Revoke { platform, user_id } => match store.revoke(&platform, &user_id) {
            Ok(true) => {
                println!("Revoked {user_id} on {platform}.");
                0
            }
            Ok(false) => {
                eprintln!("{user_id} was not approved on {platform}.");
                1
            }
            Err(e) => {
                eprintln!("{user_id} on {platform} is still approved: {e}");
                1
            }
        },
    }
}

/// A deploy seals the crucial code: the first one on a machine seals the binary the service
/// runs. Once sealed, only `clite-rust integrity seal` (which the agent may never run) seals
/// again, so a service installed again cannot paper over a changed binary.
pub fn seal_first_deploy(paths: &Paths, config: &Config) -> String {
    let integrity = clite_cron::integrity::Integrity::for_home(paths);
    if integrity.sealed_at().is_some() {
        return if clite_cron::integrity::tampered(&integrity.check()) {
            "The binary differs from this machine's seal: if this deploy is yours, run: clite-rust integrity seal"
                .into()
        } else {
            "The crucial code matches this machine's seal.".into()
        };
    }
    let by = crate::commands::sealed_by("clite-rust gateway install");
    match clite_cron::integrity::seal_home(paths, config, &by, clite_cron::now()) {
        Ok(lines) => lines.join("\n"),
        Err(e) => format!("The crucial code was not sealed ({e}); run: clite-rust integrity seal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_deploy_seals_and_a_later_one_only_reports() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        let config = Config::default();
        let said = seal_first_deploy(&paths, &config);
        assert!(said.starts_with("Sealed 1 crucial file(s)."), "{said}");
        let integrity = clite_cron::integrity::Integrity::for_home(&paths);
        assert!(integrity.check().is_empty());
        let first = integrity.sealed_at().unwrap();
        assert_eq!(seal_first_deploy(&paths, &config), "The crucial code matches this machine's seal.");
        assert_eq!(integrity.sealed_at(), Some(first));
        // A seal that names other code: the deploy does not paper over it.
        std::fs::write(
            paths.home.join("integrity.json"),
            r#"{"sealed_at": 1.0, "by": "x", "files": {"clite-rust": "fake-hash-not-real"}}"#,
        )
        .unwrap();
        assert!(seal_first_deploy(&paths, &config).contains("run: clite-rust integrity seal"));
        assert_eq!(integrity.sealed_at(), Some(1.0));
    }
}
