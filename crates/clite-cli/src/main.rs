//! `clite-rust`: the command line of C-lite (Rust).

mod agents;
mod auth;
mod backup;
mod cli;
mod commands;
mod cron;
mod evals;
mod ext;
mod gateway;
mod hosts;
mod journal;
mod memory;
mod repl;
mod skills;
mod tasks;

use std::io::{IsTerminal, Write};
use std::sync::Arc;

use clap::Parser;
use clite_agent::{Runtime, RuntimeOptions};
use clite_core::{Config, Paths};

use cli::{ChatArgs, Cli, Command, GlobalArgs};

fn main() {
    let cli = Cli::parse();
    // Asked now: an update may put another file in its place while this runs.
    let executable = clite_core::process::own_program();
    let runs_gateway =
        matches!(cli.command, Some(Command::Gateway { action: None | Some(cli::GatewayAction::Run { .. }) }));
    // The autonomous loop reaches the memory vault through clite-cron's opener.
    clite_cron::memory::install_memory(clite_memory::cron_link::cron_memory_opener(Some(
        std::sync::Arc::new(clite_tools::gate::redact),
    )));
    // ... and the skills curator, for the discoverer that offers to repair failing skills.
    clite_ext::skills::curator::install_for_loop();
    // ... and memory consolidation, for the initiative's reflection when the user goes quiet.
    clite_cron::wake::install_reflector(std::sync::Arc::new(|paths, config, idle_seconds, cancel| {
        Box::pin(async move {
            let redact: clite_memory::vault::Redactor = std::sync::Arc::new(clite_tools::gate::redact);
            match clite_memory::commands::reflect_home(&paths, &config, Some(redact), idle_seconds, &cancel)
                .await
            {
                Ok(report) => report.map(|r| r.summary()),
                Err(e) => {
                    tracing::warn!("idle reflection failed: {e}");
                    None
                }
            }
        })
    }));
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("clite-rust: could not start: {e}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(run(cli)).unwrap_or_else(|e| {
        tracing::error!("{e:#}");
        // The terminal may be what failed.
        let _ = writeln!(std::io::stderr(), "clite-rust: {e:#}");
        1
    });
    // Background tool processes (terminal sessions) die with us.
    clite_tools::shutdown();
    runtime.block_on(clite_ext::mcp::shutdown_mcp_servers());
    // PCs still taken over through RelayDesk are given back.
    #[cfg(feature = "relaydesk")]
    runtime.block_on(clite_relaydesk::shutdown());
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    if runs_gateway
        && code == clite_gateway::service::RESTART_EXIT_CODE
        && let Ok(executable) = executable
    {
        gateway::start_again(&executable);
    }
    std::process::exit(code);
}

