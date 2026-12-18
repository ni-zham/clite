//! SessionDb behaviour: durability, rollback, compaction, search, concurrency.
//! Ported from `tests/state/test_db.py` where it applies, plus the Rust-only guarantees.

use std::collections::HashSet;
use std::sync::Arc;

use clite_core::{FinishReason, Message, Role, ToolCall, Usage};
use serde_json::json;

use crate::schema::{self, SCHEMA_VERSION};
use crate::{ListFilter, PruneOptions, SearchOptions, SessionDb, StateError};

mod messages;
mod search;
mod sessions;
mod storage;

fn db() -> SessionDb {
    SessionDb::open_in_memory().unwrap()
}

fn seed(db: &SessionDb, id: &str) -> String {
    db.create_session(id, "cli", "m", None).unwrap();
    id.to_string()
}

fn users(texts: &[&str]) -> Vec<Message> {
    texts.iter().map(|t| Message::user(*t)).collect()
}

fn contents(db: &SessionDb, sid: &str) -> Vec<String> {
    db.load_messages(sid).unwrap().iter().map(|m| m.text().to_string()).collect()
}

fn state_error(err: &anyhow::Error) -> Option<&StateError> {
    err.downcast_ref::<StateError>()
}

fn set_updated(db: &SessionDb, id: &str, at: f64) {
    db.raw(|c| {
        c.execute("UPDATE sessions SET updated_at = ?1 WHERE id = ?2", rusqlite::params![at, id]).unwrap()
    });
}

fn compression_count(db: &SessionDb, id: &str) -> i64 {
    db.raw(|c| {
        c.query_row("SELECT compression_count FROM sessions WHERE id = ?1", [id], |r| r.get(0)).unwrap()
    })
}

/// Make the next INSERT of a message whose content is `boom` fail inside SQLite.
fn inject_failure(db: &SessionDb) {
    db.raw(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER inject_failure BEFORE INSERT ON messages WHEN new.content = 'boom' \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap()
    });
}

fn rich_transcript() -> Vec<Message> {
    let mut assistant = Message::assistant("");
    assistant.content = None;
    assistant.tool_calls = vec![ToolCall {
        id: "call_1".into(),
        name: "terminal".into(),
        arguments: r#"{"command": "ls -la"}"#.into(),
        cut_off: false,
    }];
    assistant.reasoning = Some("need ls".into());
    assistant.provider_data = Some(json!({"signature": "abc", "blocks": [1, 2]}));
    assistant.finish_reason = Some(FinishReason::ToolCalls);
    let mut image = Message::user("look at this");
    image.parts = Some(vec![
        json!({"type": "text", "text": "look at this"}),
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJDREVG"}}),
    ]);
    let mut empty = Message::assistant("");
    empty.finish_reason = Some(FinishReason::Length);
    vec![
        Message::system("be brief"),
        Message::user("list files"),
        assistant,
        Message::tool_result("call_1", "terminal", r#"{"output": "a.txt"}"#),
        image,
        empty,
        Message::assistant("One file: a.txt"),
    ]
}
