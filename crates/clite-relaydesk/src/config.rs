//! The `relaydesk:` section of the config.
//!
//! ```yaml
//! toolsets: [clite-cli, relaydesk]
//!
//! relaydesk:
//!   gateway: http://10.20.0.10:8787   # http:// only for a private or loopback address
//!   transport: http                   # http (POST to <gateway>/mcp) or stdio (the bridge)
//!   bridge_command: ""                # path of the relaydesk binary, for transport: stdio
//!   token_env: RELAYDESK_AGENT_TOKEN  # name of the variable in .env holding the agent token
//!   devices: []                       # empty: every PC the gateway allows; or a list of IDs
//!   timeout: 60                       # seconds per action; system_exec may ask up to 300
//!   release_on_idle: true             # release the leases when a turn ends
//!   allow_remote: false               # may a chat-app session take over a PC?
//! ```
//!
//! The token is never written in the config: `relaydesk.token` is refused, and the header the
//! gateway gets is `Authorization: Bearer ${<token_env>}`, resolved from `.env` and redacted
//! from what the model reads.

use std::net::IpAddr;

use clite_core::Config;
use reqwest::Url;
use serde_json::{Value, json};

pub const DEFAULT_TOKEN_ENV: &str = "RELAYDESK_AGENT_TOKEN";
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
/// The most a `system_exec` may ask the PC to wait (RelayDesk's own limit).
pub const MAX_EXEC_SECONDS: u64 = 300;
/// The MCP server name the connection goes under (in logs and errors).
pub const SERVER_NAME: &str = "relaydesk";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Http,
    Stdio,
}

/// Where the gateway is and how to reach it. Holds no token, only where to find it.
#[derive(Debug, Clone, PartialEq)]
pub struct RelayDeskConfig {
    pub gateway: String,
    pub transport: Transport,
    pub bridge_command: String,
    pub token_env: String,
    pub devices: Vec<String>,
    pub timeout: u64,
    pub release_on_idle: bool,
    pub allow_remote: bool,
}

impl RelayDeskConfig {
    /// Read the section; an error says what to fix.
    pub fn from_config(config: &Config) -> Result<RelayDeskConfig, String> {
        if config.get("relaydesk.token").is_some() {
            return Err("relaydesk.token is not read: put the agent token in .env and name the variable \
                        with relaydesk.token_env"
                .into());
        }
        let trimmed = |key: &str| config.get_str(key).trim().to_string();
        let transport = match trimmed("relaydesk.transport").to_ascii_lowercase().as_str() {
            "" | "http" => Transport::Http,
            "stdio" => Transport::Stdio,
            other => return Err(format!("relaydesk.transport is '{other}'; use http or stdio")),
        };
        let token_env = Some(trimmed("relaydesk.token_env"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| DEFAULT_TOKEN_ENV.to_string());
        if !token_env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || token_env.starts_with(|c: char| c.is_ascii_digit())
        {
            return Err(format!("relaydesk.token_env '{token_env}' is not a variable name"));
        }
        let timeout =
            config.get_u64("relaydesk.timeout").filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_SECONDS);
        let cfg = RelayDeskConfig {
            gateway: trimmed("relaydesk.gateway").trim_end_matches('/').to_string(),
            transport,
            bridge_command: trimmed("relaydesk.bridge_command"),
            token_env,
            devices: config
                .get_list("relaydesk.devices")
                .into_iter()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty())
                .collect(),
            timeout: timeout.min(MAX_EXEC_SECONDS),
            release_on_idle: config.get_bool("relaydesk.release_on_idle", true),
            allow_remote: config.get_bool("relaydesk.allow_remote", false),
        };
        cfg.check_gateway()?;
        if cfg.transport == Transport::Stdio && cfg.bridge_command.is_empty() {
            return Err("relaydesk.transport is stdio but relaydesk.bridge_command is empty".into());
        }
        Ok(cfg)
    }

    /// Whether the section says where a gateway is at all.
    pub fn is_set(config: &Config) -> bool {
        !config.get_str("relaydesk.gateway").trim().is_empty()
    }

    /// The gateway must be `https://`, or `http://` on a loopback or private address (a
    /// WireGuard or Tailscale route): the agent token travels in every request.
    fn check_gateway(&self) -> Result<(), String> {
        if self.gateway.is_empty() {
            return Err("relaydesk.gateway is empty: set it to the gateway's address, e.g. \
                        http://10.20.0.10:8787"
                .into());
        }
        let url = Url::parse(&self.gateway).map_err(|e| format!("relaydesk.gateway is not a URL: {e}"))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err("relaydesk.gateway must not hold a user name or password".into());
        }
        match url.scheme() {
            "https" => Ok(()),
            "http" if url.host_str().is_some_and(is_private_host) => Ok(()),
            "http" => Err(format!(
                "relaydesk.gateway {} is plain http to a public address; the agent token would cross the \
                 internet unencrypted. Use https, or reach the gateway over WireGuard or Tailscale",
                self.gateway
            )),
            other => Err(format!("relaydesk.gateway uses '{other}'; use http or https")),
        }
    }

    /// The MCP endpoint: `<gateway>/mcp`, unless the address already ends in it.
    pub fn endpoint(&self) -> String {
        if self.gateway.ends_with("/mcp") { self.gateway.clone() } else { format!("{}/mcp", self.gateway) }
    }

    /// Whether `device` is one this config lets the agent use.
    pub fn allows_device(&self, device: &str) -> bool {
        self.devices.is_empty() || self.devices.iter().any(|d| d == device)
    }

    /// The MCP server spec `clite-ext` connects with. The token is only a reference to `.env`.
    pub fn server_spec(&self) -> Value {
        // An action may take up to MAX_EXEC_SECONDS on the PC; the request must outlive it.
        let timeout = self.timeout.max(MAX_EXEC_SECONDS) + 15;
        let reference = format!("${{{}}}", self.token_env);
        match self.transport {
            Transport::Http => json!({
                "url": self.endpoint(),
                "headers": {"Authorization": format!("Bearer {reference}")},
                "timeout": timeout,
                "oauth": {"enabled": false},
                "max_image_bytes": 8 * 1024 * 1024,
            }),
            Transport::Stdio => {
                let mut args = vec!["mcp".to_string(), "--gateway".to_string(), self.gateway.clone()];
                if self.gateway.starts_with("http://") {
                    args.push("--wireguard-http".into());
                }
                json!({
                    "command": self.bridge_command,
                    "args": args,
                    "env": {"RELAYDESK_AGENT_TOKEN": reference},
                    "timeout": timeout,
                    "max_image_bytes": 8 * 1024 * 1024,
                })
            }
        }
    }
}

/// Loopback, private (RFC 1918, unique local), link-local and the CGNAT range Tailscale uses,
/// or `localhost`.
pub fn is_private_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}
