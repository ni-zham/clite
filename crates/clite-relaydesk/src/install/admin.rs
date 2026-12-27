//! The gateway's admin API, as the installer uses it: a one-time pairing code for a new PC, an
//! agent token for C-lite, and the list of agents (to extend C-lite's token to one more PC).
//!
//! The admin token is the gateway's own (`RELAYDESK_ADMIN_TOKEN` in `.env`, set by whoever runs
//! the gateway). It is read only here, sent only to the gateway, and redacted from everything
//! the model reads; the pairing code and the agent token it returns are redacted too.

use clite_core::Paths;
use serde_json::{Value, json};

use crate::config::RelayDeskConfig;

pub const DEFAULT_ADMIN_TOKEN_ENV: &str = "RELAYDESK_ADMIN_TOKEN";

pub struct AdminClient {
    base: String,
    token: String,
    http: reqwest::Client,
}

/// An agent of the gateway: its id and the PCs it may reach (`*` for all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub devices: Vec<String>,
    /// The tools it may use; `None` is the gateway's old unrestricted policy.
    pub tools: Option<Vec<String>>,
    pub revoked: bool,
}

impl AdminClient {
    /// The admin client of the configured gateway, with the admin token from `.env`.
    pub fn from_config(
        paths: &Paths,
        config: &clite_core::Config,
        cfg: &RelayDeskConfig,
    ) -> Result<Self, String> {
        let env = Some(config.get_str("relaydesk.admin_token_env").trim().to_string())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| DEFAULT_ADMIN_TOKEN_ENV.to_string());
        let Some(token) = paths.secret(&env).filter(|t| !t.trim().is_empty()) else {
            return Err(format!(
                "{env} is not set. Pairing a PC needs the gateway's admin token: put it in .env as {env}=... \
                 (it is the RELAYDESK_ADMIN_TOKEN the gateway was started with). Nothing was installed."
            ));
        };
        AdminClient::new(&cfg.gateway, token.trim())
    }

    pub fn new(gateway: &str, token: &str) -> Result<Self, String> {
        clite_tools::gate::register_credential_value(token);
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(AdminClient { base: gateway.trim_end_matches('/').to_string(), token: token.to_string(), http })
    }

    async fn post(&self, op: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}/admin/{op}", self.base);
        let answer = self.http.post(&url).bearer_auth(&self.token).json(&body).send().await.map_err(|e| {
            clite_tools::gate::redact(&format!("the gateway at {} did not answer: {e}", self.base))
        })?;
        let status = answer.status();
        let value: Value = answer.json().await.unwrap_or(Value::Null);
        if status.as_u16() == 401 {
            return Err("the gateway refused the admin token (RELAYDESK_ADMIN_TOKEN)".into());
        }
        if !status.is_success() {
            let why = value.get("error").and_then(Value::as_str).unwrap_or("no reason given");
            return Err(clite_tools::gate::redact(&format!("the gateway answered {status} to {op}: {why}")));
        }
        Ok(value)
    }

    /// A one-time pairing code for a PC called `name` (valid 10 minutes on the gateway).
    pub async fn pairing_code(&self, name: &str) -> Result<String, String> {
        let answer = self.post("pair", json!({"name": name})).await?;
        let code = answer.get("code").and_then(Value::as_str).unwrap_or_default().to_string();
        if code.is_empty() {
            return Err("the gateway gave no pairing code".into());
        }
        clite_tools::gate::register_credential_value(&code);
        Ok(code)
    }

    /// A new agent token limited to `devices`, allowed `tools`: `(agent id, token)`.
    pub async fn create_agent(
        &self,
        name: &str,
        devices: &[String],
        tools: &[String],
    ) -> Result<(String, String), String> {
        let answer = self.post("agent", json!({"name": name, "devices": devices, "tools": tools})).await?;
        let field = |k: &str| answer.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let (id, token) = (field("id"), field("token"));
        if id.is_empty() || token.is_empty() {
            return Err("the gateway gave no agent token".into());
        }
        clite_tools::gate::register_credential_value(&token);
        Ok((id, token))
    }

    /// The agent `id`, if the gateway has it.
    pub async fn agent(&self, id: &str) -> Result<Option<Agent>, String> {
        let answer = self.post("list", json!({})).await?;
        let agents = answer.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
        let list = |a: &Value, k: &str| -> Option<Vec<String>> {
            a.get(k)
                .and_then(Value::as_array)
                .map(|d| d.iter().filter_map(Value::as_str).map(str::to_string).collect())
        };
        Ok(agents.iter().find(|a| a.get("id").and_then(Value::as_str) == Some(id)).map(|a| Agent {
            id: id.to_string(),
            devices: list(a, "devices").unwrap_or_default(),
            tools: list(a, "tools"),
            revoked: a.get("revoked").and_then(Value::as_bool).unwrap_or(false),
        }))
    }

    /// Revoke the agent `id` (C-lite's own previous token, once a new one replaced it).
    pub async fn revoke_agent(&self, id: &str) -> Result<(), String> {
        self.post("revoke", json!({"id": id, "kind": "agent"})).await.map(drop)
    }
}
