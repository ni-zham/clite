//! clite-ext: what extends the agent from outside (port of C-lite's `tools/mcp`, `plugins/`
//! and the skills hub).
//!
//! * [`mcp`]: the MCP client. Configured servers become tools named `mcp_<server>_<tool>`.
//! * [`plugins`]: plugin discovery, enable/disable, and the shell hooks from `config.yaml`,
//!   all registered on the hook bus in [`clite_core::hooks`].
//! * [`skills`]: the skills hub: sources, taps and the index, the bundle scanner, the curator
//!   and the bundled skills.

pub mod mcp;
pub mod plugins;
pub mod skills;
mod whole;

/// Python's truthiness for a JSON value (config values are read the way C-lite reads them).
pub(crate) fn truthy(v: &serde_json::Value) -> bool {
    mcp::truthy(v)
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
