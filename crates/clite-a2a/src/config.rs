//! The `agents` section of config.yaml: who C-lite is to other agents, where it listens, which
//! agents it knows and what each may ask for. Everything is off until `agents.enabled: true`.
//!
//! ```yaml
//! agents:
//!   enabled: true
//!   self: {id: clite, name: C-lite, description: ...}
//!   listen:
//!     - {network: wireguard, address: 10.66.0.4, port: 9910, allow_sources: [10.66.0.0/24]}
//!     - {network: tailscale, address: auto, port: 9910}
//!   peers:
//!     hermes-riset:
//!       addresses: [http://10.66.0.2:9900, http://hermes-riset.tailnet.ts.net:9900]
//!       token_env: A2A_TOKEN_HERMES_RISET
//!       expect_source: 10.66.0.2
//!       policy: penuh
//!   policies:
//!     penuh: {toolsets: all, max_mode: normal, may_forward: true}
//! ```
//!
//! Tokens are never in the config: outgoing ones are read from `.env` (`token_env`), incoming
//! ones are created with `clite-rust agents token create <peer>` and kept as hashes.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use clite_core::{Config, PermissionMode};
use serde::Deserialize;
use serde_json::Value;

use crate::net::Cidr;

pub const DEFAULT_PORT: u16 = 9910;
pub const DEFAULT_MAX_HOPS: u32 = 4;
/// Tailscale's address ranges: CGNAT IPv4 and its IPv6 ULA prefix.
pub const TAILSCALE_SOURCES: [&str; 2] = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"];
pub const LOCAL_SOURCES: [&str; 2] = ["127.0.0.0/8", "::1/128"];

/// Which kind of network a listener sits on. Only changes the defaults and the extra checks:
/// the connector itself only ever sees IP addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    WireGuard,
    Tailscale,
    /// Loopback only: for `tailscale serve` or a reverse proxy in front of C-lite.
    Local,
    /// Any other private network (a LAN, another VPN).
    Other,
}

impl Network {
    pub fn parse(raw: &str) -> Result<Network, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "wireguard" | "wg" => Ok(Network::WireGuard),
            "tailscale" | "ts" => Ok(Network::Tailscale),
            "local" | "loopback" => Ok(Network::Local),
            "other" | "lan" => Ok(Network::Other),
            other => Err(format!("unknown network '{other}' (wireguard, tailscale, local, other)")),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Network::WireGuard => "wireguard",
            Network::Tailscale => "tailscale",
            Network::Local => "local",
            Network::Other => "other",
        }
    }
}

/// Where C-lite listens for other agents.
#[derive(Debug, Clone, PartialEq)]
pub struct Listen {
    pub network: Network,
    /// An IP address, or `auto` (Tailscale: read from `tailscale ip`).
    pub address: String,
    pub port: u16,
    pub allow_sources: Vec<Cidr>,
}

/// What another agent may ask for.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// `None`: every tool C-lite has in the terminal; `Some`: only these toolsets.
    pub toolsets: Option<Vec<String>>,
    /// The highest permission mode a task from this agent runs in. Never bypass.
    pub max_mode: PermissionMode,
    /// Whether a task from this agent may pass work on to yet another agent.
    pub may_forward: bool,
}

impl Policy {
    /// Bos's choice (2026-12-19): every tool, destructive actions asked to the operator.
    pub fn full() -> Policy {
        Policy { toolsets: None, max_mode: PermissionMode::Normal, may_forward: true }
    }
    /// A narrow one for an agent that is not trusted yet: read-only planning.
    pub fn guest() -> Policy {
        Policy {
            toolsets: Some(vec!["web".into(), "skills".into()]),
            max_mode: PermissionMode::Plan,
            may_forward: false,
        }
    }
}

