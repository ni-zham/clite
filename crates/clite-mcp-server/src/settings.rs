//! The `mcp_server` settings, read from config.yaml with explicit CLI overrides, checked the
//! way C-lite checks them.

use clite_core::Config;
use serde_json::Value;

/// Settings of the incoming MCP surface.
#[derive(Debug, Clone, PartialEq)]
pub struct McpSettings {
    /// "stdio" or "http".
    pub transport: String,
    /// Seconds before a chat is cancelled.
    pub timeout: f64,
    /// Seconds a cancelled chat gets to wind down before the server stops waiting for it.
    pub cancel_grace: f64,
    /// How many issued session handles are remembered (oldest dropped first).
    pub max_sessions: usize,
    pub host: String,
    pub port: u16,
    pub http_path: String,
    /// Name of the env var (or `.env` key) holding the HTTP bearer token.
    pub auth_token_env: String,
}

impl Default for McpSettings {
    fn default() -> Self {
        McpSettings {
            transport: "stdio".into(),
            timeout: 300.0,
            cancel_grace: 2.0,
            max_sessions: 128,
            host: "127.0.0.1".into(),
            port: 8766,
            http_path: "/mcp".into(),
            auth_token_env: "CLITE_MCP_TOKEN".into(),
        }
    }
}

/// Values given on the command line; `None` keeps the config's value.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub transport: Option<String>,
    pub timeout: Option<f64>,
    pub cancel_grace: Option<f64>,
    pub host: Option<String>,
    pub port: Option<u32>,
}

fn number(value: &Value, key: &str) -> Result<f64, String> {
    match value {
        Value::Number(n) => n.as_f64().ok_or_else(|| format!("{key}: not a number")),
        _ => Err(format!("{key}: expected a number")),
    }
}

fn integer(value: &Value, key: &str) -> Result<i64, String> {
    match value {
        Value::Number(n) if n.is_i64() => Ok(n.as_i64().unwrap_or_default()),
        _ => Err(format!("{key}: expected an integer")),
    }
}

fn text(value: &Value, key: &str) -> Result<String, String> {
    value.as_str().map(str::to_string).ok_or_else(|| format!("{key}: expected a string"))
}

impl McpSettings {
    /// The settings from `mcp_server` in the config, then the overrides; an error names
    /// every field that is wrong, as "Invalid MCP server settings: ...".
    pub fn from_config(config: &Config, overrides: &Overrides) -> Result<Self, String> {
        let mut s = McpSettings::default();
        let mut problems = Vec::new();
        if let Some(Value::Object(section)) = config.get_json("mcp_server") {
            for (key, value) in &section {
                let result: Result<(), String> = match key.as_str() {
                    "transport" => text(value, key).map(|v| s.transport = v),
                    "timeout" => number(value, key).map(|v| s.timeout = v),
                    "cancel_grace" => number(value, key).map(|v| s.cancel_grace = v),
                    "max_sessions" => integer(value, key).and_then(|v| {
                        if (1..=10_000).contains(&v) {
                            s.max_sessions = v as usize;
                            Ok(())
                        } else {
                            Err("max_sessions: must be between 1 and 10000".into())
                        }
                    }),
                    "host" => text(value, key).map(|v| s.host = v),
                    "port" => integer(value, key).and_then(|v| match u16::try_from(v) {
                        Ok(p) if p >= 1 => {
                            s.port = p;
                            Ok(())
                        }
                        _ => Err("port: must be between 1 and 65535".into()),
                    }),
                    "http_path" => text(value, key).map(|v| s.http_path = v),
                    "auth_token_env" => text(value, key).map(|v| s.auth_token_env = v),
                    other => Err(format!("{other}: unknown setting")),
                };
                if let Err(e) = result {
                    problems.push(e);
                }
            }
        } else if config.get("mcp_server").is_some_and(|v| !v.is_null()) {
            problems.push("mcp_server: expected a mapping".into());
        }
        if let Some(v) = &overrides.transport {
            s.transport = v.clone();
        }
        if let Some(v) = overrides.timeout {
            s.timeout = v;
        }
        if let Some(v) = overrides.cancel_grace {
            s.cancel_grace = v;
        }
        if let Some(v) = &overrides.host {
            s.host = v.clone();
        }
        if let Some(v) = overrides.port {
            match u16::try_from(v) {
                Ok(p) if p >= 1 => s.port = p,
                _ => problems.push("port: must be between 1 and 65535".into()),
            }
        }
        problems.extend(s.check());
        if problems.is_empty() {
            Ok(s)
        } else {
            Err(format!("Invalid MCP server settings: {}", problems.join("; ")))
        }
    }

    fn check(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.transport != "stdio" && self.transport != "http" {
            problems.push("transport: must be 'stdio' or 'http'".to_string());
        }
        if !(self.timeout.is_finite() && self.timeout > 0.0) {
            problems.push("timeout: must be greater than 0".into());
        }
        if !(self.cancel_grace.is_finite() && self.cancel_grace > 0.0) {
            problems.push("cancel_grace: must be greater than 0".into());
        }
        let path = &self.http_path;
        if !path.starts_with('/') || path.ends_with('/') || path.chars().any(|c| "?#{}".contains(c)) {
            problems.push("http_path: must be absolute, without a trailing slash, query or template".into());
        }
        if self.host.trim().is_empty() {
            problems.push("host: must not be blank".into());
        }
        let name_ok = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap().is_match(&self.auth_token_env);
        if !name_ok {
            problems.push("auth_token_env: must be an environment variable name".into());
        }
        problems
    }
}
