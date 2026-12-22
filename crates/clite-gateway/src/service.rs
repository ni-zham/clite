//! Running the gateway as a long-lived process (port of `service.py`): one gateway per home,
//! guarded by a lock. When it is to stop, the turns that run get some time to finish and new
//! messages are kept for the next start; a second request ends it at once. `/restart` ends it
//! with [`RESTART_EXIT_CODE`], for whoever runs it to start it again. This also writes the
//! per-user systemd unit or macOS LaunchAgent that keeps it running.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clite_core::InstanceLock;
use clite_core::Paths;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::platform::{Platform, PlatformFactory};
use crate::runner::Runner;

pub const SERVICE_NAME: &str = "clite-rust-gateway";
/// EX_TEMPFAIL: a non-zero exit, so `Restart=on-failure` brings the gateway back.
pub const RESTART_EXIT_CODE: i32 = 75;

/// How a gateway is run.
#[derive(Debug, Clone)]
pub struct Service {
    /// How long the turns that run get to finish when it stops.
    pub drain: Duration,
    /// The command that starts it again from a console.
    pub console: String,
}

/// The adapters this build has, by the name used under `gateway.platforms`.
pub fn platform_factories() -> Vec<(&'static str, PlatformFactory)> {
    vec![
        ("telegram", crate::telegram::TelegramAdapter::from_config as PlatformFactory),
        ("discord", crate::discord::DiscordAdapter::from_config as PlatformFactory),
        ("slack", crate::slack::SlackAdapter::from_config as PlatformFactory),
        ("whatsapp", crate::whatsapp::WhatsAppAdapter::from_config as PlatformFactory),
    ]
}

/// Platforms named in the config that have no adapter in this build yet.
pub const NOT_YET_PORTED: &[&str] = &[];

/// The `.env` keys each platform needs.
pub fn required_secrets(platform: &str) -> &'static [&'static str] {
    match platform {
        "telegram" => &[crate::telegram::TOKEN_ENV],
        "discord" => &[crate::discord::TOKEN_ENV],
        "slack" => &[crate::slack::APP_TOKEN_ENV, crate::slack::BOT_TOKEN_ENV],
        "whatsapp" => &[
            crate::whatsapp::ACCESS_TOKEN_ENV,
            crate::whatsapp::APP_SECRET_ENV,
            crate::whatsapp::VERIFY_TOKEN_ENV,
        ],
        _ => &[],
    }
}