/// Another agent C-lite knows.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    pub name: String,
    pub description: String,
    /// Base URLs, tried in order (WireGuard first, Tailscale as the fallback, for one).
    pub addresses: Vec<String>,
    /// The `.env` key holding the token this agent gave C-lite.
    pub token_env: String,
    /// When set, a request with this agent's token must come from this IP.
    pub expect_source: Option<IpAddr>,
    /// When set, a request arriving over Tailscale must come from this node (WhoIs).
    pub tailscale_node: Option<String>,
    pub policy: String,
    /// Reach this agent through another one (a hub such as Nexa) instead of directly.
    pub via: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub max_hops: u32,
    /// Tasks from one agent running at once.
    pub max_concurrent: usize,
    /// Requests from one agent per minute.
    pub rate_per_minute: u32,
    pub task_timeout: Duration,
    pub max_attachment_bytes: usize,
    /// How long `SendMessage` waits for a result before it answers with a working task.
    pub blocking_wait: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_hops: DEFAULT_MAX_HOPS,
            max_concurrent: 2,
            rate_per_minute: 30,
            task_timeout: Duration::from_secs(1800),
            max_attachment_bytes: 10 << 20,
            blocking_wait: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TailscaleSettings {
    /// The `tailscale` CLI to run (status, ip, whois).
    pub command: String,
    pub discovery: bool,
    /// The ACL tag agents carry; discovery only proposes nodes with it.
    pub tag: String,
    /// Check incoming Tailscale connections with WhoIs against `tailscale_node`.
    pub whois: bool,
}

impl Default for TailscaleSettings {
    fn default() -> Self {
        TailscaleSettings {
            command: "tailscale".into(),
            discovery: false,
            tag: "tag:agent".into(),
            whois: true,
        }
    }
}

/// The whole checked section.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentsConfig {
    pub enabled: bool,
    pub id: String,
    pub name: String,
    pub description: String,
    pub listen: Vec<Listen>,
    pub allow_public: bool,
    pub limits: Limits,
    pub peers: BTreeMap<String, Peer>,
    pub policies: BTreeMap<String, Policy>,
    pub tailscale: TailscaleSettings,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        AgentsConfig {
            enabled: false,
            id: "clite".into(),
            name: "C-lite".into(),
            description: "C-lite, a personal AI agent".into(),
            listen: Vec::new(),
            allow_public: false,
            limits: Limits::default(),
            peers: BTreeMap::new(),
            policies: builtin_policies(),
            tailscale: TailscaleSettings::default(),
        }
    }
}

fn builtin_policies() -> BTreeMap<String, Policy> {
    BTreeMap::from([("penuh".to_string(), Policy::full()), ("tamu".to_string(), Policy::guest())])
}

