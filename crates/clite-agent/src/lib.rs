//! Agent loop and the session runtime every surface uses.
//! OWNER: agent subagent. Keep the public signatures of `runtime` (the TUI and CLI build on it).

pub mod agent;
pub mod compress;
pub mod consolidation;
pub mod delegation;
pub mod deps;
mod ext;
pub mod goal;
pub mod memory;
pub mod messages;
pub mod presentation;
pub mod prompt;
pub mod reviewer;
pub mod runtime;
mod sampling;
pub mod settings;
pub mod slash;
pub mod store;
pub mod title;
pub mod tools;
pub mod vision;

pub use agent::{Agent, AgentSetup, Compression, DefaultProviderSource, ProviderSource, TurnReport};
pub use runtime::*;
pub use store::{MemStore, Store};

#[cfg(test)]
mod tests;
