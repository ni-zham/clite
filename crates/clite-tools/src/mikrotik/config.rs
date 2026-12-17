//! The `mikrotik` config section: named routers.
//!
//! ```yaml
//! toolsets: [clite-cli, mikrotik]   # the tool is off until its toolset is enabled
//! mikrotik:
//!   default_router: office          # optional; the only router is the default anyway
//!   timeout: 30                     # seconds per call (connect, login, command)
//!   max_rows: 200                   # rows returned before the rest is cut
//!   routers:
//!     office:
//!       host: 192.168.88.1
//!       transport: api-ssl          # api (8728) | api-ssl (8729) | rest (443) | rest-http (80)
//!       port: 8729                  # optional, from the transport
//!       user: clite
//!       password_env: MIKROTIK_OFFICE_PASSWORD   # default MIKROTIK_<NAME>_PASSWORD
//!       tls_ca_file: ~/.clite-rust/office-ca.pem # trust only this CA (a self-signed router)
//!       tls_server_name: router.office.lan       # name checked in the certificate
//!       tls_insecure_skip_verify: false          # accept any certificate (not recommended)
//! ```
//!
//! The password is never in the config: it is read from the named environment variable or the
//! home's `.env`. A `password` key is refused.

use std::path::PathBuf;

use clite_core::{Config, Paths};
use serde_yaml::Value;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
pub const DEFAULT_MAX_ROWS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// RouterOS API in clear text (TCP 8728). The password crosses the network unencrypted.
    Api,
    /// RouterOS API over TLS (TCP 8729).
    ApiSsl,
    /// REST API of RouterOS v7 over HTTPS.
    Rest,
    /// REST API over plain HTTP. The password crosses the network unencrypted.
    RestHttp,
}

impl Transport {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "api" | "" => Some(Transport::Api),
            "api-ssl" | "api-tls" | "apissl" => Some(Transport::ApiSsl),
            "rest" | "rest-https" | "https" => Some(Transport::Rest),
            "rest-http" | "http" => Some(Transport::RestHttp),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Transport::Api => "api",
            Transport::ApiSsl => "api-ssl",
            Transport::Rest => "rest",
            Transport::RestHttp => "rest-http",
        }
    }
    pub fn default_port(&self) -> u16 {
        match self {
            Transport::Api => 8728,
            Transport::ApiSsl => 8729,
            Transport::Rest => 443,
            Transport::RestHttp => 80,
        }
    }
    pub fn uses_tls(&self) -> bool {
        matches!(self, Transport::ApiSsl | Transport::Rest)
    }
    pub fn is_rest(&self) -> bool {
        matches!(self, Transport::Rest | Transport::RestHttp)
    }
}

/// One configured router. Holds no password, only where to find it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterConfig {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub transport: Transport,
    pub user: String,
    pub password_env: String,
    pub tls_ca_file: Option<PathBuf>,
    pub tls_server_name: Option<String>,
    pub tls_insecure_skip_verify: bool,
}

