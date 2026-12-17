//! The messaging gateway (port of `clite/gateway`): the agent answers in chat apps.
//!
//! A [`platform::Platform`] adapter moves messages for one app (Telegram, Discord, Slack and
//! WhatsApp here; the [`local::LocalAdapter`] for tests). The [`runner::Runner`] decides who may
//! talk, which session a message joins, what waits for an approval, and how a turn is shown.

pub mod controls;
pub mod discord;
pub mod event;
pub mod http;
pub mod live;
pub mod local;
pub mod media;
mod pickers;
pub mod platform;
pub mod runner;
pub mod service;
pub mod slack;
pub mod split;
pub mod store;
pub mod telegram;
pub mod voice;
pub mod whatsapp;

pub use event::{
    Attachment, Button, CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SendResult, SessionSource,
};
pub use platform::{Platform, SendOptions};
pub use runner::{Runner, RunnerOptions};

/// A random token of `bytes` bytes, as lowercase hex.
pub fn token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).expect("the system random source is available");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests;