/// Log to `<home>/logs/clite-rust.log` (never to the terminal, which the TUI owns).
fn setup_logging(paths: &Paths, config: Option<&Config>) {
    if std::fs::create_dir_all(paths.logs_dir()).is_err() {
        return;
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(paths.log_file()) else {
        return;
    };
    let level =
        config.map(|c| c.get_str("logging.level")).filter(|l| !l.is_empty()).unwrap_or_else(|| "info".into());
    let filter = tracing_subscriber::EnvFilter::try_from_env("CLITE_LOG")
        .or_else(|_| tracing_subscriber::EnvFilter::try_new(level.to_lowercase()))
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .with_target(true)
        .try_init();
}

async fn run(cli: Cli) -> anyhow::Result<i32> {
    let global = cli.global.clone();
    let paths = Paths::resolve(global.profile.as_deref());
    if let Err(e) = paths.ensure() {
        eprintln!("clite-rust: could not create {}: {e}", paths.home.display());
    }
    let busy_switched = clite_core::config::migrate_busy_input_mode(&paths.home, &paths.config_file());
    let config = Config::load(&paths.config_file());
    setup_logging(&paths, config.as_ref().ok());
    tracing::info!(
        "clite-rust {} starting: {:?}",
        clite_core::VERSION,
        std::env::args().skip(1).collect::<Vec<_>>()
    );
    if busy_switched {
        tracing::info!(
            "display.busy_input_mode was interrupt; switched to queue once (set it again to keep it)"
        );
    }

    match cli.command {
        Some(Command::Doctor) => return Ok(commands::doctor(&paths, config.as_ref(), &global)),
        Some(Command::Config { action }) => return commands::config(&paths, config.as_ref().ok(), action),
        Some(Command::Pentest { args }) => return commands::pentest(&paths, args),
        _ => {}
    }
    let config = config?;
    skills::sync_bundled(&paths);
    let session = matches!(
        cli.command,
        None | Some(Command::Chat(_))
            | Some(Command::Rpc { .. })
            | Some(Command::Serve { action: None, .. })
            | Some(Command::Gateway { .. })
            | Some(Command::Dashboard { .. })
    );
    if session {
        let cwd = global.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
        clite_ext::skills::curator::run_maintenance(&paths, &config, &cwd, None);
    }
    match cli.command {
        Some(Command::Sessions(action)) => commands::sessions(&paths, action),
        Some(Command::Model { name }) => commands::model(&paths, &config, &global, name),
        Some(Command::Providers) => Ok(commands::providers(&paths, &config)),
        Some(Command::Auth { action }) => auth::command(&paths, &config, action).await,
        Some(Command::Backup { action }) => backup::command(&paths, &config, action).await,
        Some(Command::Chat(args)) => chat(paths, config, &global, args, false).await,
        Some(Command::Rpc { platform }) => {
            let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
            factory.provider = global.provider.clone();
            factory.max_turns = global.max_turns;
            let hub = clite_rpc::Hub::new(
                std::sync::Arc::new(factory),
                clite_rpc::HubOptions::from_config(&config),
            );
            let platform = platform
                .or_else(|| std::env::var("CLITE_RPC_PLATFORM").ok().filter(|p| !p.is_empty()))
                .unwrap_or_else(|| "tui".into());
            clite_rpc::stdio::serve(hub, &platform, tokio::io::stdin(), tokio::io::stdout()).await?;
            Ok(0)
        }
        Some(Command::Acp) => {
            let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
            factory.provider = global.provider.clone();
            factory.max_turns = global.max_turns;
            clite_rpc::acp::serve(std::sync::Arc::new(factory), tokio::io::stdin(), tokio::io::stdout())
                .await?;
            Ok(0)
        }
        Some(Command::Serve { action: Some(cli::ServeAction::Token { action }), .. }) => {
            Ok(serve_tokens(&paths, action))
        }
        Some(Command::Serve { options, action: None }) => serve(paths, config, &global, options, false).await,
        Some(Command::Gateway { action }) => {
            gateway::command(paths, config, &global, action.unwrap_or(cli::GatewayAction::Run { drain: 60 }))
                .await
        }
        Some(Command::Hosts { action }) => Ok(hosts::command(&paths, &config, action).await),
        Some(Command::Cron { action }) => {
            cron::command(paths, config, &global, action.unwrap_or(cli::CronCommand::List)).await
        }
        Some(Command::Tasks { action }) => {
            tasks::command(paths, config, &global, action.unwrap_or(cli::TasksCommand::Status)).await
        }
        Some(Command::Goals { action }) => {
            Ok(cron::goals(&paths, &config, action.unwrap_or(cli::GoalsCommand::List)))
        }
        Some(Command::Dashboard { options, no_open }) => {
            serve(paths, config, &global, options, !no_open).await
        }
        Some(Command::Mikrotik { action }) => Ok(mikrotik(&paths, &config, action).await),
        #[cfg(feature = "relaydesk")]
        Some(Command::Relaydesk { action }) => Ok(relaydesk(&paths, &config, action).await),
        None => {
            let args = ChatArgs { query: cli.query, ..ChatArgs::default() };
            chat(paths, config, &global, args, true).await
        }
        Some(Command::Mcp { action }) => ext::mcp(&paths, config, &global, action).await,
        Some(Command::Agents { action }) => Ok(agents::command(&paths, &config, &global, action).await),
        Some(Command::Plugins { action }) => ext::plugins(&paths, &config, &global, action).await,
        Some(Command::Hooks { action }) => ext::hooks(&paths, &config, action),
        Some(Command::Skills { action }) => Ok(skills::skills(&paths, &config, &global, action).await),
        Some(Command::Memory { action }) => Ok(memory::command(&paths, &config, action).await),
        Some(Command::Journal { action }) => Ok(journal::command(&paths, &config, action)),
        Some(Command::Insights { days, json }) => Ok(memory::insights(&paths, days, json)),
        Some(Command::Integrity { action }) => Ok(commands::integrity(&paths, &config, action)),
        Some(Command::Eval { action }) => Ok(evals::eval(&paths, &global, action).await),
        Some(Command::Evolve { action }) => Ok(evals::evolve(&paths, &config, &global, action).await),
        Some(Command::Doctor) | Some(Command::Config { .. }) | Some(Command::Pentest { .. }) => {
            unreachable!("handled above")
        }
    }
}

/// `clite-rust mikrotik list|test`.
#[cfg(feature = "relaydesk")]
async fn relaydesk(paths: &Paths, config: &Config, action: Option<cli::RelaydeskAction>) -> i32 {
    match action.unwrap_or(cli::RelaydeskAction::Doctor) {
        cli::RelaydeskAction::Doctor => {
            let (ok, report) = clite_relaydesk::doctor(paths, config).await;
            println!("{report}");
            if ok { 0 } else { 1 }
        }
        cli::RelaydeskAction::Install {
            host,
            address,
            user,
            port,
            key,
            transport,
            os,
            method,
            no_start,
            register_host,
        } => {
            let args = serde_json::json!({
                "host": host, "address": address, "user": user, "port": port, "key": key,
                "transport": transport, "os": os, "method": method, "start": !no_start,
                "register_host": register_host,
            });
            let request = match clite_relaydesk::install::request_from_args(&args) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("clite-rust: {e}");
                    return 2;
                }
            };
            if !request.is_local()
                && let Err(e) = hosts::ask_password_if_needed(&request, config)
            {
                eprintln!("clite-rust: {e}");
                return 1;
            }
            let mut ctx =
                clite_core::ToolContext::for_test(std::env::current_dir().unwrap_or_default(), paths.clone());
            ctx.session_id = format!("relaydesk-install-{}", std::process::id());
            ctx.task_id = ctx.session_id.clone();
            ctx.config = std::sync::Arc::new(config.clone());
            ctx.approver = std::sync::Arc::new(repl::StdinApprover::new());
            ctx.mode = clite_core::PermissionMode::Normal;
            let outcome = clite_relaydesk::install::install(request, &ctx).await;
            println!("{}", clite_tools::gate::redact(&outcome.text()));
            if outcome.installed { 0 } else { 1 }
        }
        cli::RelaydeskAction::Devices => match clite_relaydesk::devices(paths, config).await {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("clite-rust: {e}");
                1
            }
        },
    }
}

