//! The JSON-RPC protocol every front-end speaks (port of `clite/rpc`).
//!
//! One [`RpcServer`] serves one client connection: stdio for the terminal UI, a WebSocket for
//! the dashboard and the apps. What outlives a connection, the event log that makes a
//! reconnect cheap and the sessions a dropped client may come back for, lives in a [`Hub`]
//! that every connection of a process shares.
//!
//! The wire format is `apps/shared/src/contracts.generated.ts`, protocol version 1 (the tests
//! check against a copy in `tests/fixtures`). A few things sit on top without breaking it:
//! `session.info` carries the permission `mode`, a `/goal` run reports as `status.update` with
//! kind `goal` (clients print the kind as a label), and a subagent's streamed text, which
//! version 1 has no event for, is left out.

pub mod acp;
mod cron;
pub mod hub;
mod methods;
mod peer;
pub mod protocol;
pub mod replay;
mod secrets;
pub mod server;
pub mod session;
pub mod stdio;
pub mod transport;

pub use hub::{Hub, HubOptions, RuntimeFactory};
pub use methods::status_of;
pub use protocol::{PROTOCOL_VERSION, RpcError};
pub use server::RpcServer;
pub use transport::{ChannelTransport, Transport};

#[cfg(test)]
mod tests;
