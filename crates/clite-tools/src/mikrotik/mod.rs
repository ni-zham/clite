//! The `mikrotik` tool: run RouterOS commands on configured routers over the RouterOS API
//! (TCP 8728, TLS 8729) or the REST API of RouterOS v7.
//!
//! - [`config`]: the `mikrotik.routers` section; passwords come from environment variables.
//! - [`command`]: reading a command and classifying it for the approval gate.
//! - [`codec`] and [`api`]: the API's word codec and client; [`rest`]: the REST client.
//!
//! Reads (`print`, `get`, `monitor ... once`, `export` without sensitive data) run without
//! asking; everything else goes through the approval gate like a risky terminal command, is
//! refused in plan mode, and for users, passwords, firewall, reboot/reset/upgrade, scripts and
//! management access is asked about every time, in auto mode too. The router's password never
//! enters a result, an error or a log.

pub mod api;
pub mod codec;
pub mod command;
pub mod config;
pub mod rest;
mod tls;
mod tool;

#[cfg(test)]
mod tests;

use std::time::Duration;

use clite_core::{Config, Paths};

pub use command::{Classification, RouterCommand, classify};
pub use config::{RouterConfig, Transport};
pub use tool::MikrotikTool;

/// What a command returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Rows kept (at most the row limit), each an ordered list of attributes.
    pub rows: Vec<Vec<(String, String)>>,
    /// Rows the router sent, kept or not.
    pub total: usize,
    pub truncated: bool,
    /// The `ret` value of `!done` (the id of an added item, for one).
    pub ret: Option<String>,
    /// The router's error (`!trap`, or a REST error body).
    pub trap: Option<String>,
}

/// A failure to reach the router or to talk to it. Never holds the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterError(pub String);

impl RouterError {
    pub fn new(message: impl Into<String>) -> Self {
        RouterError(message.into())
    }
}

impl std::fmt::Display for RouterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RouterError {}

/// Replace every occurrence of `secret` in `text`.
pub fn scrub(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_string() } else { text.replace(secret, "[REDACTED]") }
}

/// Connect, log in and run `commands` in order on one session (one request each over REST).
/// The whole exchange is bounded by `timeout`.
pub async fn execute(
    router: &RouterConfig,
    password: &str,
    commands: &[RouterCommand],
    max_rows: usize,
    timeout: Duration,
) -> Result<Vec<Outcome>, RouterError> {
    let work = async {
        let mut outcomes = Vec::new();
        if router.transport.is_rest() {
            for cmd in commands {
                outcomes.push(rest::run(router, password, cmd, max_rows, timeout).await?);
            }
        } else {
            let mut connection = api::connect(router, timeout).await?;
            connection.login(&router.user, password).await?;
            for cmd in commands {
                outcomes.push(connection.run(cmd.api_words(), max_rows).await?);
            }
        }
        Ok::<_, RouterError>(outcomes)
    };
    let result = match tokio::time::timeout(timeout, work).await {
        Ok(result) => result,
        Err(_) => Err(RouterError::new(format!(
            "router {} did not finish within {} seconds",
            router.name,
            timeout.as_secs()
        ))),
    };
    result.map_err(|e| RouterError(scrub(&e.0, password)))
}

fn first_row_value(outcome: &Outcome, key: &str) -> Option<String> {
    outcome.rows.first()?.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// `clite-rust mikrotik test <router>`: log in and read the identity and resources.
pub async fn test_router(paths: &Paths, config: &Config, name: Option<&str>) -> Result<String, String> {
    let router = config::router(config, name)?;
    let password = config::password(paths, &router)?;
    let timeout = Duration::from_secs(config::timeout_seconds(config));
    let commands = vec![
        command::parse("/system/identity/print", None, None, None)?,
        command::parse("/system/resource/print", None, None, None)?,
    ];
    let outcomes = execute(&router, &password, &commands, 10, timeout).await.map_err(|e| e.0)?;
    if let Some(trap) = outcomes.iter().find_map(|o| o.trap.clone()) {
        return Err(scrub(&format!("router {}: {trap}", router.name), &password));
    }
    let mut lines = vec![format!(
        "router {}: logged in to {} over {} as {}",
        router.name,
        router.address(),
        router.transport.as_str(),
        router.user
    )];
    if let Some(identity) = first_row_value(&outcomes[0], "name") {
        lines.push(format!("identity: {identity}"));
    }
    for (key, label) in
        [("version", "RouterOS"), ("board-name", "board"), ("uptime", "uptime"), ("cpu-load", "cpu load %")]
    {
        if let Some(value) = first_row_value(&outcomes[1], key) {
            lines.push(format!("{label}: {value}"));
        }
    }
    if let Some(warning) = router.warning() {
        lines.push(format!("warning: {warning}"));
    }
    Ok(scrub(&lines.join("\n"), &password))
}

/// One line per configured router (no passwords), for `clite-rust mikrotik list`.
pub fn describe_routers(paths: &Paths, config: &Config) -> Vec<String> {
    config::router_names(config)
        .into_iter()
        .map(|name| match config::router(config, Some(&name)) {
            Ok(r) => {
                let password = if paths.secret(&r.password_env).is_some() { "set" } else { "NOT SET" };
                format!(
                    "{name}: {} over {} as {} (password from {}: {password})",
                    r.address(),
                    r.transport.as_str(),
                    r.user,
                    r.password_env
                )
            }
            Err(e) => format!("{name}: {e}"),
        })
        .collect()
}
