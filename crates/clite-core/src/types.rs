//! Provider-neutral message and response shapes the agent loop works with.
//!
//! Mirrors `clite/providers/transports/types.py`: every wire protocol is normalised into
//! these on the way in, so the loop never branches on which provider answered.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// Why the model stopped writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    #[default]
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}

impl FinishReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::Length => "length",
            FinishReason::ContentFilter => "content_filter",
        }
    }
}

/// One tool call the model asked for. `arguments` is the raw JSON text the model produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// The output limit stopped the response while this call was still being written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_off: bool,
}

/// A conversation message in the internal (OpenAI-like) format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// Plain text content. Multimodal parts (images) live in `parts` when present.
    #[serde(default)]
    pub content: Option<String>,
    /// Optional multimodal content parts (OpenAI content-part shape), e.g. images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name, for `role == tool` messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Opaque data the same provider needs back (e.g. signed thinking blocks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
}

impl Message {
    fn base(role: Role, content: Option<String>) -> Self {
        Message {
            role,
            content,
            parts: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            reasoning: None,
            provider_data: None,
            finish_reason: None,
        }
    }
    pub fn system(text: impl Into<String>) -> Self {
        Self::base(Role::System, Some(text.into()))
    }
    pub fn user(text: impl Into<String>) -> Self {
        Self::base(Role::User, Some(text.into()))
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::base(Role::Assistant, Some(text.into()))
    }
    pub fn tool_result(call_id: impl Into<String>, name: impl Into<String>, text: impl Into<String>) -> Self {
        let mut m = Self::base(Role::Tool, Some(text.into()));
        m.tool_call_id = Some(call_id.into());
        m.name = Some(name.into());
        m
    }
    /// The text of the message, empty when there is none.
    pub fn text(&self) -> &str {
        self.content.as_deref().unwrap_or("")
    }
}

/// Token counts for one call. `input_tokens` excludes cached tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
}

impl Usage {
    /// Everything the model read: what the context window is measured against.
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens() + self.output_tokens
    }
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
    }
}

/// A complete model response, normalised.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NormalizedResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: FinishReason,
    pub reasoning: Option<String>,
    pub usage: Option<Usage>,
    pub model: String,
    /// Why the provider declined, in its own words.
    pub refusal: String,
    pub provider_data: Option<Value>,
}

impl NormalizedResponse {
    pub fn to_assistant_message(&self) -> Message {
        let mut m = Message::base(Role::Assistant, self.content.clone());
        m.tool_calls = self.tool_calls.clone();
        m.reasoning = self.reasoning.clone().filter(|r| !r.is_empty());
        m.provider_data = self.provider_data.clone();
        m.finish_reason = Some(self.finish_reason);
        m
    }
}

/// A JSON-schema description of one tool, as sent to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    /// JSON schema object for the arguments.
    pub parameters: Value,
}

/// Per-call knobs, already resolved from config by the caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestParams {
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    /// "" (model default), none, minimal, low, medium, high, xhigh, max
    pub reasoning_effort: String,
    pub show_reasoning: bool,
    pub session_id: String,
    /// Seconds of silence from the provider before a call is abandoned.
    pub timeout_secs: f64,
    pub extra_body: serde_json::Map<String, Value>,
}

impl Default for RequestParams {
    fn default() -> Self {
        RequestParams {
            max_tokens: None,
            temperature: None,
            reasoning_effort: String::new(),
            show_reasoning: false,
            session_id: String::new(),
            timeout_secs: 600.0,
            extra_body: serde_json::Map::new(),
        }
    }
}

/// Everything one model call needs.
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    /// Full history, system prompt first (role System).
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub params: RequestParams,
}

/// A piece of a streaming response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamChunk {
    /// Answer text.
    Text(String),
    /// Reasoning / thinking text.
    Reasoning(String),
    /// The first byte of the response arrived (provider finished reading the prompt).
    ResponseStart,
    /// A tool call began streaming (index, id, name) — for display only.
    ToolCallStart { index: usize, id: String, name: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrip_skips_empty_fields() {
        let m = Message::user("hi");
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"role":"user","content":"hi"}"#);
        let back: Message = serde_json::from_str(&s).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn usage_totals() {
        let u = Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 3,
            cache_write_tokens: 2,
            reasoning_tokens: 0,
        };
        assert_eq!(u.prompt_tokens(), 15);
        assert_eq!(u.total_tokens(), 20);
    }
}