/// `(name, enabled)` for every configured platform.
pub fn configured_platforms(config: &clite_core::Config) -> Vec<(String, bool, Value)> {
    let platforms = config.get_json("gateway.platforms").unwrap_or(Value::Null);
    platforms
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(name, section)| {
                    let enabled = section.is_object()
                        && section.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    (name.clone(), enabled, section.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Connect every enabled platform; one failing never stops the others. Returns the names
/// that started and a line for each that did not.
pub async fn connect_platforms(runner: &Arc<Runner>) -> (Vec<String>, Vec<String>) {
    let config = runner.config();
    let factories = platform_factories();
    let mut started = Vec::new();
    let mut problems = Vec::new();
    for (name, enabled, section) in configured_platforms(&config) {
        if !enabled {
            continue;
        }
        let Some((_, factory)) = factories.iter().find(|(n, _)| *n == name) else {
            let why = if NOT_YET_PORTED.contains(&name.as_str()) {
                "its adapter is not in clite-rust yet"
            } else {
                "no adapter is installed for this name"
            };
            problems.push(format!("{name}: {why}"));
            continue;
        };
        let adapter: anyhow::Result<Arc<dyn Platform>> = factory(&section, &config, &runner.paths);
        match adapter {
            Ok(adapter) => match runner.add_platform(adapter).await {
                Ok(()) => started.push(name),
                Err(e) => problems.push(format!("{name}: {e:#}")),
            },
            Err(e) => problems.push(format!("{name}: {e:#}")),
        }
    }
    for line in &problems {
        tracing::warn!("gateway platform {line}");
    }
    (started, problems)
}

/// An advisory lock on `<home>/gateway/.service.lock`: one gateway per home. The OS drops it
/// with the process, so a crash leaves nothing stale.
pub struct GatewayLock {
    _lock: InstanceLock,
}

fn lock_path(home: &Path) -> PathBuf {
    home.join("gateway").join(".service.lock")
}

impl GatewayLock {
    pub fn acquire(home: &Path) -> anyhow::Result<GatewayLock> {
        match InstanceLock::try_acquire(&lock_path(home))? {
            Some(lock) => Ok(GatewayLock { _lock: lock }),
            None => {
                anyhow::bail!("A gateway is already running for this home; use `clite-rust gateway status`.")
            }
        }
    }
}

/// `<home>/gateway/state.json`: what `gateway status` reports about a running gateway.
pub fn state_path(home: &Path) -> PathBuf {
    home.join("gateway").join("state.json")
}

fn write_state(home: &Path, state: &str, platforms: &[String]) {
    let body = json!({
        "pid": std::process::id(),
        "state": state,
        "platforms": platforms,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    });
    let _ = std::fs::create_dir_all(home.join("gateway"));
    let _ = clite_core::io::atomic_write(&state_path(home), body.to_string().as_bytes());
}

pub fn read_state(home: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(state_path(home)).ok()?).ok()
}

/// Whether the gateway that wrote the state file still holds the lock.
pub fn is_running(home: &Path) -> bool {
    InstanceLock::is_held(&lock_path(home))
}

/// Run until `stop` is cancelled or `/restart` is sent; the exit code to leave with.
pub async fn run_service(
    runner: Arc<Runner>,
    stop: CancellationToken,
    service: Service,
) -> anyhow::Result<i32> {
    let _lock = GatewayLock::acquire(&runner.paths.home)?;
    let (started, problems) = connect_platforms(&runner).await;
    if started.is_empty() {
        let mut message = String::from("No gateway platform started.");
        for line in problems {
            message.push_str(&format!("\n  {line}"));
        }
        message.push_str("\nSee `clite-rust gateway status` for how to configure one.");
        anyhow::bail!(message);
    }
    let drain = service.drain;
    let _ = runner.service.set(service);
    runner.start();
    write_state(&runner.paths.home, "running", &started);
    println!("Gateway running on {}. Press Ctrl+C to stop.", started.join(", "));
    for line in problems {
        println!("Not started: {line}");
    }
    let restarting = tokio::select! {
        _ = stop.cancelled() => false,
        _ = runner.restart.notified() => true,
    };
    runner.begin_drain();
    let finished = async {
        while runner.has_active_turns().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        _ = finished => {}
        _ = tokio::time::sleep(drain) => {}
        // Asked again: somebody does not want to wait.
        _ = clite_core::process::stop_requested() => {}
    }
    if runner.has_active_turns().await {
        runner.notify_interrupted().await;
    }
    runner.stop().await;
    write_state(&runner.paths.home, "stopped", &[]);
    // Asked to stop while it restarted, it does not start again.
    Ok(if restarting && !stop.is_cancelled() { RESTART_EXIT_CODE } else { 0 })
}

// ── the user service ─────────────────────────────────────────────────────────────────────

pub fn service_name(profile: &str) -> String {
    if profile.is_empty() || profile == "default" {
        SERVICE_NAME.into()
    } else {
        format!("{SERVICE_NAME}-{profile}")
    }
}

fn profile_args(profile: &str) -> Vec<String> {
    if profile.is_empty() || profile == "default" {
        Vec::new()
    } else {
        vec!["--profile".into(), profile.into()]
    }
}

fn command_line(executable: &str, profile: &str) -> Vec<String> {
    let mut args = vec![executable.to_string()];
    args.extend(profile_args(profile));
    args.extend(["gateway".to_string(), "run".to_string()]);
    args
}

/// systemd quotes an argument with spaces in double quotes.
fn systemd_quote(arg: &str) -> String {
    if arg.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

pub fn render_systemd_unit(executable: &str, profile: &str) -> String {
    let command: Vec<String> = command_line(executable, profile).iter().map(|a| systemd_quote(a)).collect();
    let profile = if profile.is_empty() { "default" } else { profile };
    format!(
        "[Unit]\nDescription=clite-rust gateway ({profile})\nAfter=network-online.target\n\n[Service]\nType=simple\nExecStart={}\nRestart=on-failure\nRestartSec=5\nKillSignal=SIGTERM\nTimeoutStopSec=120\n\n[Install]\nWantedBy=default.target\n",
        command.join(" ")
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn launch_agent_label(profile: &str) -> String {
    if profile.is_empty() || profile == "default" {
        "com.clite-rust.gateway".into()
    } else {
        format!("com.clite-rust.gateway.{profile}")
    }
}

pub fn render_launch_agent(executable: &str, profile: &str) -> String {
    let args: Vec<String> = command_line(executable, profile)
        .iter()
        .map(|a| format!("        <string>{}</string>", xml_escape(a)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>{}</string>\n    <key>ProgramArguments</key>\n    <array>\n{}\n    </array>\n    <key>RunAtLoad</key>\n    <true/>\n    <key>KeepAlive</key>\n    <true/>\n    <key>ExitTimeOut</key>\n    <integer>120</integer>\n</dict>\n</plist>\n",
        xml_escape(&launch_agent_label(profile)),
        args.join("\n")
    )
}

/// Whether this system has a user service manager clite-rust can install the gateway into
/// (systemd on Linux, launchd on macOS). Windows has none: run `gateway run` there instead.
pub fn service_supported() -> bool {
    cfg!(unix)
}

/// What to say where [`service_supported`] is false.
pub const SERVICE_UNSUPPORTED: &str = "A gateway user service is not available on this system (it needs systemd or \
launchd). Run `clite-rust gateway run` instead, for example from Task Scheduler at logon.";

/// Where this system keeps the user service for `profile`.
pub fn service_path(profile: &str, user_home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        user_home.join("Library").join("LaunchAgents").join(format!("{}.plist", launch_agent_label(profile)))
    } else {
        user_home
            .join(".config")
            .join("systemd")
            .join("user")
            .join(format!("{}.service", service_name(profile)))
    }
}

/// Write the user service definition; returns its path.
pub fn install(executable: &str, profile: &str, user_home: &Path) -> std::io::Result<PathBuf> {
    let path = service_path(profile, user_home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = if cfg!(target_os = "macos") {
        render_launch_agent(executable, profile)
    } else {
        render_systemd_unit(executable, profile)
    };
    std::fs::write(&path, body)?;
    Ok(path)
}

pub fn uninstall(profile: &str, user_home: &Path) -> std::io::Result<PathBuf> {
    let path = service_path(profile, user_home);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(e) => Err(e),
    }
}

/// The service manager command for `action` (start, stop, restart).
pub fn service_command(action: &str, profile: &str, user_home: &Path) -> Vec<String> {
    if cfg!(target_os = "macos") {
        let path = service_path(profile, user_home).display().to_string();
        match action {
            "start" => vec!["launchctl".into(), "load".into(), "-w".into(), path],
            "stop" => vec!["launchctl".into(), "unload".into(), path],
            _ => vec![
                "launchctl".into(),
                "kickstart".into(),
                "-k".into(),
                format!("gui/{}/{}", uid(), launch_agent_label(profile)),
            ],
        }
    } else {
        vec!["systemctl".into(), "--user".into(), action.into(), format!("{}.service", service_name(profile))]
    }
}

pub fn logs_command(profile: &str) -> Option<Vec<String>> {
    (cfg!(unix) && !cfg!(target_os = "macos")).then(|| {
        vec![
            "journalctl".into(),
            "--user-unit".into(),
            format!("{}.service", service_name(profile)),
            "--no-pager".into(),
            "-n".into(),
            "200".into(),
        ]
    })
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

/// A readable `gateway status`.
pub fn status_report(paths: &Paths, config: &clite_core::Config) -> String {
    let mut out = Vec::new();
    let names: Vec<&str> = platform_factories().iter().map(|(n, _)| *n).collect();
    out.push(format!("Adapters in this build: {}", names.join(", ")));
    let running = is_running(&paths.home);
    match (running, read_state(&paths.home)) {
        (true, Some(state)) => out.push(format!(
            "Gateway: running (pid {}) on {}",
            state.get("pid").map(crate::store::value_text).unwrap_or_default(),
            state
                .get("platforms")
                .and_then(Value::as_array)
                .map(|p| p.iter().map(crate::store::value_text).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        )),
        (true, None) => out.push("Gateway: running".into()),
        (false, _) => out.push("Gateway: not running".into()),
    }
    let configured = configured_platforms(config);
    if configured.is_empty() {
        out.push(
            "No platform is configured. Example:\n\n  gateway:\n    platforms:\n      telegram:\n        enabled: true\n        allowed_users: [123456789]\n\nand TELEGRAM_BOT_TOKEN in .env."
                .into(),
        );
        return out.join("\n");
    }
    for (name, enabled, _) in configured {
        let note = if names.contains(&name.as_str()) {
            ""
        } else if NOT_YET_PORTED.contains(&name.as_str()) {
            "  (not in clite-rust yet)"
        } else {
            "  (no adapter for this name)"
        };
        let missing: Vec<&str> =
            required_secrets(&name).iter().copied().filter(|key| paths.secret(key).is_none()).collect();
        let token = if missing.is_empty() {
            String::new()
        } else {
            format!("  ({} {} not set)", missing.join(", "), if missing.len() > 1 { "are" } else { "is" })
        };
        out.push(format!("{name:<12} {}{note}{token}", if enabled { "enabled" } else { "disabled" }));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_files_name_the_profile() {
        let unit = render_systemd_unit("/opt/my tools/clite-rust", "work");
        assert!(unit.contains("ExecStart=\"/opt/my tools/clite-rust\" --profile work gateway run"), "{unit}");
        assert!(unit.contains("Restart=on-failure"));
        assert!(
            render_systemd_unit("/bin/clite-rust", "default")
                .contains("ExecStart=/bin/clite-rust gateway run")
        );
        let plist = render_launch_agent("/bin/clite-rust", "a&b");
        assert!(plist.contains("<string>com.clite-rust.gateway.a&amp;b</string>"));
        assert!(plist.contains("<string>gateway</string>"));
        assert!(plist.contains("<key>ExitTimeOut</key>"), "launchd leaves the turns time to finish");
        assert_eq!(service_name("default"), "clite-rust-gateway");
        assert_eq!(service_name("work"), "clite-rust-gateway-work");
        let home = Path::new("/home/u");
        let path = install("/bin/clite-rust", "default", &tempfile::tempdir().unwrap().path().join("u"));
        assert!(path.is_ok());
        assert!(service_path("default", home).to_string_lossy().contains("clite-rust"));
    }

    #[test]
    fn one_gateway_per_home() {
        let dir = tempfile::tempdir().unwrap();
        let first = GatewayLock::acquire(dir.path()).unwrap();
        assert!(is_running(dir.path()));
        assert!(GatewayLock::acquire(dir.path()).is_err());
        drop(first);
        assert!(!is_running(dir.path()));
        assert!(GatewayLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn status_names_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config: clite_core::Config = serde_yaml_like(
            "gateway:\n  platforms:\n    telegram:\n      enabled: true\n    discord:\n      enabled: false\n    slack: {}\n    whatsapp: {}\n",
            dir.path(),
        );
        let report = status_report(&paths, &config);
        assert!(report.contains("Gateway: not running"));
        assert!(report.contains("telegram     enabled  (TELEGRAM_BOT_TOKEN is not set)"), "{report}");
        assert!(report.contains("discord      disabled  (DISCORD_BOT_TOKEN is not set)"), "{report}");
        assert!(
            report.contains("slack        enabled  (SLACK_APP_TOKEN, SLACK_BOT_TOKEN are not set)"),
            "{report}"
        );
        assert!(
            report.contains(
                "whatsapp     enabled  (WHATSAPP_ACCESS_TOKEN, WHATSAPP_APP_SECRET, WHATSAPP_VERIFY_TOKEN are not set)"
            ),
            "{report}"
        );
        let paths_with_env = {
            std::fs::write(dir.path().join(".env"), "WHATSAPP_APP_SECRET=fake-whatsapp-secret-not-real\n")
                .unwrap();
            Paths::at(dir.path())
        };
        let report = status_report(&paths_with_env, &config);
        assert!(
            report
                .contains("whatsapp     enabled  (WHATSAPP_ACCESS_TOKEN, WHATSAPP_VERIFY_TOKEN are not set)"),
            "{report}"
        );
        assert!(report.contains("Adapters in this build: telegram, discord, slack, whatsapp"), "{report}");
        let empty = status_report(&paths, &clite_core::Config::default());
        assert!(empty.contains("No platform is configured"));
    }

    fn serde_yaml_like(yaml: &str, dir: &Path) -> clite_core::Config {
        let file = dir.join("config.yaml");
        std::fs::write(&file, yaml).unwrap();
        clite_core::Config::load(&file).unwrap()
    }
}