async fn mikrotik(paths: &Paths, config: &Config, action: Option<cli::MikrotikAction>) -> i32 {
    match action.unwrap_or(cli::MikrotikAction::List) {
        cli::MikrotikAction::List => {
            let lines = clite_tools::mikrotik::describe_routers(paths, config);
            if lines.is_empty() {
                println!(
                    "No routers are configured (mikrotik.routers in {}).",
                    paths.config_file().display()
                );
            }
            for line in lines {
                println!("{line}");
            }
            if !config.get_list("toolsets").iter().any(|t| t == "mikrotik" || t == "all" || t == "*") {
                println!(
                    "The mikrotik toolset is not enabled; add it to `toolsets` to let the agent use it."
                );
            }
            0
        }
        cli::MikrotikAction::Test { router } => {
            match clite_tools::mikrotik::test_router(paths, config, router.as_deref()).await {
                Ok(report) => {
                    println!("{report}");
                    0
                }
                Err(e) => {
                    eprintln!("clite-rust: {e}");
                    1
                }
            }
        }
    }
}

/// `clite-rust serve` and `clite-rust dashboard`.
async fn serve(
    paths: Paths,
    config: Config,
    global: &cli::GlobalArgs,
    args: cli::ServeArgs,
    open_browser: bool,
) -> anyhow::Result<i32> {
    let args_gateway = args.gateway;
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = global.provider.clone();
    factory.max_turns = global.max_turns;
    let hub = clite_rpc::Hub::new(std::sync::Arc::new(factory), clite_rpc::HubOptions::from_config(&config));
    let configured_host = config.get_str("server.host");
    let options = clite_server::ServeOptions {
        host: args.host.unwrap_or(if configured_host.is_empty() {
            "127.0.0.1".into()
        } else {
            configured_host
        }),
        port: args.port.unwrap_or_else(|| config.get_u64("server.port").unwrap_or(0) as u16),
        tls_cert: args.tls_cert,
        tls_key: args.tls_key,
        insecure: args.insecure,
        open_browser,
        ..clite_server::ServeOptions::default()
    };
    if !args_gateway {
        return clite_server::serve(hub, options).await;
    }
    // Both begin to stop at the same signal, and what ends the server ends the gateway.
    let stop = tokio_util::sync::CancellationToken::new();
    gateway::stop_on_signal(stop.clone());
    let gateway = tokio::spawn(gateway::run_in_process(paths.clone(), global.clone(), stop.clone()));
    let code = clite_server::serve(hub, options).await;
    stop.cancel();
    let _ = gateway.await;
    code
}