// ── raw shapes ───────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawSection {
    enabled: bool,
    #[serde(rename = "self")]
    me: RawSelf,
    listen: Vec<RawListen>,
    allow_public: bool,
    limits: RawLimits,
    peers: BTreeMap<String, RawPeer>,
    policies: BTreeMap<String, RawPolicy>,
    tailscale: RawTailscale,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawSelf {
    id: Option<String>,
    name: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct RawListen {
    network: String,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    allow_sources: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawLimits {
    max_hops: Option<u32>,
    max_concurrent: Option<usize>,
    rate_per_minute: Option<u32>,
    task_timeout: Option<f64>,
    max_attachment_mb: Option<f64>,
    blocking_wait: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawPeer {
    description: Option<String>,
    addresses: Vec<String>,
    url: Option<String>,
    token_env: Option<String>,
    token: Option<Value>,
    expect_source: Option<String>,
    tailscale_node: Option<String>,
    policy: Option<String>,
    via: Option<String>,
    timeout: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawPolicy {
    toolsets: Option<Value>,
    max_mode: Option<String>,
    may_forward: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTailscale {
    command: Option<String>,
    discovery: Option<bool>,
    tag: Option<String>,
    whois: Option<bool>,
}

fn seconds(value: Option<f64>, default: Duration) -> Duration {
    match value {
        Some(s) if s > 0.0 => Duration::from_secs_f64(s),
        _ => default,
    }
}

/// `A2A_TOKEN_<NAME>` with the name upper-cased and anything else turned into `_`.
pub fn default_token_env(peer: &str) -> String {
    let name: String =
        peer.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("A2A_TOKEN_{name}")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn parse_mode(raw: &str) -> Result<PermissionMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "normal" => Ok(PermissionMode::Normal),
        "accept-edits" | "accept_edits" => Ok(PermissionMode::AcceptEdits),
        "plan" => Ok(PermissionMode::Plan),
        "auto" => Ok(PermissionMode::Auto),
        "bypass" => Err("max_mode: bypass is never allowed for another agent".into()),
        other => Err(format!("max_mode: unknown mode '{other}' (normal, accept-edits, plan, auto)")),
    }
}

fn check_url(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("address '{url}' must start with http:// or https://"));
    }
    reqwest::Url::parse(url).map_err(|e| format!("address '{url}': {e}"))?;
    Ok(url.to_string())
}

impl AgentsConfig {
    /// Read and check `agents`. An absent section is the default (off). Every problem is named
    /// in one error, as "Invalid agents settings: ...".
    pub fn from_config(config: &Config) -> Result<AgentsConfig, String> {
        match config.get_json("agents") {
            None | Some(Value::Null) => Ok(AgentsConfig::default()),
            Some(value) => AgentsConfig::from_value(&value),
        }
    }

    pub fn from_value(value: &Value) -> Result<AgentsConfig, String> {
        let raw: RawSection =
            serde_json::from_value(value.clone()).map_err(|e| format!("Invalid agents settings: {e}"))?;
        let mut problems = Vec::new();
        let mut out =
            AgentsConfig { enabled: raw.enabled, allow_public: raw.allow_public, ..Default::default() };
        if let Some(id) = raw.me.id {
            if valid_name(&id) {
                out.id = id;
            } else {
                problems.push(format!("self.id '{id}': use letters, digits, '-', '_' or '.'"));
            }
        }
        if let Some(name) = raw.me.name.filter(|n| !n.trim().is_empty()) {
            out.name = name;
        }
        if let Some(description) = raw.me.description.filter(|d| !d.trim().is_empty()) {
            out.description = description;
        }

        let l = raw.limits;
        let defaults = Limits::default();
        out.limits = Limits {
            max_hops: l.max_hops.filter(|h| (1..=16).contains(h)).unwrap_or(defaults.max_hops),
            max_concurrent: l.max_concurrent.filter(|c| *c > 0).unwrap_or(defaults.max_concurrent),
            rate_per_minute: l.rate_per_minute.filter(|r| *r > 0).unwrap_or(defaults.rate_per_minute),
            task_timeout: seconds(l.task_timeout, defaults.task_timeout),
            max_attachment_bytes: l
                .max_attachment_mb
                .filter(|m| *m > 0.0)
                .map(|m| (m * 1024.0 * 1024.0) as usize)
                .unwrap_or(defaults.max_attachment_bytes),
            blocking_wait: seconds(l.blocking_wait, defaults.blocking_wait),
        };

        let t = raw.tailscale;
        let ts_defaults = TailscaleSettings::default();
        out.tailscale = TailscaleSettings {
            command: t.command.filter(|c| !c.trim().is_empty()).unwrap_or(ts_defaults.command),
            discovery: t.discovery.unwrap_or(ts_defaults.discovery),
            tag: t.tag.filter(|c| !c.trim().is_empty()).unwrap_or(ts_defaults.tag),
            whois: t.whois.unwrap_or(ts_defaults.whois),
        };

        for (i, listen) in raw.listen.into_iter().enumerate() {
            match check_listen(listen, out.allow_public) {
                Ok(l) => out.listen.push(l),
                Err(e) => problems.push(format!("listen[{i}]: {e}")),
            }
        }

        for (name, policy) in raw.policies {
            match check_policy(policy) {
                Ok(p) => {
                    out.policies.insert(name, p);
                }
                Err(e) => problems.push(format!("policies.{name}: {e}")),
            }
        }

        for (name, peer) in raw.peers {
            if !valid_name(&name) {
                problems.push(format!("peers.{name}: use letters, digits, '-', '_' or '.' in the name"));
                continue;
            }
            match check_peer(&name, peer, &out.policies) {
                Ok(p) => {
                    out.peers.insert(name, p);
                }
                Err(e) => problems.push(format!("peers.{name}: {e}")),
            }
        }
        // A peer reached through another must name a known, direct one.
        for peer in out.peers.values() {
            if let Some(via) = &peer.via {
                match out.peers.get(via) {
                    None => problems.push(format!("peers.{}: via '{via}' is not a known peer", peer.name)),
                    Some(hub) if hub.via.is_some() => problems.push(format!(
                        "peers.{}: via '{via}' is itself reached through another peer",
                        peer.name
                    )),
                    Some(hub) if hub.addresses.is_empty() => {
                        problems.push(format!("peers.{}: via '{via}' has no addresses", peer.name))
                    }
                    _ => {}
                }
            } else if peer.addresses.is_empty() {
                problems.push(format!("peers.{}: give addresses, or via: <hub>", peer.name));
            }
        }

        if problems.is_empty() {
            Ok(out)
        } else {
            Err(format!("Invalid agents settings: {}", problems.join("; ")))
        }
    }

    /// The peer whose requests carry this name, with its policy.
    pub fn policy_for(&self, peer: &str) -> Policy {
        self.peers.get(peer).and_then(|p| self.policies.get(&p.policy)).cloned().unwrap_or_else(Policy::guest)
    }

    /// Whether the connector has anything to do: on, and at least one peer.
    pub fn active(&self) -> bool {
        self.enabled && !self.peers.is_empty()
    }
}

fn check_listen(raw: RawListen, allow_public: bool) -> Result<Listen, String> {
    let network = Network::parse(&raw.network)?;
    let address = raw.address.map(|a| a.trim().to_string()).unwrap_or_default();
    let address = match (network, address.as_str()) {
        (Network::Local, "") => "127.0.0.1".to_string(),
        (Network::Tailscale, "") => "auto".to_string(),
        (_, "") => return Err("address is required (the IP of this host on that network)".into()),
        (_, a) => a.to_string(),
    };
    if address == "auto" {
        if network != Network::Tailscale {
            return Err("address: auto works only for network: tailscale".into());
        }
    } else {
        let ip: IpAddr = address.parse().map_err(|_| format!("address '{address}' is not an IP address"))?;
        if ip.is_unspecified() {
            return Err(format!("address {ip} listens everywhere; bind to the tunnel's own address instead"));
        }
        if crate::net::is_public(&ip) && !allow_public {
            return Err(format!(
                "address {ip} is public; bind to a WireGuard/Tailscale address, or set allow_public: true"
            ));
        }
        if network == Network::Local && !ip.is_loopback() {
            return Err(format!("network: local needs a loopback address, not {ip}"));
        }
    }
    let sources: Vec<String> = match raw.allow_sources {
        Some(list) if !list.is_empty() => list,
        _ => match network {
            Network::Tailscale => TAILSCALE_SOURCES.iter().map(|s| s.to_string()).collect(),
            Network::Local => LOCAL_SOURCES.iter().map(|s| s.to_string()).collect(),
            Network::WireGuard | Network::Other => {
                return Err("allow_sources is required (the tunnel subnet, e.g. 10.66.0.0/24)".into());
            }
        },
    };
    let mut allow_sources = Vec::new();
    for source in sources {
        allow_sources.push(Cidr::parse(&source)?);
    }
    Ok(Listen { network, address, port: raw.port.unwrap_or(DEFAULT_PORT), allow_sources })
}

fn check_policy(raw: RawPolicy) -> Result<Policy, String> {
    let toolsets = match raw.toolsets {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("all") => None,
        Some(Value::String(s)) => Some(vec![s.trim().to_string()]),
        Some(Value::Array(items)) => {
            let list: Vec<String> =
                items.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).collect();
            if list.len() != items.len() {
                return Err("toolsets must be 'all' or a list of names".into());
            }
            if list.iter().any(|t| t.eq_ignore_ascii_case("all")) { None } else { Some(list) }
        }
        Some(_) => return Err("toolsets must be 'all' or a list of names".into()),
    };
    let max_mode = match raw.max_mode {
        Some(m) => parse_mode(&m)?,
        None => PermissionMode::Normal,
    };
    Ok(Policy { toolsets, max_mode, may_forward: raw.may_forward.unwrap_or(false) })
}

fn check_peer(name: &str, raw: RawPeer, policies: &BTreeMap<String, Policy>) -> Result<Peer, String> {
    if raw.token.is_some() {
        return Err("token is not read from config.yaml: put it in .env and name it with token_env".into());
    }
    let mut addresses = Vec::new();
    for address in raw.addresses.iter().chain(raw.url.iter()) {
        let url = check_url(address)?;
        if !addresses.contains(&url) {
            addresses.push(url);
        }
    }
    let expect_source = match raw.expect_source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => {
            Some(s.parse::<IpAddr>().map_err(|_| format!("expect_source '{s}' is not an IP address"))?)
        }
    };
    let policy =
        raw.policy.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| "penuh".into());
    if !policies.contains_key(&policy) {
        return Err(format!("policy '{policy}' is not defined under agents.policies"));
    }
    let via = raw.via.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if via.as_deref() == Some(name) {
        return Err("via cannot name the peer itself".into());
    }
    Ok(Peer {
        name: name.to_string(),
        description: raw.description.unwrap_or_default(),
        addresses,
        token_env: raw
            .token_env
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| default_token_env(name)),
        expect_source,
        tailscale_node: raw.tailscale_node.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
        policy,
        via,
        timeout: seconds(raw.timeout, Duration::from_secs(30)),
    })
}
