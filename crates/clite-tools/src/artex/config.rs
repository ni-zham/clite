//! The `artex` config section: where the ARTEX executor lives and how to reach it.
//!
//! ```yaml
//! toolsets: [clite-cli, artex]        # the tools are off until this toolset is enabled
//! artex:
//!   base_url: https://artex.internal  # or the ARTEX_URL environment variable / .env
//!   token_env: ARTEX_TOKEN            # the bearer token is read from here, never the config
//!   token_header: Authorization       # header the token goes in (default Authorization)
//!   token_scheme: Bearer              # prefix before the token ("" for a bare value)
//!   timeout: 30                       # seconds per request
//!   max_output_chars: 50000           # cap on one tool result
//!   paths:                            # ASSUMPTIONS: adjust to match the real ARTEX HTTP API
//!     health: /health
//!     list_tasks: /api/tasks
//!     get_task: /api/tasks/{id}
//!     create_task: /api/tasks
//!     retest: /api/tasks/{id}/retest
//! ```
//!
//! The token is never in the config: it is read from the named environment variable or the
//! home's `.env`. A `token` key is refused. Reach ARTEX over a tailnet or VPN, not the bare
//! internet.

use std::time::Duration;

use clite_core::{Config, Paths};

use super::ArtexOp;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
pub const DEFAULT_MAX_OUTPUT_CHARS: u64 = 50_000;
pub const DEFAULT_TOKEN_ENV: &str = "ARTEX_TOKEN";
pub const DEFAULT_TOKEN_HEADER: &str = "Authorization";
pub const DEFAULT_TOKEN_SCHEME: &str = "Bearer";
/// Reads `base_url` from this environment variable when the config has none.
pub const BASE_URL_ENV: &str = "ARTEX_URL";

/// The endpoint path for each operation. Defaults are assumptions about the ARTEX HTTP API and
/// are each overridable under `artex.paths`; a path may carry a `{id}` placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointPaths {
    pub health: String,
    pub list_tasks: String,
    pub get_task: String,
    pub create_task: String,
    pub retest: String,
}

impl Default for EndpointPaths {
    fn default() -> Self {
        EndpointPaths {
            health: "/health".into(),
            list_tasks: "/api/tasks".into(),
            get_task: "/api/tasks/{id}".into(),
            create_task: "/api/tasks".into(),
            retest: "/api/tasks/{id}/retest".into(),
        }
    }
}

impl EndpointPaths {
    /// The configured path for `op`.
    pub fn for_op(&self, op: ArtexOp) -> &str {
        match op {
            ArtexOp::Health => &self.health,
            ArtexOp::ListTasks => &self.list_tasks,
            ArtexOp::GetTask => &self.get_task,
            ArtexOp::CreateTask => &self.create_task,
            ArtexOp::Retest => &self.retest,
        }
    }
}

/// Where ARTEX is and how to reach it. Holds no token, only where to find it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtexConfig {
    pub base_url: String,
    pub token_env: String,
    pub token_header: String,
    pub token_scheme: String,
    pub timeout: Duration,
    pub max_output_chars: usize,
    pub paths: EndpointPaths,
}

fn trimmed(config: &Config, key: &str) -> Option<String> {
    let value = config.get_str(key);
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The configured base URL, from `artex.base_url` or, failing that, the `ARTEX_URL` env/.env.
pub fn base_url(config: &Config, paths: &Paths) -> Option<String> {
    trimmed(config, "artex.base_url")
        .or_else(|| paths.secret(BASE_URL_ENV).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))
}

/// Whether ARTEX looks configured (a base URL in the config or the real environment). Used for
/// tool availability, where only the config is in hand.
pub fn configured(config: &Config) -> bool {
    if trimmed(config, "artex.base_url").is_some() {
        return true;
    }
    std::env::var(BASE_URL_ENV).is_ok_and(|v| !v.trim().is_empty())
}

/// Read the `artex` section. Errors only when nothing says where ARTEX is.
pub fn load(config: &Config, paths: &Paths) -> Result<ArtexConfig, String> {
    if config.get("artex.token").is_some() {
        return Err(
            "artex.token is not read: put the token in an environment variable (or the home's .env) \
             and name it with token_env"
                .into(),
        );
    }
    let base = base_url(config, paths).ok_or_else(|| {
        format!(
            "ARTEX is not configured: set artex.base_url in config.yaml (or the {BASE_URL_ENV} environment \
             variable)"
        )
    })?;
    let base = base.trim_end_matches('/').to_string();
    let timeout = config.get_u64("artex.timeout").filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    let max_output_chars =
        config.get_u64("artex.max_output_chars").unwrap_or(DEFAULT_MAX_OUTPUT_CHARS) as usize;
    let defaults = EndpointPaths::default();
    let path = |key: &str, default: &str| trimmed(config, key).unwrap_or_else(|| default.to_string());
    Ok(ArtexConfig {
        base_url: base,
        token_env: trimmed(config, "artex.token_env").unwrap_or_else(|| DEFAULT_TOKEN_ENV.to_string()),
        token_header: trimmed(config, "artex.token_header")
            .unwrap_or_else(|| DEFAULT_TOKEN_HEADER.to_string()),
        token_scheme: config
            .get("artex.token_scheme")
            .map(|_| config.get_str("artex.token_scheme").trim().to_string())
            .unwrap_or_else(|| DEFAULT_TOKEN_SCHEME.to_string()),
        timeout: Duration::from_secs(timeout),
        max_output_chars,
        paths: EndpointPaths {
            health: path("artex.paths.health", &defaults.health),
            list_tasks: path("artex.paths.list_tasks", &defaults.list_tasks),
            get_task: path("artex.paths.get_task", &defaults.get_task),
            create_task: path("artex.paths.create_task", &defaults.create_task),
            retest: path("artex.paths.retest", &defaults.retest),
        },
    })
}

/// The token for ARTEX from the environment or the home's `.env`, if set. Many endpoints need
/// it; `artex_health` may not, so it is optional here and the request is sent without the
/// header when it is unset.
pub fn token(paths: &Paths, cfg: &ArtexConfig) -> Option<String> {
    paths.secret(&cfg.token_env).filter(|v| !v.is_empty())
}