/// `clite-rust serve token create|list|revoke`.
fn serve_tokens(paths: &Paths, action: cli::TokenAction) -> i32 {
    let store = clite_server::TokenStore::for_home(&paths.home);
    let when = |t: f64| {
        chrono::DateTime::from_timestamp(t as i64, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
    };
    match action {
        cli::TokenAction::Create { name, days } => match store.create(&name, days) {
            Ok((record, secret)) => {
                // The only time the value is shown: it is stored as a hash.
                println!(
                    "Token '{}' created. Copy it now; it is not stored and cannot be shown again.",
                    record.name
                );
                println!("{secret}");
                if let Some(at) = record.expires_at {
                    println!("It expires {}.", when(at));
                }
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
        cli::TokenAction::List => {
            let records = store.list();
            if records.is_empty() {
                println!("No named tokens. Create one with `clite-rust serve token create <name>`.");
            }
            for r in records {
                let expires = r.expires_at.map(when).unwrap_or_else(|| "never".into());
                let used = r.last_used_at.map(when).unwrap_or_else(|| "never".into());
                let state = if r.expired() { "expired" } else { "active" };
                println!("{:<24} {state:<8} expires: {expires:<20} last used: {used}", r.name);
            }
            0
        }
        cli::TokenAction::Revoke { name } => match store.revoke(&name) {
            Ok(true) => {
                println!(
                    "Revoked '{}'. A client already connected with it is cut off on its next message.",
                    name.trim()
                );
                0
            }
            Ok(false) => {
                println!("No token named '{}'.", name.trim());
                1
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
    }
}

/// Runtime options from the global flags.
fn runtime_options(
    paths: Paths,
    config: Config,
    global: &GlobalArgs,
    platform: &str,
) -> anyhow::Result<RuntimeOptions> {
    let (provider, model) = global.provider_and_model(|p| commands::known_provider(&config, p));
    let resume = if let Some(r) = &global.resume {
        Some(r.clone())
    } else if global.continue_last {
        match commands::latest_session(&paths)? {
            Some(id) => Some(id),
            None => anyhow::bail!("there is no earlier session to continue"),
        }
    } else {
        None
    };
    let cwd = match &global.cwd {
        Some(dir) => {
            let dir = if dir.is_absolute() { dir.clone() } else { std::env::current_dir()?.join(dir) };
            anyhow::ensure!(dir.is_dir(), "--cwd {} is not a directory", dir.display());
            Some(dir)
        }
        None => None,
    };
    Ok(RuntimeOptions {
        paths,
        config,
        platform: platform.to_string(),
        provider,
        model,
        toolsets: global.toolset_list(),
        cwd,
        yolo: global.yolo,
        mode: global.permission_mode,
        resume,
        max_turns: global.max_turns,
    })
}

/// Whether an interactive chat opens in the TUI: the default command on a terminal, or
/// `chat --tui`; never with options only the plain prompt takes.
fn wants_tui(args: &ChatArgs, default_command: bool, global: &GlobalArgs, terminal: bool) -> bool {
    if args.classic || !terminal {
        return false;
    }
    if args.tui {
        return true;
    }
    if global.toolsets.is_some() || global.max_turns.is_some() || !args.image.is_empty() {
        return false;
    }
    default_command
}

async fn chat(
    paths: Paths,
    config: Config,
    global: &GlobalArgs,
    args: ChatArgs,
    default_command: bool,
) -> anyhow::Result<i32> {
    if let Some(query) = args.query.clone() {
        let options = runtime_options(paths, config, global, "cli")?;
        let rt = Runtime::new(options, Arc::new(repl::StdinApprover::new())).await?;
        let opts = repl::OneShot { json: args.json, quiet: args.quiet, images: args.image.clone() };
        return repl::run_single_query(rt, &query, opts).await;
    }
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if wants_tui(&args, default_command, global, terminal) {
        let options = runtime_options(paths, config, global, "tui")?;
        return clite_tui::run(options).await;
    }
    let options = runtime_options(paths, config, global, "cli")?;
    let rt = Runtime::new(options, Arc::new(repl::StdinApprover::new())).await?;
    repl::run_repl(rt, args.image.clone()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use cli::{ConfigCommand, ExportFormat, SessionsCommand};
    use std::path::PathBuf;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("clite-rust").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_flags_work_before_and_after_the_command() {
        let cli = parse(&["-p", "work", "--provider", "openai", "-m", "gpt-x", "--yolo", "chat", "-q", "hi"]);
        assert_eq!(cli.global.profile.as_deref(), Some("work"));
        assert_eq!(cli.global.provider.as_deref(), Some("openai"));
        assert_eq!(cli.global.model.as_deref(), Some("gpt-x"));
        assert!(cli.global.yolo);
        match cli.command {
            Some(Command::Chat(args)) => assert_eq!(args.query.as_deref(), Some("hi")),
            other => panic!("{other:?}"),
        }
        let cli = parse(&["chat", "--cwd", "/tmp", "-r", "abc", "--yolo"]);
        assert_eq!(cli.global.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(cli.global.resume.as_deref(), Some("abc"));
        assert!(cli.global.yolo);
    }

    #[test]
    fn permission_flags() {
        let cli = parse(&["--dangerously-skip-approvals"]);
        assert!(cli.global.yolo);
        let cli = parse(&["chat", "--permission-mode", "plan"]);
        assert_eq!(cli.global.permission_mode, Some(clite_core::PermissionMode::Plan));
        assert!(Cli::try_parse_from(["clite-rust", "--permission-mode", "bypass"]).is_err());
    }

    #[test]
    fn default_command_takes_a_query_and_continue() {
        let cli = parse(&["-q", "what time is it"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.query.as_deref(), Some("what time is it"));
        let cli = parse(&["-c"]);
        assert!(cli.global.continue_last);
        assert!(Cli::try_parse_from(["clite-rust", "-c", "-r", "x"]).is_err());
    }

    #[test]
    fn backup_subcommands() {
        assert!(matches!(parse(&["backup"]).command, Some(Command::Backup { action: None })));
        match parse(&["backup", "restore", "2", "--yes"]).command {
            Some(Command::Backup { action: Some(cli::BackupAction::Restore { which, yes: true }) }) => {
                assert_eq!(which, "2")
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["backup", "create", "--no-secrets"]).command,
            Some(Command::Backup { action: Some(cli::BackupAction::Now { no_secrets: true }) })
        ));
        assert!(matches!(
            parse(&["backup", "login", "--device"]).command,
            Some(Command::Backup {
                action: Some(cli::BackupAction::Login { device: true, no_browser: false })
            })
        ));
        assert!(matches!(
            parse(&["backup", "passphrase", "set"]).command,
            Some(Command::Backup {
                action: Some(cli::BackupAction::Passphrase { action: cli::PassphraseAction::Set })
            })
        ));
    }

    #[test]
    fn sessions_subcommands() {
        match parse(&["sessions", "list", "-n", "5"]).command {
            Some(Command::Sessions(SessionsCommand::List { limit: 5, all: false })) => {}
            other => panic!("{other:?}"),
        }
        match parse(&["sessions", "export", "abc", "--format", "json"]).command {
            Some(Command::Sessions(SessionsCommand::Export {
                session,
                format: ExportFormat::Json,
                output: None,
            })) => {
                assert_eq!(session, "abc")
            }
            other => panic!("{other:?}"),
        }
        match parse(&["sessions", "export", "abc"]).command {
            Some(Command::Sessions(SessionsCommand::Export { format: ExportFormat::Md, .. })) => {}
            other => panic!("{other:?}"),
        }
        match parse(&["sessions", "search", "rust", "port"]).command {
            Some(Command::Sessions(SessionsCommand::Search { query, limit: 20 })) => {
                assert_eq!(query, ["rust", "port"])
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["sessions", "show", "x"]).command,
            Some(Command::Sessions(SessionsCommand::Show { .. }))
        ));
        assert!(matches!(
            parse(&["sessions", "delete", "x"]).command,
            Some(Command::Sessions(SessionsCommand::Delete { .. }))
        ));
        assert!(Cli::try_parse_from(["clite-rust", "sessions", "export", "x", "--format", "pdf"]).is_err());
    }

    #[test]
    fn config_model_providers_doctor() {
        assert!(matches!(parse(&["config"]).command, Some(Command::Config { action: None })));
        assert!(matches!(
            parse(&["config", "path"]).command,
            Some(Command::Config { action: Some(ConfigCommand::Path) })
        ));
        match parse(&["config", "set", "compression.threshold", "0.7"]).command {
            Some(Command::Config { action: Some(ConfigCommand::Set { key, value }) }) => {
                assert_eq!((key.as_str(), value.as_str()), ("compression.threshold", "0.7"))
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["config", "get", "a.b"]).command,
            Some(Command::Config { action: Some(ConfigCommand::Get { .. }) })
        ));
        assert!(matches!(parse(&["model"]).command, Some(Command::Model { name: None })));
        assert!(matches!(parse(&["model", "openai:gpt-x"]).command, Some(Command::Model { name: Some(_) })));
        assert!(matches!(parse(&["providers"]).command, Some(Command::Providers)));
        assert!(matches!(parse(&["doctor"]).command, Some(Command::Doctor)));
        assert!(matches!(parse(&["integrity"]).command, Some(Command::Integrity { action: None })));
        assert!(matches!(
            parse(&["integrity", "seal"]).command,
            Some(Command::Integrity { action: Some(cli::IntegrityAction::Seal) })
        ));
    }

    #[test]
    fn pentest_command_captures_trailing_args() {
        match parse(&["pentest", "add", "192.168.88.0/24"]).command {
            Some(Command::Pentest { args }) => assert_eq!(args, vec!["add", "192.168.88.0/24"]),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse(&["pentest"]).command, Some(Command::Pentest { .. })));
    }

    #[test]
    fn mikrotik_commands() {
        assert!(matches!(parse(&["mikrotik"]).command, Some(Command::Mikrotik { action: None })));
        assert!(matches!(
            parse(&["mikrotik", "list"]).command,
            Some(Command::Mikrotik { action: Some(cli::MikrotikAction::List) })
        ));
        match parse(&["mikrotik", "test", "office"]).command {
            Some(Command::Mikrotik { action: Some(cli::MikrotikAction::Test { router }) }) => {
                assert_eq!(router.as_deref(), Some("office"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn provider_model_shorthand() {
        let g = GlobalArgs { model: Some("anthropic:claude-x".into()), ..GlobalArgs::default() };
        assert_eq!(
            g.provider_and_model(|p| p == "anthropic"),
            (Some("anthropic".into()), Some("claude-x".into()))
        );
        // Unknown prefix: the colon is part of the model id (e.g. an ollama tag).
        let g = GlobalArgs { model: Some("llama3:8b".into()), ..GlobalArgs::default() };
        assert_eq!(g.provider_and_model(|_| false), (None, Some("llama3:8b".into())));
        let g = GlobalArgs { toolsets: Some("file, terminal,,web".into()), ..GlobalArgs::default() };
        assert_eq!(g.toolset_list().unwrap(), vec!["file", "terminal", "web"]);
    }

    #[test]
    fn tui_only_on_a_terminal_for_the_default_command() {
        let none = GlobalArgs::default();
        let plain = ChatArgs::default();
        assert!(wants_tui(&plain, true, &none, true));
        assert!(!wants_tui(&plain, true, &none, false));
        assert!(!wants_tui(&plain, false, &none, true));
        assert!(wants_tui(&ChatArgs { tui: true, ..ChatArgs::default() }, false, &none, true));
        assert!(!wants_tui(&ChatArgs { classic: true, ..ChatArgs::default() }, true, &none, true));
        let limited = GlobalArgs { max_turns: Some(3), ..GlobalArgs::default() };
        assert!(!wants_tui(&plain, true, &limited, true));
    }

    #[test]
    fn version_flag() {
        let err = Cli::try_parse_from(["clite-rust", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn extension_commands_parse() {
        use crate::ext::{HooksAction, McpAction, PluginsAction};
        assert!(matches!(parse(&["mcp"]).command, Some(Command::Mcp { action: None })));
        match parse(&[
            "mcp",
            "add",
            "files",
            "--command",
            "npx",
            "--args",
            "-y server /notes",
            "--header",
            "A=b",
            "--env",
            "TOKEN=${TOKEN}",
        ])
        .command
        {
            Some(Command::Mcp { action: Some(McpAction::Add { name, command, args, header, env, .. }) }) => {
                assert_eq!(name, "files");
                assert_eq!(command.as_deref(), Some("npx"));
                assert_eq!(crate::ext::split_args(&args), ["-y", "server", "/notes"]);
                assert_eq!(crate::ext::parse_headers(&header).unwrap()["A"], "b");
                assert_eq!(crate::ext::parse_env(&env).unwrap()["TOKEN"], "${TOKEN}");
            }
            other => panic!("{other:?}"),
        }
        assert!(crate::ext::parse_headers(&["novalue".into()]).is_err());
        assert!(crate::ext::parse_env(&["novalue".into()]).is_err());
        match parse(&["--cwd", "/tmp", "mcp", "serve", "--transport", "http", "--port", "9000"]) {
            Cli {
                command: Some(Command::Mcp { action: Some(McpAction::Serve { transport, port, .. }) }),
                global,
                ..
            } => {
                assert_eq!((transport.as_deref(), port), (Some("http"), Some(9000)));
                assert_eq!(global.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["clite-rust", "mcp", "serve", "--transport", "ws"]).is_err());
        assert!(matches!(
            parse(&["mcp", "test", "x", "--json"]).command,
            Some(Command::Mcp { action: Some(McpAction::Test { json: true, .. }) })
        ));
        assert!(matches!(
            parse(&["plugins", "enable", "demo"]).command,
            Some(Command::Plugins { action: Some(PluginsAction::Enable { .. }) })
        ));
        assert!(matches!(
            parse(&["plugins", "new", "demo", "--dir", "/tmp"]).command,
            Some(Command::Plugins { action: Some(PluginsAction::New { .. }) })
        ));
        assert!(matches!(
            parse(&["hooks", "approve", "--yes"]).command,
            Some(Command::Hooks { action: Some(HooksAction::Approve { yes: true }) })
        ));
        assert!(matches!(
            parse(&["hooks", "revoke", "--all"]).command,
            Some(Command::Hooks { action: Some(HooksAction::Revoke { all: true, hook_command: None }) })
        ));
        match parse(&["hooks", "test", "pre_tool_call"]).command {
            Some(Command::Hooks { action: Some(HooksAction::Test { tool, input, .. }) }) => {
                assert_eq!(tool, "terminal");
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&input).unwrap()["command"],
                    "echo hello"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}
