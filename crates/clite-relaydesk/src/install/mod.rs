//! `relaydesk_install` and `clite-rust relaydesk install`: put RelayDesk on a PC and register
//! it with C-lite, so the `relaydesk_*` tools can reach that PC.
//!
//! The target is this machine (`local`) or a machine of the `hosts` inventory (SSH for Linux,
//! WinRM or OpenSSH for Windows), reached with the same transport and the same credentials as
//! the terminal's `host` argument: an SSH key by path, a Windows password from the process
//! environment, the OS keyring or a hidden prompt, held for this process only. No credential
//! goes into the config, a log, memory or the repo, and every one is redacted from what the
//! model reads.
//!
//! The steps, each reported:
//!
//! 1. **Look** at the machine (changes nothing): OS, architecture, desktop, sudo, what is
//!    already installed and paired. RelayDesk runs on Linux amd64 and Windows x64 only; macOS
//!    and ARM are refused with that reason. A machine with no desktop gets nothing installed:
//!    the answer says so and offers to register it in `hosts` for shell control.
//! 2. **Plan**, asked once per install (`relaydesk_install`, in auto mode too, never
//!    remembered): what goes where, how it starts, and what is asked separately.
//! 3. **Download** the pinned release file and check it against the release's `SHA256SUMS`
//!    here; send it; check it again there before it is run.
//! 4. **Install**: the Debian package with apt (root: asked every time) when sudo needs no
//!    password, else the portable binary in the user's own folder. Replacing an installed
//!    RelayDesk, an autostart entry or a shortcut is asked every time.
//! 5. **Pair** with a one-time code from the gateway's admin API, handed to `relaydesk pair` on
//!    stdin, never on a command line. A machine already paired keeps its pairing.
//! 6. **Autostart** at login, and **start** now when the user has a desktop open (untested on
//!    real machines: see the report).
//! 7. **Register** with C-lite: an agent token for the PC, `.env` and `config.yaml` (C-lite's
//!    own settings: asked every time, auto mode too). A token C-lite already holds is replaced
//!    by one that reaches the old PCs and the new one, and the old one is revoked.
//!
//! What only a person at the PC can do stays theirs: the connector starts paused (Resume is
//! pressed there), and on GNOME Wayland the screen-sharing dialog is clicked there.

pub mod admin;
pub mod probe;
pub mod release;
pub mod target;

#[cfg(test)]
mod tests;

use clite_core::{Config, Paths, PermissionMode, ToolContext};
use clite_tools::environments::client::quote;
use clite_tools::environments::windows::{join as win_join, ps_quote};
use clite_tools::gate::{DangerMatch, PLAN_REFUSAL, check_tool_action};
use serde_json::{Value, json};

use crate::config::RelayDeskConfig;
use admin::AdminClient;
use probe::{Desktop, Facts, Os};
use release::{Asset, Checked, Fetch};
use target::{Ran, Target};

pub const TOOL_NAME: &str = "relaydesk_install";
/// The plan of one install: asked every time, never remembered, auto mode too.
pub const INSTALL_KEY: &str = "relaydesk_install";
/// Replacing what is there: an installed RelayDesk, its autostart entry or shortcut.
pub const OVERWRITE_KEY: &str = "relaydesk_install_overwrite";
/// apt as root.
pub const ROOT_KEY: &str = clite_tools::gate::REMOTE_ROOT_KEY;
/// C-lite's own settings and credentials (`.env`, `config.yaml`).
pub const SETTINGS_KEY: &str = clite_tools::gate::powershell::SELF_ACCESS_KEY;

/// The name C-lite's agent token gets on the gateway.
pub const AGENT_NAME: &str = "clite-rust";
/// Where C-lite keeps the id of its agent on the gateway (not a secret).
pub const AGENT_ID_KEY: &str = "relaydesk.agent_id";

const PROBE_SECONDS: u64 = 60;
const STEP_SECONDS: u64 = 300;
const LOCAL_PLATFORMS: &[&str] = &["cli", "tui", "desktop"];

/// How RelayDesk goes onto a Linux machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// The package when apt is there and sudo needs no password, else the portable binary.
    Auto,
    Deb,
    Portable,
}

impl Method {
    pub fn parse(text: &str) -> Result<Method, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Method::Auto),
            "deb" => Ok(Method::Deb),
            "portable" => Ok(Method::Portable),
            other => Err(format!("method '{other}': use auto, deb or portable")),
        }
    }
}

/// What to install where.
#[derive(Debug, Clone)]
pub struct Request {
    /// `local`, or a name: of the `hosts` inventory, or of the machine `adhoc` describes.
    pub host: String,
    /// A machine not in the inventory, described like an inventory entry (`address`, `user`,
    /// `port`, `key`, `transport`, `os`, ...). Never a password.
    pub adhoc: Option<Value>,
    pub method: Method,
    /// Start the connector now when the user has a desktop open.
    pub start: bool,
    /// When the machine has no desktop: add it to `hosts` (asked: C-lite's own settings).
    pub register_host: bool,
}

impl Request {
    pub fn is_local(&self) -> bool {
        let h = self.host.trim();
        h.is_empty() || h.eq_ignore_ascii_case("local") || h.eq_ignore_ascii_case("localhost")
    }
}

/// What happened, step by step.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// RelayDesk is installed and paired there (it may still wait for a person at the PC).
    pub installed: bool,
    /// The device id on the gateway.
    pub device: Option<String>,
    pub lines: Vec<String>,
}

