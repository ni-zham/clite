//! clite-core: shared types, traits, configuration and paths for clite-rust.

pub mod approval;
pub mod busy_ack;
pub mod config;
pub mod credentials;
pub mod error;
pub mod events;
pub mod hooks;
pub mod io;
pub mod lock;
pub mod messaging;
pub mod paths;
pub mod pentest;
pub mod process;
pub mod provider;
pub mod secrets;
pub mod signals;
pub mod time;
pub mod tool;
pub mod types;

pub use approval::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, ModeCell, PermissionMode,
    ReviewRequest, ReviewVerdict,
};
pub use config::Config;
pub use error::ProviderError;
pub use events::{AgentEvent, EventSink, StatusKind, SubagentEvent};
pub use lock::{FileLock, InstanceLock, NamedLocks};
pub use paths::Paths;
pub use pentest::PentestScope;
pub use provider::{ChunkFn, Provider};
pub use time::seconds;
pub use tool::{
    Delegator, SECRET_PLACEHOLDER, SessionState, Tool, ToolContext, mask_secret_arguments,
    restore_secret_arguments, tool_error, tool_result,
};
pub use types::*;

pub use async_trait::async_trait;
pub use tokio_util::sync::CancellationToken;

pub const APP_NAME: &str = "clite-rust";
pub const DISPLAY_NAME: &str = "C-lite (Rust)";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
