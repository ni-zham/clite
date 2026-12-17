//! The machines C-lite may run commands on, by name: the `hosts` inventory (port of
//! `tools/hosts.py`).
//!
//! Each entry names a machine reachable over SSH from where C-lite runs. On a tailnet the
//! address is the machine's Tailscale name and the connection rides on Tailscale.
//!
//! ```yaml
//! hosts:
//!   vm-db:
//!     address: vm-db            # Tailscale name, IP or ~/.ssh/config alias
//!     user: deploy
//!     role: PostgreSQL primary
//!     notes: backups at /srv/backup
//!     key: ~/.ssh/id_ed25519    # a path on this machine, never the key itself
//!     port: 22
//!     cwd: /srv
//! ```
//!
//! The terminal tool gains a `host` argument naming one of them; the command runs there over
//! one shared SSH connection. Every approval rule still applies, and nothing from `.env` is
//! forwarded.

use clite_core::Config;
use once_cell::sync::Lazy;
use regex::Regex;

static NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").unwrap());

/// One machine of the inventory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Host {
    pub name: String,
    pub address: String,
    pub user: String,
    pub port: String,
    pub key: String,
    pub known_hosts: String,
    pub cwd: String,
    pub role: String,
    pub notes: String,
}

impl Host {
    /// `user@address`, or the bare address.
    pub fn target(&self) -> String {
        if self.user.is_empty() { self.address.clone() } else { format!("{}@{}", self.user, self.address) }
    }

    /// `- name (target): role; notes`, as prompts and `hosts list` show it.
    pub fn line(&self) -> String {
        let detail: Vec<&str> =
            [self.role.as_str(), self.notes.as_str()].into_iter().filter(|p| !p.is_empty()).collect();
        let mut line = format!("- {} ({})", self.name, self.target());
        if !detail.is_empty() {
            line.push_str(&format!(": {}", detail.join("; ")));
        }
        line
    }
}

fn text(entry: &serde_yaml::Mapping, key: &str) -> String {
    match entry.get(serde_yaml::Value::String(key.into())) {
        Some(serde_yaml::Value::String(s)) => s.clone(),
        Some(serde_yaml::Value::Number(n)) => n.to_string(),
        Some(serde_yaml::Value::Bool(true)) => "True".into(),
        _ => String::new(),
    }
}

/// The configured machines, in the order of the config. Entries without an address, with an address
/// that reads as an option, or with an odd name are skipped: a typo must not become a host
/// to run commands on.
pub fn inventory(config: &Config) -> Vec<Host> {
    let mut hosts: Vec<Host> = Vec::new();
    let Some(serde_yaml::Value::Mapping(raw)) = config.get("hosts") else { return hosts };
    for (name, entry) in raw {
        let name = match name {
            serde_yaml::Value::String(s) => s.clone(),
            serde_yaml::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let serde_yaml::Value::Mapping(entry) = entry else { continue };
        if !NAME.is_match(&name) || hosts.iter().any(|h| h.name == name) {
            continue;
        }
        let address = text(entry, "address").trim().to_string();
        if address.is_empty() || address.starts_with('-') {
            continue;
        }
        hosts.push(Host {
            name,
            address,
            user: text(entry, "user"),
            port: text(entry, "port"),
            key: text(entry, "key"),
            known_hosts: text(entry, "known_hosts"),
            cwd: text(entry, "cwd"),
            role: text(entry, "role"),
            notes: text(entry, "notes"),
        });
    }
    hosts
}

/// One line per machine, for prompts; empty when there are none.
pub fn describe(config: &Config) -> String {
    inventory(config).iter().map(Host::line).collect::<Vec<_>>().join("\n")
}

/// The machine called `name`.
pub fn find(config: &Config, name: &str) -> Option<Host> {
    inventory(config).into_iter().find(|h| h.name == name)
}

/// The inventory's names, sorted (the terminal's `host` enum).
pub fn names(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = inventory(config).into_iter().map(|h| h.name).collect();
    names.sort();
    names
}
