//! The agent-to-agent connector: C-lite talks to other agents (Hermes, its own kind, a hub
//! such as Nexa) over A2A v1.0, JSON-RPC 2.0 over HTTP.
//!
//! An optional companion, not part of C-lite's core loop: everything is off until
//! `agents.enabled: true` in config.yaml (see `docs/rancangan-konektor-antar-agen.md`).
//!
//! - [`types`]: the A2A data model (messages, parts, tasks, the agent card, JSON-RPC).
//! - [`config`]: the `agents` section (listeners, peers, policies, limits).
//! - [`net`]: address ranges, and the read-only `tailscale` questions (ip, whois, status).
//! - [`trace`]: the hop-count extension against loops.
//! - [`store`]: incoming tokens (hashed), the tasks other agents sent and those sent out.
//! - [`client`]: sending to another agent, with address fallback.
//! - [`doctor`]: what would stop the connector, checked one by one.
//! - [`server`]: receiving from other agents; the work itself is done by an [`InboundRunner`]
//!   the caller supplies, so this crate does not depend on the agent loop.

pub mod client;
pub mod config;
pub mod doctor;
pub mod net;
pub mod server;
pub mod store;
pub mod trace;
pub mod types;

#[cfg(test)]
mod tests;

pub use client::{Client, ClientError};
pub use config::{AgentsConfig, Listen, Network, Peer, Policy};
pub use server::{InboundJob, InboundRunner, Progress, RunOutcome, Server};
pub use trace::Trace;
