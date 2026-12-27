//! MCP (Model Context Protocol) client: tools, resources and prompts served by external
//! processes or HTTP endpoints (port of `tools/mcp/`).
//!
//! MCP is JSON-RPC 2.0. Two transports carry it here:
//!
//! * **stdio**: one server process, one message per line on its stdin/stdout;
//! * **Streamable HTTP**: JSON-RPC in POSTs to one URL, with an `Mcp-Session-Id` header.
//!
//! The protocol subset spoken is `initialize`, `tools/list`, `tools/call`, `resources/list`,
//! `resources/read`, `prompts/list` and `prompts/get`; from the server side `ping` and
//! `sampling/createMessage` (see [`sampling`]) are answered.
//!
//! Each configured server becomes a toolset named `mcp-<server>`, with tools named
//! `mcp_<server>_<tool>`. A server that declares resource capabilities also gets
//! `mcp_<server>_list_resources` and `mcp_<server>_read_resource`. Its prompts become slash
//! commands named `mcp-<server>-<prompt>`. Platform toolsets include every `mcp-*` toolset.
//!
//! A server that announces a new tool list mid-session does not change the running session's
//! tools: the change is remembered and applies when the next session connects. The sessions of
//! a home share its servers. One that crashed is started again by the next call; one whose
//! config changed is started anew for the next session, and goes on as it was for those that
//! have its tools.
//!
//! Config (same shape as C-lite):
//!
//! ```yaml
//! mcp_servers:
//!   files:
//!     command: npx
//!     args: ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/notes"]
//!     env: {SOME_KEY: value, SOME_TOKEN: "${SOME_TOKEN}"}
//!     timeout: 60
//!     tools: {include: [read_file], exclude: []}
//!     enabled: true
//!   remote:
//!     url: https://mcp.example.com/mcp
//!     headers: {Authorization: "Bearer ${REMOTE_MCP_TOKEN}"}
//!     sampling: {enabled: true, require_approval: true, max_tokens: 4096}
//!     approval: {read: [search], always_ask: [send_mail]}
//! ```
//!
//! Every call of a server's tool is put to the approval gate first; `approval` says which
//! tools only read and which are asked about every time (see [`approval`]).
//!
//! A `${NAME}` (or `$NAME`) reference in a header value or in a stdio server's `env` value is
//! read from `.env`, so a token reaches the server without being written into the config; the
//! resolved value is redacted from what the model reads.
//!
//! `sampling` is clite-rust's own addition (C-lite refuses sampling requests); see [`sampling`].
//! So is OAuth for HTTP servers (`clite-rust mcp login <name>`, an optional `oauth:` block);
//! see [`oauth`].

mod approval;
mod client;
mod connection;
mod http;
mod manager;
pub mod oauth;
pub mod sampling;
mod stdio;
mod tool;

pub use approval::argument_dangers;
pub use client::{McpError, McpServer, render_prompt_messages};
pub use http::{build_headers, resolve_header_value};
pub use manager::{
    ServerSnapshot, configured_servers, connect_mcp_servers, mcp_prompt_catalog, mcp_prompt_commands,
    mcp_prompt_error, mcp_servers_snapshot, mcp_tools, read_mcp_prompt, render_mcp_prompt, server,
    shutdown_mcp_servers, stop_servers,
};
pub use sampling::{SamplingHost, SamplingSettings, clear_sampling_host, set_sampling_host};
pub use tool::McpTool;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// A server that sends a longer message than this is given up.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// OpenAI-style APIs take a tool name of at most 64 characters.
pub const MAX_TOOL_NAME: usize = 64;

/// Every character outside `[A-Za-z0-9_]` becomes `_`.
pub fn safe_name(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

/// The name a server's tool is offered under: `mcp_<server>_<tool>`, at most
/// [`MAX_TOOL_NAME`] characters. A longer one is shortened and ends in a hash of the whole
/// name, so two long names stay apart and each is the same in every session; the server's part
/// gives way first.
pub fn tool_name(server: &str, tool: &str) -> String {
    let (server, tool) = (safe_name(server), safe_name(tool));
    let name = format!("mcp_{server}_{tool}");
    if name.len() <= MAX_TOOL_NAME {
        return name;
    }
    let digest: String = Sha256::digest(name.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let digest = &digest[..8];
    let room = MAX_TOOL_NAME - "mcp___".len() - digest.len();
    let tool: String = tool.chars().take(room).collect();
    let server: String = server.chars().take(room - tool.len()).collect();
    let server = server.trim_end_matches('_');
    if server.is_empty() { format!("mcp_{tool}_{digest}") } else { format!("mcp_{server}_{tool}_{digest}") }
}

/// The slash command for a server prompt: `mcp-<server>-<prompt>`, lowercased.
pub fn prompt_slug(server: &str, prompt: &str) -> String {
    let raw = format!("mcp-{server}-{prompt}").to_lowercase();
    let slug: String = raw
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' })
        .collect();
    slug.trim_matches('-').to_string()
}

/// One prompt a server offers, plus the server it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct McpPrompt {
    pub server: String,
    pub name: String,
    pub description: String,
    pub arguments: Vec<Value>,
}

impl McpPrompt {
    pub fn command(&self) -> String {
        prompt_slug(&self.server, &self.name)
    }

    pub fn usage(&self) -> String {
        let name = |a: &Value| a.get("name").map(py_str).unwrap_or_else(|| "None".into());
        let required = |a: &Value| a.get("required").is_some_and(truthy);
        let mut parts: Vec<String> = self.arguments.iter().filter(|a| required(a)).map(name).collect();
        parts.extend(self.arguments.iter().filter(|a| !required(a)).map(|a| format!("[{}]", name(a))));
        parts.join(" ")
    }
}

/// Python's truthiness for a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value)` for a JSON scalar (strings without quotes).
pub(crate) fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod approval_tests;
#[cfg(test)]
mod connection_tests;
#[cfg(test)]
mod oauth_tests;
#[cfg(test)]
mod sampling_tests;
#[cfg(test)]
mod tests;
