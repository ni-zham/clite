//! What a platform hands the gateway, and what the gateway hands back (port of `event.py`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The kind of chat a message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatType {
    #[default]
    Dm,
    Group,
    Channel,
}

impl ChatType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChatType::Dm => "dm",
            ChatType::Group => "group",
            ChatType::Channel => "channel",
        }
    }
}

/// Where a message came from: the platform, the chat and the person.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionSource {
    pub platform: String,
    pub chat_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub chat_type: ChatType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub chat_name: String,
}

impl SessionSource {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// A file that came with a message. The bytes stay on the platform until fetched.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Attachment {
    /// "image", "voice", "audio", "video" or "document".
    pub kind: String,
    /// The platform's handle to fetch the file with.
    pub file_id: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub size: Option<u64>,
}

/// One inbound message.
#[derive(Debug, Clone, Default)]
pub struct MessageEvent {
    pub text: String,
    pub source: SessionSource,
    pub message_id: String,
    pub reply_to: Option<String>,
    pub attachments: Vec<Attachment>,
}

/// A press on an inline button.
#[derive(Debug, Clone, Default)]
pub struct CallbackEvent {
    pub source: SessionSource,
    pub callback_id: String,
    pub data: String,
    pub message_id: String,
}

/// What a platform sends the runner.
#[derive(Debug, Clone)]
pub enum Inbound {
    Message(MessageEvent),
    Callback(CallbackEvent),
    /// The user stopped an answer being written (a draft's stop button).
    Stop {
        source: SessionSource,
    },
    /// Someone reacted to a message with these emoji (a reaction taken back is not sent).
    Reaction {
        source: SessionSource,
        message_id: String,
        emojis: Vec<String>,
    },
}

/// The outcome of one send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendResult {
    pub success: bool,
    pub message_id: Option<String>,
    pub error: Option<String>,
}

impl SendResult {
    pub fn ok(message_id: impl Into<String>) -> Self {
        SendResult { success: true, message_id: Some(message_id.into()), error: None }
    }
    pub fn failed(error: impl Into<String>) -> Self {
        SendResult { success: false, message_id: None, error: Some(error.into()) }
    }
}

/// One inline button: it carries callback data, or text to copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_text: Option<String>,
}

impl Button {
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Self {
        Button { text: text.into(), data: Some(data.into()), copy_text: None }
    }
    pub fn copy(text: impl Into<String>, copy: impl Into<String>) -> Self {
        Button { text: text.into(), data: None, copy_text: Some(copy.into()) }
    }
}

/// Rows of buttons.
pub type Keyboard = Vec<Vec<Button>>;
