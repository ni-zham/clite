//! The messaging gateway (port of `clite/gateway`): the agent answers in chat apps.
//!
//! A [`platform::Platform`] adapter moves messages for one app (Telegram, Discord, Slack and
//! WhatsApp here; the [`local::LocalAdapter`] for tests). The [`runner::Runner`] decides who may
//! talk and which session a message joins; [`session`] and [`questions`] hold what goes on in one
//! conversation, and [`live`] shows it.

pub mod controls;
mod delivery;
pub mod discord;
pub mod event;
pub mod http;
mod lanes;
pub mod live;
pub mod local;
pub mod media;
mod operator;
mod pickers;
pub mod platform;
pub mod questions;
mod read_marks;
pub mod runner;
pub mod service;
pub mod session;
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