impl Outcome {
    fn say(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// Everything the install talks to; built by [`install`], replaced by stand-ins in tests.
pub struct Deps {
    pub target: Box<dyn Target>,
    pub fetch: Box<dyn Fetch>,
    pub release: String,
    pub admin: AdminClient,
}

/// Refusals before anything is touched: modes and places where nobody can be asked.
pub fn refused_up_front(ctx: &ToolContext, cfg_allow_remote: bool) -> Option<String> {
    if ctx.mode == PermissionMode::Plan {
        return Some(PLAN_REFUSAL.to_string());
    }
    if ctx.unattended() {
        return Some(
            "Refused: installing RelayDesk needs the user's approval and this run has no one at the keyboard. \
             Tell the user what to install where."
                .into(),
        );
    }
    if !LOCAL_PLATFORMS.contains(&ctx.platform.as_str()) && !cfg_allow_remote {
        return Some(format!(
            "Refused: a session from {} may not install RelayDesk on a PC. Run `clite-rust relaydesk install` \
             in a terminal, or the owner allows it with relaydesk.allow_remote: true.",
            ctx.platform
        ));
    }
    None
}

/// The inventory entry the request names, or the ad-hoc machine it describes.
pub fn host_of(request: &Request, config: &Config) -> Result<clite_tools::environments::Host, String> {
    let name = request.host.trim();
    if let Some(adhoc) = &request.adhoc {
        let mut entry = adhoc.clone();
        if let Some(map) = entry.as_object_mut() {
            map.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
        }
        let yaml = serde_yaml::to_string(&json!({"hosts": {name: entry}})).map_err(|e| e.to_string())?;
        let config = Config::from_yaml(&yaml).map_err(|e| e.to_string())?;
        let host = clite_tools::environments::hosts::find(&config, name)
            .ok_or_else(|| format!("{name}: an address is needed (and a name of letters, digits, . _ -)"))?;
        if !host.problem.is_empty() {
            return Err(host.problem);
        }
        return Ok(host);
    }
    let Some(host) = clite_tools::environments::hosts::find(config, name) else {
        let known = clite_tools::environments::hosts::names(config);
        return Err(format!(
            "unknown host {name:?} (known: {}). Name a machine of hosts:, use local, or give its address",
            if known.is_empty() { "none".into() } else { known.join(", ") }
        ));
    };
    if !host.problem.is_empty() {
        return Err(host.problem);
    }
    Ok(host)
}

/// Run an install for a tool call or the CLI: open the target and the release, then
/// [`run`]. The connection is closed at the end.
pub async fn install(request: Request, ctx: &ToolContext) -> Outcome {
    let mut outcome = Outcome::default();
    let cfg = match RelayDeskConfig::from_config(&ctx.config) {
        Ok(cfg) => cfg,
        Err(e) => {
            outcome.say(format!(
                "Nothing was installed: {e}. RelayDesk's gateway comes first; set relaydesk.gateway."
            ));
            return outcome;
        }
    };
    if let Some(refusal) = refused_up_front(ctx, cfg.allow_remote) {
        outcome.say(refusal);
        return outcome;
    }
    let admin = match AdminClient::from_config(&ctx.paths, &ctx.config, &cfg) {
        Ok(admin) => admin,
        Err(e) => {
            outcome.say(e);
            return outcome;
        }
    };
    let (release, fetch) = match release::from_config(&ctx.config) {
        Ok(r) => r,
        Err(e) => {
            outcome.say(format!("Nothing was installed: {e}"));
            return outcome;
        }
    };
    let target: Box<dyn Target> = if request.is_local() {
        Box::new(target::LocalTarget::new(ctx.cancel.clone()))
    } else {
        let host = match host_of(&request, &ctx.config) {
            Ok(host) => host,
            Err(e) => {
                outcome.say(format!("Nothing was installed: {e}"));
                return outcome;
            }
        };
        let (config, home) = (ctx.config.clone(), ctx.paths.home.clone());
        let connected =
            tokio::task::spawn_blocking(move || clite_tools::environments::connect(&host, &config, &home))
                .await;
        match connected {
            Ok(Ok(remote)) => {
                Box::new(target::RemoteTarget::new(request.host.trim(), remote, ctx.cancel.clone()))
            }
            Ok(Err(e)) => {
                outcome.say(format!(
                    "Nothing was installed: could not reach {}: {}",
                    request.host,
                    redact(&e)
                ));
                return outcome;
            }
            Err(e) => {
                outcome.say(format!("Nothing was installed: {e}"));
                return outcome;
            }
        }
    };
    let deps = Deps { target, fetch, release, admin };
    let outcome = run(&request, &cfg, &deps, ctx).await;
    deps.target.close();
    outcome
}

fn redact(text: &str) -> String {
    clite_tools::gate::redact(text)
}

fn danger(key: &str, description: String) -> DangerMatch {
    DangerMatch { key: key.to_string(), description }
}

/// Ask the user about one step, every time, auto mode too. `Err` carries the refusal.
async fn ask(ctx: &ToolContext, key: &str, action: String, description: String) -> Result<(), String> {
    let decision = check_tool_action(&action, TOOL_NAME, vec![danger(key, description)], true, ctx).await;
    if decision.approved { Ok(()) } else { Err(decision.reason) }
}

/// Whether `url`'s host is loopback (`localhost`, `127.x`, `::1`): another PC cannot reach it.
fn loopback_gateway(gateway: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(gateway) else { return false };
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The whole install against `deps`.
pub async fn run(request: &Request, cfg: &RelayDeskConfig, deps: &Deps, ctx: &ToolContext) -> Outcome {
    let mut outcome = Outcome::default();
    match steps(request, cfg, deps, ctx, &mut outcome).await {
        Ok(()) => {}
        Err(why) => outcome.say(why),
    }
    outcome
}

async fn steps(
    request: &Request,
    cfg: &RelayDeskConfig,
    deps: &Deps,
    ctx: &ToolContext,
    out: &mut Outcome,
) -> Result<(), String> {
    let target = deps.target.as_ref();
    let label = target.label();
    if !target.is_local() && loopback_gateway(&cfg.gateway) {
        return Err(format!(
            "Nothing was installed: relaydesk.gateway is {}, a loopback address {label} cannot reach. Set it to an \
             address that PC reaches too (over WireGuard or Tailscale).",
            cfg.gateway
        ));
    }

    // 1. Look.
    let probe = if target.is_windows() { probe::WINDOWS_PROBE } else { probe::POSIX_PROBE };
    let ran = target.run(probe, None, PROBE_SECONDS).await;
    if !ran.ok() && !ran.output.contains("os=") {
        return Err(format!("Nothing was installed: could not look at {label}: {}", ran.output.trim()));
    }
    let facts = probe::parse(&ran.output);
    let platform = describe(&facts);
    match facts.os {
        Os::MacOs => {
            return Err(format!(
                "Nothing was installed: {label} runs macOS. RelayDesk has no connector for macOS yet (only Linux \
                 amd64 and Windows x64). C-lite's own `computer` tool works on the machine C-lite runs on."
            ));
        }
        Os::Other => {
            return Err(format!(
                "Nothing was installed: {label} is neither Linux nor Windows, and RelayDesk runs only on Linux \
                 amd64 and Windows x64."
            ));
        }
        Os::Linux | Os::Windows if !facts.is_amd64() => {
            return Err(format!(
                "Nothing was installed: {label} is {} on {}. RelayDesk ships only for amd64 (x86-64) so far; \
                 ARM and 32-bit PCs are not supported.",
                platform, facts.arch
            ));
        }
        _ => {}
    }
    if facts.desktop == Desktop::Headless {
        return headless(request, &label, &platform, ctx, out).await;
    }

    // 2. Plan.
    let windows = facts.os == Os::Windows;
    let asset = choose_asset(request.method, &facts, &label)?;
    let dest = destination(&facts, asset);
    let start_now = request.start && matches!(facts.desktop, Desktop::Open { .. });
    let plan = plan_text(&deps.release, &label, &platform, asset, &dest, &facts, cfg, start_now);
    ask(ctx, INSTALL_KEY, plan, format!("installs RelayDesk on {label} and pairs it with the gateway"))
        .await?;

    // 3. Download and check, here.
    let checked = release::fetch_checked(deps.fetch.as_ref(), asset)
        .await
        .map_err(|e| format!("Nothing was installed: {e}"))?;
    out.say(format!("Downloaded {} from {} and it matches SHA256SUMS.", checked.name, deps.fetch.describe()));

    // 4. Install.
    let same_binary =
        !facts.binary.is_empty() && facts.binary_sha256 == checked.sha256 && asset != Asset::Deb;
    if same_binary {
        out.say(format!(
            "{} is already this RelayDesk ({}); left as it is.",
            facts.binary,
            short(&checked.sha256)
        ));
    } else {
        install_file(target, &facts, asset, &checked, &dest, ctx, out).await?;
    }
    let binary = if asset == Asset::Deb { "/usr/bin/relaydesk".to_string() } else { dest.clone() };

    // 5. Pair.
    let device = match facts.paired_id.clone() {
        Some(id) if id != "?" => {
            out.say(format!("{label} was already paired (device {id}); the pairing is kept."));
            id
        }
        Some(_) => {
            return Err(format!(
                "{label} has a RelayDesk pairing whose device id could not be read, so it was not paired again. \
                 Remove it at the PC (or pair it from the RelayDesk window), then run the install again."
            ));
        }
        None => pair(target, &deps.admin, cfg, &facts, &binary, &label, windows).await?,
    };
    out.device = Some(device.clone());
    out.installed = true;
    out.say(format!("Paired {label} with the gateway as device {device}."));

    // 6. Autostart and start.
    autostart(target, &facts, &binary, ctx, out).await?;
    if start_now {
        start(target, &facts, &binary, out).await;
    } else if request.start {
        out.say(format!(
            "Nobody is logged in at {label}'s desktop now; the connector starts at the next login."
        ));
    }

    // 7. Register with C-lite.
    register(&deps.admin, &device, &label, cfg, ctx, out).await?;

    // What only a person at the PC can do.
    out.say(format!(
        "The connector starts paused: someone at {label} presses Resume in the RelayDesk window before C-lite can \
         see or drive it."
    ));
    if let Desktop::Open { kind, gnome: true } = &facts.desktop
        && kind == "wayland"
    {
        out.say(
            "GNOME on Wayland: the screen-sharing dialog appears at that PC the first time and has to be \
             approved there, by a person.",
        );
    }
    if windows {
        out.say(
            "RelayDesk's Windows build is an unsigned portable EXE; Windows may show a SmartScreen warning at \
             that PC the first time.",
        );
    }
    out.say("The first takeover of the PC is still asked once, as with every relaydesk takeover.");
    Ok(())
}

fn short(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// `Ubuntu, GNOME on Wayland` and the like.
fn describe(facts: &Facts) -> String {
    let os = match facts.os {
        Os::Linux if !facts.distro.is_empty() => format!("Linux ({})", facts.distro),
        Os::Linux => "Linux".into(),
        Os::Windows if !facts.caption.is_empty() => facts.caption.clone(),
        Os::Windows => "Windows".into(),
        Os::MacOs => "macOS".into(),
        Os::Other => "an unknown OS".into(),
    };
    let desktop = match &facts.desktop {
        Desktop::Open { kind, gnome } if kind == "windows" => {
            let _ = gnome;
            "desktop open".to_string()
        }
        Desktop::Open { kind, gnome: true } => {
            format!("GNOME on {}", if kind == "x11" { "X11" } else { "Wayland" })
        }
        Desktop::Open { kind, .. } => format!("desktop on {}", if kind == "x11" { "X11" } else { "Wayland" }),
        Desktop::NotLoggedIn => "desktop, nobody logged in".into(),
        Desktop::Headless => "no desktop".into(),
    };
    format!("{os}, {desktop}")
}

fn choose_asset(method: Method, facts: &Facts, label: &str) -> Result<Asset, String> {
    if facts.os == Os::Windows {
        return Ok(Asset::WindowsExe);
    }
    let deb_possible = facts.apt && facts.sudo_without_password;
    match method {
        Method::Portable => Ok(Asset::LinuxBinary),
        Method::Auto if deb_possible => Ok(Asset::Deb),
        Method::Auto => Ok(Asset::LinuxBinary),
        Method::Deb if !facts.apt => Err(format!(
            "Nothing was installed: {label} has no apt, so the Debian package cannot go there. Use method portable."
        )),
        Method::Deb if !facts.sudo_without_password => Err(format!(
            "Nothing was installed: sudo on {label} asks for a password, and C-lite does not type sudo passwords. \
             Use method portable (no root needed), or install the package at the PC."
        )),
        Method::Deb => Ok(Asset::Deb),
    }
}

/// Where the program ends up.
fn destination(facts: &Facts, asset: Asset) -> String {
    match asset {
        Asset::Deb => "/usr/bin/relaydesk".into(),
        Asset::LinuxBinary => format!("{}/.local/bin/relaydesk", facts.home.trim_end_matches('/')),
        Asset::WindowsExe => win_join(&win_join(&facts.local_app_data, "RelayDesk"), "relaydesk.exe"),
    }
}

/// Where the checked file waits on the PC until it is checked again and put in place.
fn staging(facts: &Facts, checked: &Checked) -> String {
    if facts.os == Os::Windows {
        win_join(&win_join(&facts.local_app_data, "RelayDesk"), "relaydesk.exe.clite-new")
    } else {
        format!("{}/.cache/clite-relaydesk/{}", facts.home.trim_end_matches('/'), checked.name)
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_text(
    release: &str,
    label: &str,
    platform: &str,
    asset: Asset,
    dest: &str,
    facts: &Facts,
    cfg: &RelayDeskConfig,
    start_now: bool,
) -> String {
    let how = match asset {
        Asset::Deb => "the Debian package, with apt as root (asked separately)".to_string(),
        Asset::LinuxBinary => format!("the portable binary at {dest}, no root"),
        Asset::WindowsExe => format!("the portable EXE at {dest}, no administrator"),
    };
    let pairing = match &facts.paired_id {
        Some(id) => format!("keep its pairing ({id})"),
        None => format!("pair it with the gateway {}", cfg.gateway),
    };
    let start = if start_now { "start it now and at every login" } else { "start it at login" };
    format!(
        "Install RelayDesk {release} on {label} ({platform}): {how}, checked against SHA256SUMS here and there; \
         {pairing}; {start}; then give C-lite a token for it (C-lite's settings: asked separately)."
    )
}

async fn checked_run(
    target: &dyn Target,
    script: &str,
    input: Option<&str>,
    what: &str,
) -> Result<Ran, String> {
    let ran = target.run(script, input, STEP_SECONDS).await;
    if ran.ok() {
        Ok(ran)
    } else {
        Err(format!("{what} failed on {}: {}", target.label(), ran.output.trim()))
    }
}

/// Send the checked file, check it there, and put it in place.
async fn install_file(
    target: &dyn Target,
    facts: &Facts,
    asset: Asset,
    checked: &Checked,
    dest: &str,
    ctx: &ToolContext,
    out: &mut Outcome,
) -> Result<(), String> {
    let label = target.label();
    let windows = facts.os == Os::Windows;
    // Replacing a RelayDesk that is there is asked first, before anything is sent.
    if !facts.binary.is_empty() {
        ask(
            ctx,
            OVERWRITE_KEY,
            format!("Replace the RelayDesk at {} on {label} with {}", facts.binary, checked.name),
            format!("replaces the RelayDesk installed on {label}"),
        )
        .await?;
    }
    let staged = staging(facts, checked);
    target
        .upload(&staged, checked.bytes.clone())
        .await
        .map_err(|e| format!("Nothing was installed: sending {} to {label} failed: {e}", checked.name))?;
    let verify =
        if windows { win_verify(&staged, &checked.sha256) } else { posix_verify(&staged, &checked.sha256) };
    checked_run(target, &verify, None, "checking the file").await.map_err(|e| {
        format!("Nothing was installed: {e} (the copy there did not match SHA256SUMS and was removed)")
    })?;
    out.say(format!("Sent {} to {label} and it matches there too.", checked.name));
    match asset {
        Asset::Deb => {
            let step = posix_install_deb(&staged);
            ask(
                ctx,
                ROOT_KEY,
                format!("sudo apt-get install -y {staged}   (on {label})"),
                format!("installs the RelayDesk package on {label} as root"),
            )
            .await?;
            checked_run(target, &step, None, "installing the package").await?;
            out.say(format!("Installed the RelayDesk package on {label} (/usr/bin/relaydesk)."));
        }
        Asset::LinuxBinary => {
            checked_run(target, &posix_install_portable(&staged, dest), None, "putting RelayDesk in place")
                .await?;
            out.say(format!("Installed RelayDesk on {label} at {dest} (no root)."));
        }
        Asset::WindowsExe => {
            checked_run(target, &win_install(&staged, dest), None, "putting RelayDesk in place").await?;
            out.say(format!("Installed RelayDesk on {label} at {dest} (no administrator)."));
        }
    }
    Ok(())
}

async fn pair(
    target: &dyn Target,
    admin: &AdminClient,
    cfg: &RelayDeskConfig,
    facts: &Facts,
    binary: &str,
    label: &str,
    windows: bool,
) -> Result<String, String> {
    let name = if target.is_local() && !facts.hostname.is_empty() {
        facts.hostname.clone()
    } else {
        label.to_string()
    };
    let code = admin.pairing_code(&name).await.map_err(|e| format!("Installed but not paired: {e}"))?;
    let wireguard = cfg.gateway.starts_with("http://");
    let script = if windows {
        win_pair(binary, &cfg.gateway, &name, wireguard)
    } else {
        posix_pair(binary, &cfg.gateway, &name, wireguard)
    };
    let ran = checked_run(target, &script, Some(&code), "pairing")
        .await
        .map_err(|e| format!("Installed but not paired: {e}"))?;
    paired_device(&ran.output).ok_or_else(|| {
        format!("Installed but not paired: relaydesk pair gave no device id: {}", ran.output.trim())
    })
}

/// `Paired device: <id>` in `relaydesk pair`'s output.
pub fn paired_device(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Paired device:")?;
        let id = rest.split_whitespace().next()?.to_string();
        (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .then_some(id)
    })
}

/// The `.desktop` file that starts the connector at login (as RelayDesk's own
/// `autostart-linux.sh` writes it, pointing at the binary C-lite installed).
pub fn desktop_entry(binary: &str) -> String {
    let exec = if binary.contains(' ') { format!("\"{binary}\"") } else { binary.to_string() };
    format!(
        "[Desktop Entry]\nType=Application\nName=RelayDesk Connector\nComment=Connect this paired desktop to your \
         agent gateway\nExec={exec} connector --autostart\nTryExec={binary}\nIcon=relaydesk\nTerminal=true\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

async fn autostart(
    target: &dyn Target,
    facts: &Facts,
    binary: &str,
    ctx: &ToolContext,
    out: &mut Outcome,
) -> Result<(), String> {
    let label = target.label();
    if facts.autostart {
        ask(
            ctx,
            OVERWRITE_KEY,
            format!("Replace RelayDesk's login entry on {label} so it starts {binary}"),
            format!("replaces the RelayDesk autostart entry on {label}"),
        )
        .await?;
    }
    if facts.os == Os::Windows {
        checked_run(target, &win_autostart(binary), None, "adding the Startup shortcut").await?;
        out.say(format!("Added a Startup shortcut on {label}: the connector starts at login."));
    } else {
        let path = format!("{}/autostart/relaydesk.desktop", facts.config_dir.trim_end_matches('/'));
        target
            .upload(&path, desktop_entry(binary).into_bytes())
            .await
            .map_err(|e| format!("adding the login entry failed on {label}: {e}"))?;
        out.say(format!("Added a login entry on {label} ({path}): the connector starts at login."));
    }
    Ok(())
}

/// Start the connector in the user's open desktop session. Not fatal: at worst it starts at
/// the next login.
async fn start(target: &dyn Target, facts: &Facts, binary: &str, out: &mut Outcome) {
    let label = target.label();
    if facts.running {
        out.say(format!("A RelayDesk connector already runs on {label}; it was not started again."));
        return;
    }
    let script = if facts.os == Os::Windows { win_start(binary) } else { posix_start(binary) };
    let ran = target.run(&script, None, STEP_SECONDS).await;
    let said = ran.output.lines().map(str::trim).find(|l| matches!(*l, "started" | "already" | "no-display"));
    match (ran.ok(), said) {
        (true, Some("started")) => out.say(format!("Started the connector in the desktop session on {label}.")),
        (true, Some("already")) => out.say(format!("A RelayDesk connector already runs on {label}.")),
        (true, Some("no-display")) => out.say(format!(
            "Could not reach {label}'s desktop session from here (its user manager has no display); the \
             connector starts at the next login, or open RelayDesk there now."
        )),
        _ => out.say(format!(
            "Could not start the connector on {label} now ({}); it starts at the next login, or open RelayDesk \
             there now.",
            ran.output.trim().lines().last().unwrap_or("no answer")
        )),
    }
}

/// The tools C-lite's token may use: `relaydesk.install.tools`, else every known one but
/// `system_exec_root` (root stays off unless the owner names it).
fn agent_tools(config: &Config) -> Result<Vec<String>, String> {
    let wanted = config.get_list("relaydesk.install.tools");
    if wanted.is_empty() {
        return Ok(crate::catalog::KNOWN
            .iter()
            .map(|k| k.remote.to_string())
            .filter(|n| n != "system_exec_root")
            .collect());
    }
    for name in &wanted {
        if name != "*" && crate::catalog::known(name).is_none() {
            return Err(format!("relaydesk.install.tools names {name:?}, which is not a RelayDesk tool"));
        }
    }
    Ok(wanted)
}

/// Give C-lite a token that reaches `device`, and the config to use it.
async fn register(
    admin: &AdminClient,
    device: &str,
    label: &str,
    cfg: &RelayDeskConfig,
    ctx: &ToolContext,
    out: &mut Outcome,
) -> Result<(), String> {
    let has_token = ctx.paths.secret(&cfg.token_env).is_some_and(|t| !t.trim().is_empty());
    let old_id = ctx.config.get_str(AGENT_ID_KEY).trim().to_string();
    let old = if has_token && !old_id.is_empty() {
        admin.agent(&old_id).await.map_err(|e| format!("{label} is installed and paired, but {e}"))?
    } else {
        None
    };
    let old = old.filter(|a| !a.revoked);
    if let Some(agent) = &old
        && agent.devices.iter().any(|d| d == "*" || d == device)
    {
        out.say(format!(
            "C-lite's RelayDesk token already reaches {label}; nothing to change in C-lite's settings."
        ));
        ensure_toolset(ctx, out, false).await?;
        return Ok(());
    }
    if has_token && old.is_none() {
        out.say(format!(
            "{} holds a token C-lite did not make (no relaydesk.agent_id); it is replaced by one for the PCs \
             C-lite installed. A token made in the dashboard can be revoked there.",
            cfg.token_env
        ));
    }
    let mut devices: Vec<String> = old.as_ref().map(|a| a.devices.clone()).unwrap_or_default();
    devices.push(device.to_string());
    let tools = match old.as_ref().and_then(|a| a.tools.clone()) {
        Some(tools) => tools,
        None => agent_tools(&ctx.config)?,
    };
    let replacing = old.as_ref().map(|a| format!("; revokes the old token ({})", a.id)).unwrap_or_default();
    ask(
        ctx,
        SETTINGS_KEY,
        format!(
            "Store a RelayDesk agent token for {} in C-lite's .env ({}) and add relaydesk to config.yaml{replacing}",
            devices.join(", "),
            cfg.token_env
        ),
        "changes C-lite's own settings and credentials".into(),
    )
    .await
    .map_err(|e| format!("{label} is installed and paired, but C-lite was not registered: {e}"))?;
    let (id, token) = admin
        .create_agent(AGENT_NAME, &devices, &tools)
        .await
        .map_err(|e| format!("{label} is installed and paired, but {e}"))?;
    save_secret(&ctx.paths, &cfg.token_env, &token)
        .map_err(|e| format!("{label} is installed and paired, but the token could not be saved: {e}"))?;
    save_settings(&ctx.paths, &ctx.config, Some(&id))
        .map_err(|e| format!("{label} is installed and paired, but config.yaml could not be changed: {e}"))?;
    if let Some(agent) = old {
        match admin.revoke_agent(&agent.id).await {
            Ok(()) => out.say(format!("Revoked C-lite's previous RelayDesk token ({}).", agent.id)),
            Err(e) => out.say(format!(
                "Could not revoke C-lite's previous token ({}): {e}. Revoke it in the dashboard.",
                agent.id
            )),
        }
    }
    // The open connection carries the old token.
    crate::gateway::close().await;
    let preset = if tools.iter().any(|t| t == "system_exec_root" || t == "*") {
        "including root commands"
    } else {
        "without root commands (relaydesk.install.tools adds them)"
    };
    out.say(format!(
        "C-lite has a RelayDesk token for {} ({preset}), in .env as {}; relaydesk is in toolsets. The relaydesk \
         tools appear in the next session (/new).",
        devices.join(", "),
        cfg.token_env
    ));
    Ok(())
}

/// `relaydesk` in `toolsets` when it is not, asked like any change to C-lite's settings.
async fn ensure_toolset(ctx: &ToolContext, out: &mut Outcome, asked: bool) -> Result<(), String> {
    if ctx.config.get_list("toolsets").iter().any(|t| t == crate::TOOLSET) {
        return Ok(());
    }
    if !asked {
        ask(
            ctx,
            SETTINGS_KEY,
            "Add relaydesk to toolsets in C-lite's config.yaml".into(),
            "changes C-lite's own settings".into(),
        )
        .await?;
    }
    save_settings(&ctx.paths, &ctx.config, None)
        .map_err(|e| format!("config.yaml could not be changed: {e}"))?;
    out.say("Added relaydesk to toolsets; the tools appear in the next session (/new).");
    Ok(())
}

/// `toolsets` gains `relaydesk` (the effective list, so the defaults are kept), and
/// `relaydesk.agent_id` is set when given.
pub fn save_settings(paths: &Paths, config: &Config, agent_id: Option<&str>) -> anyhow::Result<()> {
    let mut toolsets = config.get_list("toolsets");
    if !toolsets.iter().any(|t| t == crate::TOOLSET) {
        toolsets.push(crate::TOOLSET.to_string());
    }
    clite_core::config::edit_user_settings(&paths.config_file(), |root| {
        let list =
            serde_yaml::Value::Sequence(toolsets.iter().cloned().map(serde_yaml::Value::String).collect());
        clite_core::config::set_value(root, "toolsets", list);
        if let Some(id) = agent_id {
            clite_core::config::set_value(root, AGENT_ID_KEY, serde_yaml::Value::String(id.to_string()));
        }
    })
}

/// `name=value` in C-lite's `.env` (mode 0600), replacing an earlier value, under its lock.
pub fn save_secret(paths: &Paths, name: &str, value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{name:?} is not a variable name"
    );
    anyhow::ensure!(
        !value.contains(['\n', '\r', '\0', ' ', '"', '\'', '#']),
        "the token is not one plain word"
    );
    let file = paths.env_file();
    let _lock = clite_core::FileLock::acquire(&paths.home.join(".env.lock"))?;
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => anyhow::bail!("{}: {e}", file.display()),
    };
    let key = |line: &str| -> Option<String> {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.starts_with('#') {
            return None;
        }
        line.split_once('=').map(|(k, _)| k.trim().to_string())
    };
    let mut lines: Vec<String> =
        text.lines().filter(|l| key(l).as_deref() != Some(name)).map(str::to_string).collect();
    lines.push(format!("{name}={value}"));
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    clite_core::io::atomic_write_private(&file, text.as_bytes())?;
    Ok(())
}

/// A machine with no desktop: nothing installed; shell control is offered instead.
async fn headless(
    request: &Request,
    label: &str,
    platform: &str,
    ctx: &ToolContext,
    out: &mut Outcome,
) -> Result<(), String> {
    out.say(format!(
        "Nothing was installed: {label} has no desktop ({platform}), so RelayDesk has no screen to show or \
         drive there. A machine like this is controlled through its shell instead."
    ));
    if request.is_local() {
        out.say("This is the machine C-lite runs on: the terminal and file tools already work here.");
        return Ok(());
    }
    let Some(adhoc) = &request.adhoc else {
        out.say(format!(
            "{label} is already in hosts: the terminal and file tools reach it with host: {label}."
        ));
        return Ok(());
    };
    // The inventory entry is named as the request names the machine.
    let name = request.host.trim().to_string();
    let entry = host_entry(adhoc);
    let yaml = serde_yaml::to_string(&json!({"hosts": {&name: entry.clone()}})).unwrap_or_default();
    if !request.register_host {
        out.say(format!(
            "To control it from C-lite, add it to hosts (run the install again with register_host, or add this \
             to config.yaml yourself):\n{yaml}"
        ));
        return Ok(());
    }
    ask(
        ctx,
        SETTINGS_KEY,
        format!("Add {name} to hosts in C-lite's config.yaml:\n{yaml}"),
        "changes C-lite's own settings".into(),
    )
    .await?;
    clite_core::config::edit_user_settings(&ctx.paths.config_file(), |root| {
        let value: serde_yaml::Value = serde_yaml::to_value(&entry).unwrap_or(serde_yaml::Value::Null);
        clite_core::config::set_value(root, &format!("hosts.{name}"), value);
    })
    .map_err(|e| format!("config.yaml could not be changed: {e}"))?;
    out.say(format!(
        "Added {name} to hosts: the terminal and file tools reach it with host: {name} from the next session."
    ));
    Ok(())
}

/// The inventory entry for an ad-hoc machine: only the keys an entry has, never a secret.
fn host_entry(adhoc: &Value) -> Value {
    const KEYS: &[&str] = &[
        "address",
        "user",
        "port",
        "key",
        "known_hosts",
        "cwd",
        "role",
        "notes",
        "transport",
        "os",
        "shell",
        "scheme",
        "auth",
        "ca_cert",
        "cert_sha256",
        "password_source",
        "password_env",
    ];
    let mut entry = serde_json::Map::new();
    for key in KEYS {
        if let Some(v) = adhoc.get(*key).filter(|v| !v.is_null() && v.as_str() != Some("")) {
            entry.insert((*key).into(), v.clone());
        }
    }
    Value::Object(entry)
}

// ── the scripts ──────────────────────────────────────────────────────────────────────────
//
// Each starts with `# clite-relaydesk:<step>`. POSIX scripts run in `sh`; Windows ones are
// PowerShell, end with `$global:CliteExit` set, and stop on the first error.

const PS_STOP: &str = "$ErrorActionPreference='Stop'";

fn posix_verify(path: &str, sha: &str) -> String {
    let q = quote(path);
    format!(
        "# clite-relaydesk:verify\n\
         got=$( (sha256sum {q} 2>/dev/null || shasum -a 256 {q} 2>/dev/null) | cut -c1-64)\n\
         if [ \"$got\" = '{sha}' ]; then echo verified; else rm -f {q}; echo \"checksum mismatch: $got\" >&2; exit 1; fi"
    )
}

fn posix_install_deb(path: &str) -> String {
    let q = quote(path);
    format!(
        "# clite-relaydesk:install-deb\n\
         sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y {q} && rm -f {q} && echo installed"
    )
}

fn posix_install_portable(staged: &str, dest: &str) -> String {
    let (s, d) = (quote(staged), quote(dest));
    let dir = quote(dest.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("."));
    format!(
        "# clite-relaydesk:install-portable\n\
         mkdir -p {dir} && chmod 0755 {s} && mv -f {s} {d} && echo installed"
    )
}

fn posix_pair(binary: &str, gateway: &str, name: &str, wireguard: bool) -> String {
    let flag = if wireguard { " --wireguard-http" } else { "" };
    format!(
        "# clite-relaydesk:pair\n\
         IFS= read -r RELAYDESK_PAIR_CODE || exit 2\n\
         export RELAYDESK_PAIR_CODE\n\
         {} pair --gateway {}{flag} --name {}",
        quote(binary),
        quote(gateway),
        quote(name)
    )
}

fn posix_start(binary: &str) -> String {
    format!(
        "# clite-relaydesk:start\n\
         if pgrep -u \"$(id -u)\" -f 'relaydesk connector' >/dev/null 2>&1; then echo already; exit 0; fi\n\
         envs=$(systemctl --user show-environment 2>/dev/null)\n\
         case \"$envs\" in *DISPLAY=*) ;; *) echo no-display; exit 0;; esac\n\
         systemd-run --user --collect --quiet --unit=\"relaydesk-connector-$$\" {} connector --autostart && echo started",
        quote(binary)
    )
}

fn win_verify(path: &str, sha: &str) -> String {
    let q = ps_quote(path);
    format!(
        "# clite-relaydesk:verify\n{PS_STOP}\n\
         $h=(Get-FileHash -Algorithm SHA256 -LiteralPath {q}).Hash.ToLower()\n\
         if($h -eq '{sha}'){{'verified'}}else{{Remove-Item -LiteralPath {q} -Force -ErrorAction SilentlyContinue;\
         [Console]::Error.WriteLine(\"checksum mismatch: $h\");$global:CliteExit=1}}"
    )
}

fn win_install(staged: &str, dest: &str) -> String {
    let (s, d) = (ps_quote(staged), ps_quote(dest));
    format!(
        "# clite-relaydesk:install-portable\n{PS_STOP}\n\
         New-Item -ItemType Directory -Force -Path (Split-Path -Parent {d}) | Out-Null\n\
         Move-Item -LiteralPath {s} -Destination {d} -Force\n'installed'"
    )
}

fn win_pair(exe: &str, gateway: &str, name: &str, wireguard: bool) -> String {
    let flag = if wireguard { " '--wireguard-http'" } else { "" };
    format!(
        "# clite-relaydesk:pair\n{PS_STOP}\n\
         $env:RELAYDESK_PAIR_CODE=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($global:CliteData)).Trim()\n\
         try{{$ErrorActionPreference='Continue';& {} 'pair' '--gateway' {}{flag} '--name' {} 2>&1 | ForEach-Object {{\"$_\"}};\
         $global:CliteExit=$LASTEXITCODE}}finally{{Remove-Item Env:RELAYDESK_PAIR_CODE -ErrorAction SilentlyContinue}}",
        ps_quote(exe),
        ps_quote(gateway),
        ps_quote(name)
    )
}

fn win_autostart(exe: &str) -> String {
    let e = ps_quote(exe);
    format!(
        "# clite-relaydesk:autostart\n{PS_STOP}\n\
         $link=Join-Path ([Environment]::GetFolderPath('Startup')) 'RelayDesk.lnk'\n\
         $s=(New-Object -ComObject WScript.Shell).CreateShortcut($link)\n\
         $s.TargetPath={e};$s.Arguments='connector --autostart';$s.WorkingDirectory=(Split-Path -Parent {e});$s.Save()\n\
         'autostart'"
    )
}

fn win_start(exe: &str) -> String {
    let e = ps_quote(exe);
    format!(
        "# clite-relaydesk:start\n{PS_STOP}\n\
         if(Get-Process -Name relaydesk -ErrorAction SilentlyContinue){{'already';return}}\n\
         $n='RelayDeskConnectorStart'\n\
         $a=New-ScheduledTaskAction -Execute {e} -Argument 'connector --autostart' -WorkingDirectory (Split-Path -Parent {e})\n\
         $p=New-ScheduledTaskPrincipal -UserId ([Security.Principal.WindowsIdentity]::GetCurrent().Name) -LogonType Interactive\n\
         Register-ScheduledTask -TaskName $n -Action $a -Principal $p -Force | Out-Null\n\
         try{{Start-ScheduledTask -TaskName $n;Start-Sleep -Seconds 2}}finally{{Unregister-ScheduledTask -TaskName $n -Confirm:$false}}\n\
         'started'"
    )
}

/// The tool's arguments as a [`Request`].
pub fn request_from_args(args: &Value) -> Result<Request, String> {
    let text = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let host = text("host");
    if host.is_empty() {
        return Err("host is required: a name from hosts, or local".into());
    }
    for secret in ["password", "pass", "secret", "token"] {
        if args.get(secret).is_some() {
            return Err(format!(
                "{secret} is not taken here: a credential never goes through the chat. Use an SSH key (key:), or \
                 for Windows store the password with `clite-rust hosts login {host}` or type it in \
                 `clite-rust relaydesk install {host}`"
            ));
        }
    }
    let adhoc = if text("address").is_empty() {
        None
    } else {
        let mut entry = serde_json::Map::new();
        for key in [
            "address",
            "user",
            "port",
            "key",
            "transport",
            "os",
            "scheme",
            "auth",
            "cert_sha256",
            "password_source",
        ] {
            if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
                let v = match v {
                    Value::Number(n) => Value::String(n.to_string()),
                    other => other.clone(),
                };
                entry.insert(key.into(), v);
            }
        }
        Some(Value::Object(entry))
    };
    Ok(Request {
        host,
        adhoc,
        method: Method::parse(&text("method"))?,
        start: args.get("start").and_then(Value::as_bool).unwrap_or(true),
        register_host: args.get("register_host").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The tool's JSON schema.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "host": {"type": "string", "description": "A machine of hosts, or local for the machine C-lite runs on. With address, the name for a machine not in hosts."},
            "address": {"type": "string", "description": "Only for a machine not in hosts: its address (Tailscale name, IP)."},
            "user": {"type": "string"},
            "port": {"type": "string"},
            "key": {"type": "string", "description": "Path of the SSH key on this machine (never the key itself)."},
            "transport": {"type": "string", "enum": ["ssh", "winrm"]},
            "os": {"type": "string", "enum": ["posix", "windows"]},
            "method": {"type": "string", "enum": ["auto", "deb", "portable"], "description": "Linux: auto (package with apt when sudo needs no password, else portable), deb or portable."},
            "start": {"type": "boolean", "description": "Start the connector now when the user is logged in there (default true)."},
            "register_host": {"type": "boolean", "description": "If it has no desktop: add it to hosts for shell control (asked)."}
        },
        "required": ["host"],
    })
}

pub const DESCRIPTION: &str = "Install RelayDesk on a PC so the relaydesk_* tools can see and drive it: this machine \
(host: local) or a machine of hosts (SSH for Linux, WinRM/OpenSSH for Windows). Looks at the machine first; RelayDesk \
runs on Linux amd64 and Windows x64 with a desktop only. Downloads the pinned release, checks it against SHA256SUMS, \
installs, pairs with the gateway, starts it at login, and gives C-lite a token for it. The user is asked about the \
plan, about root, about replacing anything, and about C-lite's own settings. Never pass a password: the user stores \
credentials outside the chat. A machine with no desktop gets nothing installed; offer register_host instead.";

/// The tool's entry point: arguments in, report out.
pub async fn call(args: Value, ctx: &ToolContext) -> String {
    let request = match request_from_args(&args) {
        Ok(r) => r,
        Err(e) => return clite_core::tool_error(e),
    };
    let outcome = install(request, ctx).await;
    let text = redact(&outcome.text());
    clite_core::tool_result(json!({
        "installed": outcome.installed,
        "device_id": outcome.device,
        "report": text,
    }))
}

/// The `relaydesk_install` tool.
pub struct InstallTool;

#[clite_core::async_trait]
impl clite_core::Tool for InstallTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }
    fn toolset(&self) -> &str {
        crate::TOOLSET
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        schema()
    }
    fn is_available(&self, config: &Config) -> bool {
        RelayDeskConfig::is_set(config)
    }
    fn read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        call(args, ctx).await
    }
}
