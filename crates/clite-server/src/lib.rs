//! The HTTP and WebSocket server of clite-rust (port of the Python `clite.server` package).
//!
//! `clite-rust serve` runs it: the dashboard, the desktop and Android apps and any remote
//! client speak the same JSON-RPC as the terminal UI, over `/api/ws`. The locks, in the order
//! a request meets them: a loopback bind answers loopback names only (DNS rebinding), a
//! browser socket must come from the dashboard's own origin, every `/api` route but health
//! needs the session token or a named token (`serve token create`), wrong tokens slow their
//! sender down, oversized messages close the socket, and a revoked token is cut off on its
//! next message. What a client does is written to `logs/audit.log`, never a token value.

pub mod app;
pub mod audit;
pub mod auth;
pub mod calls;
pub mod limits;
pub mod openai;
pub mod plugin_pages;
pub mod run;
pub mod tokens;
pub mod webhooks;

pub use app::{AppOptions, AppState, build};
pub use run::{ServeOptions, serve};
pub use tokens::{TokenRecord, TokenStore};

#[cfg(test)]
mod tests;