impl RouterConfig {
    /// `host:port` with IPv6 addresses bracketed.
    pub fn address(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The name the certificate must carry.
    pub fn server_name(&self) -> String {
        self.tls_server_name.clone().unwrap_or_else(|| self.host.trim_matches(['[', ']']).to_string())
    }

    /// Why this router's link is weaker than it should be, if it is.
    pub fn warning(&self) -> Option<String> {
        if self.tls_insecure_skip_verify && self.transport.uses_tls() {
            return Some(format!(
                "router {}: tls_insecure_skip_verify is on, so the router's certificate is not checked",
                self.name
            ));
        }
        if !self.transport.uses_tls() && !is_loopback(&self.host) {
            return Some(format!(
                "router {}: transport {} sends the password unencrypted; prefer api-ssl or rest",
                self.name,
                self.transport.as_str()
            ));
        }
        None
    }
}

fn is_loopback(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']);
    bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The environment variable a router's password is read from when none is named.
pub fn default_password_env(name: &str) -> String {
    let upper: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("MIKROTIK_{upper}_PASSWORD")
}

fn string(map: &serde_yaml::Mapping, key: &str) -> Option<String> {
    match map.get(Value::String(key.into()))? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn boolean(map: &serde_yaml::Mapping, key: &str) -> bool {
    match map.get(Value::String(key.into())) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
        }
        _ => false,
    }
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Read one router entry.
pub fn parse_router(name: &str, value: &Value) -> Result<RouterConfig, String> {
    let Some(map) = value.as_mapping() else {
        return Err(format!("mikrotik.routers.{name} must be a mapping"));
    };
    if map.contains_key(Value::String("password".into())) {
        return Err(format!(
            "mikrotik.routers.{name}.password is not read: put the password in an environment variable \
             (or the home's .env) and name it with password_env"
        ));
    }
    let host = string(map, "host").ok_or_else(|| format!("mikrotik.routers.{name}.host is missing"))?;
    let transport_text = string(map, "transport").unwrap_or_default();
    let transport = Transport::parse(&transport_text).ok_or_else(|| {
        format!(
            "mikrotik.routers.{name}.transport {transport_text:?} is not one of api, api-ssl, rest, rest-http"
        )
    })?;
    let port = match string(map, "port") {
        Some(p) => {
            p.parse::<u16>().map_err(|_| format!("mikrotik.routers.{name}.port {p:?} is not a port"))?
        }
        None => transport.default_port(),
    };
    let user = string(map, "user").or_else(|| string(map, "username")).unwrap_or_else(|| "admin".into());
    let password_env = string(map, "password_env").unwrap_or_else(|| default_password_env(name));
    Ok(RouterConfig {
        name: name.to_string(),
        host,
        port,
        transport,
        user,
        password_env,
        tls_ca_file: string(map, "tls_ca_file").map(|p| expand_home(&p)),
        tls_server_name: string(map, "tls_server_name"),
        tls_insecure_skip_verify: boolean(map, "tls_insecure_skip_verify"),
    })
}

/// The names of the configured routers, sorted.
pub fn router_names(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = match config.get("mikrotik.routers") {
        Some(Value::Mapping(map)) => map.keys().filter_map(|k| k.as_str().map(String::from)).collect(),
        _ => Vec::new(),
    };
    names.sort();
    names
}

/// The router `name`, or the default one when `name` is empty.
pub fn router(config: &Config, name: Option<&str>) -> Result<RouterConfig, String> {
    let names = router_names(config);
    if names.is_empty() {
        return Err("no routers are configured: add them under mikrotik.routers in config.yaml".into());
    }
    let wanted = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => {
            let default = config.get_str("mikrotik.default_router");
            if !default.trim().is_empty() {
                default.trim().to_string()
            } else if names.len() == 1 {
                names[0].clone()
            } else {
                return Err(format!("several routers are configured; name one of: {}", names.join(", ")));
            }
        }
    };
    let value = match config.get("mikrotik.routers") {
        Some(Value::Mapping(map)) => map.get(Value::String(wanted.clone())),
        _ => None,
    }
    .ok_or_else(|| format!("no router named {wanted:?}; configured: {}", names.join(", ")))?;
    parse_router(&wanted, value)
}

/// The password for `router` from the environment or the home's `.env`.
pub fn password(paths: &Paths, router: &RouterConfig) -> Result<String, String> {
    paths.secret(&router.password_env).ok_or_else(|| {
        format!(
            "the password for router {} is not set: put it in the environment variable {} (or the home's .env)",
            router.name, router.password_env
        )
    })
}

pub fn timeout_seconds(config: &Config) -> u64 {
    config.get_u64("mikrotik.timeout").filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_SECONDS)
}

pub fn max_rows(config: &Config) -> usize {
    config.get_u64("mikrotik.max_rows").filter(|t| *t > 0).map(|v| v as usize).unwrap_or(DEFAULT_MAX_ROWS)
}
