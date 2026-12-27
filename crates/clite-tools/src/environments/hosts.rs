//! The machines C-lite may run commands on, by name: the `hosts` inventory (port of
//! `tools/hosts.py`).
//!
//! Each entry names a machine reachable from where C-lite runs, over SSH (the default) or, for
//! a Windows machine, over WinRM. On a tailnet the address is the machine's Tailscale name and
//! the connection rides on Tailscale.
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
//!   win-build:
//!     address: win-build
//!     transport: winrm          # ssh (default) or winrm; winrm means os: windows
//!     user: BUILD\deploy        # DOMAIN\user, user@domain or a local user
//!     scheme: https             # https (default, port 5986) or http (5985, NTLM-sealed)
//!     auth: ntlm                # ntlm (default) or basic (https only)
//!     ca_cert: ~/.clite-rust/certs/win-build.pem   # trust this CA, or instead
//!     cert_sha256: 3f2a...      # accept exactly this (self-signed) certificate
//!     password_source: env      # env (default) or keyring
//!     password_env: CLITE_HOST_WIN_BUILD_PASSWORD  # the default for this host
//!     shell: powershell         # powershell (default) or cmd
//!     cwd: C:\work
//!   win-ssh:
//!     address: win-ssh          # Windows' own OpenSSH server
//!     os: windows               # commands and file operations go through PowerShell
//! ```
//!
//! A host's password is never in the config (a `password` key makes the host refuse to
//! connect): it comes from the process environment the user exported before starting, or from
//! the OS keyring (`clite-rust hosts login <name>`), and is held in memory for the session only
//! ([`super::credentials`]).
//!
//! The terminal tool and the file tools (`read_file`, `write_file`, `patch`, `search_files`)
//! gain a `host` argument naming one of them ([`with_host_argument`]); the command runs, or
//! the file is read or changed, there over one shared SSH connection per task and machine.
//! Relative paths resolve against that machine's `cwd`. Every approval rule still applies, and
//! replacing or deleting a file on a named machine is always asked about
//! (`host_file_overwrite`, `host_file_delete`). Changes are checkpointed and `/rollback` puts
//! them back over a fresh connection. Nothing from `.env` is forwarded.

use clite_core::Config;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};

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
    /// `ssh` or `winrm`.
    pub transport: String,
    /// `posix` or `windows`.
    pub os: String,
    /// The Windows shell commands are read and run in: `powershell` or `cmd`.
    pub shell: String,
    /// WinRM: `https` or `http`.
    pub scheme: String,
    /// WinRM: `ntlm` or `basic`.
    pub auth: String,
    /// WinRM: a PEM certificate (path on this machine) to trust for the host.
    pub ca_cert: String,
    /// WinRM: the SHA-256 of the host's own certificate, trusted instead of a chain.
    pub cert_sha256: String,
    /// WinRM: `env` or `keyring`.
    pub password_source: String,
    /// WinRM: the environment variable holding the password.
    pub password_env: String,
    /// WinRM: send TLS channel bindings with NTLM (Extended Protection); on unless `false`.
    pub channel_binding: bool,
    /// Why the entry may not be used (a password written into the config, an unknown value);
    /// empty when it may.
    pub problem: String,
}

impl Host {
    /// `user@address`, or the bare address.
    pub fn target(&self) -> String {
        if self.user.is_empty() { self.address.clone() } else { format!("{}@{}", self.user, self.address) }
    }

    /// Whether commands there are PowerShell or cmd, not a POSIX shell.
    pub fn is_windows(&self) -> bool {
        self.os == "windows"
    }

    /// Whether the machine is reached over WinRM rather than SSH.
    pub fn is_winrm(&self) -> bool {
        self.transport == "winrm"
    }

    /// `- name (target): role; notes`, as prompts and `hosts list` show it.
    pub fn line(&self) -> String {
        let detail: Vec<&str> =
            [self.role.as_str(), self.notes.as_str()].into_iter().filter(|p| !p.is_empty()).collect();
        let mut line = format!("- {} ({})", self.name, self.target());
        if self.is_windows() {
            line.push_str(&format!(" [windows, {} over {}]", self.shell, self.transport));
        }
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
        let mut host = Host {
            address,
            user: text(entry, "user"),
            port: text(entry, "port"),
            key: text(entry, "key"),
            known_hosts: text(entry, "known_hosts"),
            cwd: text(entry, "cwd"),
            role: text(entry, "role"),
            notes: text(entry, "notes"),
            ca_cert: text(entry, "ca_cert"),
            cert_sha256: text(entry, "cert_sha256"),
            channel_binding: !matches!(
                entry.get(serde_yaml::Value::String("channel_binding".into())),
                Some(serde_yaml::Value::Bool(false))
            ),
            ..Host::default()
        };
        let mut problems: Vec<String> = Vec::new();
        let mut choice = |key: &str, allowed: &[&str], default: &str| -> String {
            let value = text(entry, key).trim().to_ascii_lowercase();
            if value.is_empty() {
                default.to_string()
            } else if allowed.contains(&value.as_str()) {
                value
            } else {
                problems.push(format!("hosts.{name}.{key} must be one of {}", allowed.join(", ")));
                default.to_string()
            }
        };
        host.transport = choice("transport", &["ssh", "winrm"], "ssh");
        let os_default = if host.transport == "winrm" { "windows" } else { "posix" };
        host.os = choice("os", &["posix", "linux", "unix", "macos", "windows"], os_default);
        if host.os != "windows" {
            host.os = "posix".into();
        }
        host.shell = choice("shell", &["powershell", "cmd"], "powershell");
        host.scheme = choice("scheme", &["https", "http"], "https");
        host.auth = choice("auth", &["ntlm", "basic"], "ntlm");
        host.password_source = choice("password_source", &["env", "keyring"], "env");
        if host.transport == "winrm" && host.os != "windows" {
            problems.push(format!("hosts.{name}: transport winrm reaches Windows machines only"));
        }
        if host.transport == "winrm" && host.auth == "basic" && host.scheme == "http" {
            problems.push(format!(
                "hosts.{name}: auth basic over plain http would send the password unencrypted; \
                 use scheme https, or auth ntlm"
            ));
        }
        let password_env = text(entry, "password_env").trim().to_string();
        host.password_env =
            if password_env.is_empty() { super::credentials::default_env_name(&name) } else { password_env };
        for secret in ["password", "pass", "secret"] {
            if entry.contains_key(serde_yaml::Value::String(secret.into())) {
                problems.push(format!(
                    "hosts.{name}.{secret} is not read: a password never goes into the config. Export {} \
                     before starting, or store it in the OS keyring with `clite-rust hosts login {name}` \
                     and set password_source: keyring",
                    host.password_env
                ));
            }
        }
        host.problem = problems.join("; ");
        host.name = name;
        hosts.push(host);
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

/// `schema` with a `host` property naming each machine of the inventory, when there is any;
/// `lead` says what the argument does for this tool. The terminal and the file tools share it.
pub fn with_host_argument(mut schema: Value, config: &Config, lead: &str) -> Value {
    let hosts = inventory(config);
    if hosts.is_empty() {
        return schema;
    }
    let lines: Vec<String> = hosts.iter().map(Host::line).collect();
    schema["properties"]["host"] = json!({
        "type": "string",
        "enum": names(config),
        "description": format!("{lead} The machines you can reach:\n{}", lines.join("\n")),
    });
    schema
}
