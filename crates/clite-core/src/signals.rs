//! Signals: small in-process events that something changed, so a loop that waits for a moment
//! to act (the initiative of `clite-cron`) wakes when there is news instead of only on a clock.
//!
//! Anyone may [`emit`]; whoever cares calls [`subscribe`]. Sending never blocks and never fails:
//! with nobody listening a signal is dropped, and a listener that falls behind skips the oldest
//! (`RecvError::Lagged`), which only costs it some detail, never a wake. Signals carry no
//! instructions and no user text, only what kind of thing changed and a short label for logs.
//!
//! Other processes (a TUI session next to the gateway) are noticed through the files they
//! write: `clite-cron` watches the session journal and the inbox and emits for them.

use std::sync::OnceLock;

use tokio::sync::broadcast;

/// What changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalKind {
    /// The user wrote in the operator chat.
    UserMessage,
    /// A session was written to (a turn in any process: its journal changed).
    SessionActivity,
    /// The task queue gained a question for a person, or a proposal.
    TaskChanged,
    /// A file arrived in the autonomy inbox.
    Inbox,
    /// Memory learned something (a consolidation pass changed the vault).
    MemoryChanged,
}

impl SignalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SignalKind::UserMessage => "user_message",
            SignalKind::SessionActivity => "session_activity",
            SignalKind::TaskChanged => "task_changed",
            SignalKind::Inbox => "inbox",
            SignalKind::MemoryChanged => "memory_changed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub kind: SignalKind,
    /// A short label for logs (a task id, a file name, a pass summary).
    pub detail: String,
}

const CAPACITY: usize = 256;

static BUS: OnceLock<broadcast::Sender<Signal>> = OnceLock::new();

fn bus() -> &'static broadcast::Sender<Signal> {
    BUS.get_or_init(|| broadcast::channel(CAPACITY).0)
}

/// Tell whoever listens that `kind` happened.
pub fn emit(kind: SignalKind, detail: impl Into<String>) {
    let _ = bus().send(Signal { kind, detail: detail.into() });
}

/// Hear every signal emitted from now on.
pub fn subscribe() -> broadcast::Receiver<Signal> {
    bus().subscribe()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_subscriber_hears_what_is_emitted_after_it_subscribed() {
        emit(SignalKind::Inbox, "before");
        let mut rx = subscribe();
        emit(SignalKind::TaskChanged, "t1");
        let got = loop {
            let s = rx.recv().await.unwrap();
            if s.detail == "t1" {
                break s;
            }
        };
        assert_eq!(got.kind, SignalKind::TaskChanged);
    }

    #[test]
    fn emitting_with_nobody_listening_is_fine() {
        for _ in 0..(CAPACITY * 2) {
            emit(SignalKind::SessionActivity, "x");
        }
    }
}
