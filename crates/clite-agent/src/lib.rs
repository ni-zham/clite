//! Agent loop and the session runtime every surface uses. The TUI, the CLI, the RPC server and
//! the gateway all build on the public API of [`runtime`].

pub mod agent;
pub mod backup;
pub mod compress;
pub mod consolidation;
pub mod delegation;
pub mod deps;
mod ext;
pub mod goal;
pub mod graph_tool;
pub mod memory;
pub mod messages;
pub mod ocr;
pub mod presentation;
pub mod prompt;
pub mod queue;
pub mod reviewer;
pub mod runtime;
mod sampling;
pub mod settings;
pub mod slash;
pub mod store;
pub mod title;
pub mod tools;
pub mod turn;
pub mod vision;

pub use agent::{Agent, AgentSetup, Compression, DefaultProviderSource, ProviderSource, TurnReport};
pub use queue::{Begun, BusyMode, Line, Next, Submitted, TURN_END, TurnQueue};
pub use runtime::*;
pub use store::{MemStore, Store};
pub use turn::TurnControl;

#[cfg(test)]
mod tests;
