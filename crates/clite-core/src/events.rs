//! What the agent tells a surface while a turn runs (mirrors `agent/callbacks.py`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{Message, Usage};

/// What a `Status` notice is about. The set is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusKind {
    Compressing,
    Compressed,
    Retry,
    Fallback,
    Warning,
    Title,
    Review,
    /// Progress of a `/goal` run (a step checked, met, waiting on the user, stopped).
    Goal,
    /// Attachments read before the turn (automatic OCR).
    Reading,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentEvent {
    Start,
    Tool,
    /// The subagent's answer as it streams: `text` holds the new piece.
    Text,
    Complete,
}

/// One observation of a running turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Streaming answer text.
    Delta {
        text: String,
    },
    /// Streaming reasoning text.
    Reasoning {
        text: String,
    },
    /// A model call is starting (1-based iteration).
    Step {
        iteration: u32,
    },
    /// The response started to arrive.
    ResponseStart,
    /// A complete message was added to the history (assistant or tool).
    Message {
        message: Message,
    },
    ToolStart {
        call_id: String,
        name: String,
        args: Value,
    },
    ToolComplete {
        call_id: String,
        name: String,
        args: Value,
        result: String,
        seconds: f64,
    },
    Status {
        kind: StatusKind,
        text: String,
    },
    Subagent {
        event: SubagentEvent,
        payload: Value,
    },
    /// Token usage of one model call.
    Usage {
        usage: Usage,
        model: String,
    },
}

/// Where events go. Cheap to clone; sending never blocks or fails loudly.
#[derive(Clone)]
pub struct EventSink {
    tx: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
}

impl EventSink {
    pub fn new(tx: tokio::sync::mpsc::UnboundedSender<AgentEvent>) -> Self {
        EventSink { tx: Some(tx) }
    }
    /// A sink that drops everything.
    pub fn none() -> Self {
        EventSink { tx: None }
    }
    pub fn channel() -> (Self, tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (EventSink::new(tx), rx)
    }
    pub fn emit(&self, event: AgentEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(event);
        }
    }
    pub fn status(&self, kind: StatusKind, text: impl Into<String>) {
        self.emit(AgentEvent::Status { kind, text: text.into() });
    }
}

/// Do `work`, whose events come in at `events`, and hand on each of them as it comes; the last
/// one before this returns.
pub async fn with_events<T>(
    work: impl Future<Output = T>,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    mut hand_on: impl FnMut(AgentEvent),
) -> T {
    tokio::pin!(work);
    let result = loop {
        tokio::select! {
            biased;
            Some(event) = events.recv() => hand_on(event),
            result = &mut work => break result,
        }
    };
    while let Ok(event) = events.try_recv() {
        hand_on(event);
    }
    result
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EventSink")
    }
}
