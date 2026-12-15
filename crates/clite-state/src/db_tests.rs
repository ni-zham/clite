//! SessionDb behaviour: durability, rollback, compaction, search, concurrency.
//! Ported from `tests/state/test_db.py` where it applies, plus the Rust-only guarantees.

use std::collections::HashSet;
use std::sync::Arc;

use clite_core::{FinishReason, Message, Role, ToolCall, Usage};
use serde_json::json;

use crate::schema::{self, SCHEMA_VERSION};
use crate::{ListFilter, PruneOptions, SearchOptions, SessionDb, StateError};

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

// ── setup ────────────────────────────────────────────────────────────────────────────────

#[test]
fn fts5_is_compiled_in() {
    let db = db();
    let has: i64 =
        db.raw(|c| c.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| r.get(0)).unwrap());
    assert_eq!(has, 1);
}

#[test]
fn a_file_database_uses_wal_and_records_its_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/state.db");
    let db = SessionDb::open(&path).unwrap();
    assert!(path.exists());
    assert_eq!(db.path(), Some(path.as_path()));
    let mode: String = db.raw(|c| c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap());
    assert_eq!(mode, "wal");
    assert_eq!(db.raw(|c| schema::current_version(c).unwrap()), SCHEMA_VERSION);
    let fk: i64 = db.raw(|c| c.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap());
    assert_eq!(fk, 1);
}

#[test]
fn an_older_database_is_migrated_and_its_messages_become_searchable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        schema::migrate_to(&mut conn, 1).unwrap(); // before the FTS index existed
        conn.execute_batch(
            "INSERT INTO sessions(id, source, created_at, updated_at) VALUES ('old', 'cli', 1, 1);
             INSERT INTO messages(session_id, seq, role, content, search_text, timestamp)
             VALUES ('old', 0, 'user', 'a legacy walrus', 'a legacy walrus', 1);",
        )
        .unwrap();
        assert_eq!(schema::current_version(&conn).unwrap(), 1);
    }
    let db = SessionDb::open(&path).unwrap();
    assert_eq!(db.raw(|c| schema::current_version(c).unwrap()), SCHEMA_VERSION);
    assert_eq!(contents(&db, "old"), vec!["a legacy walrus"]);
    let hits = db.search("walrus", 10, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains(">>walrus<<"), "{:?}", hits[0].snippet);
    // FTS itself has the row (not only the LIKE fallback).
    let in_index: i64 = db.raw(|c| {
        c.query_row("SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'walrus'", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(in_index, 1);
}

#[test]
fn a_database_from_a_newer_build_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(SessionDb::open(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("INSERT INTO schema_migrations(version, name, applied_at) VALUES (99, 'future', 0)", [])
            .unwrap();
    }
    let err = SessionDb::open(&path).err().expect("must refuse");
    let found = err.chain().find_map(|e| e.downcast_ref::<StateError>()).cloned();
    assert_eq!(found, Some(StateError::SchemaTooNew { found: 99, supported: SCHEMA_VERSION }));
}

#[test]
fn reopening_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let db = SessionDb::open(&path).unwrap();
        seed(&db, "s1");
        db.append_messages("s1", &users(&["persisted"])).unwrap();
    }
    let db = SessionDb::open(&path).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["persisted"]);
}

// ── sessions ─────────────────────────────────────────────────────────────────────────────

#[test]
fn create_session_is_idempotent() {
    let db = db();
    assert!(db.create_session_if_new("s1", "cli", "first", None).unwrap());
    assert!(!db.create_session_if_new("s1", "cli", "second", None).unwrap());
    db.create_session("s1", "cli", "third", None).unwrap();
    let info = db.get_session("s1").unwrap().unwrap();
    assert_eq!((info.model.as_str(), info.source.as_str(), info.title.as_str()), ("first", "cli", ""));
    assert!(info.created_at > 0.0 && info.updated_at >= info.created_at);
    assert!(db.get_session("nope").unwrap().is_none());
    assert!(db.session_exists("s1").unwrap() && !db.session_exists("nope").unwrap());
    assert!(db.create_session("", "cli", "m", None).is_err());
}

#[test]
fn a_child_needs_an_existing_parent() {
    let db = db();
    let err = db.create_session("child", "cli", "m", Some("ghost")).unwrap_err();
    assert_eq!(state_error(&err), Some(&StateError::SessionNotFound("ghost".into())));
    seed(&db, "parent");
    db.create_session("child", "cli", "m", Some("parent")).unwrap();
    assert_eq!(db.get_session("child").unwrap().unwrap().parent_id.as_deref(), Some("parent"));
}

#[test]
fn titles_are_normalised_and_unique() {
    let db = db();
    seed(&db, "s1");
    seed(&db, "s2");
    assert_eq!(db.set_title_unique("s1", "Refactor  auth\n").unwrap(), "Refactor auth");
    assert_eq!(db.set_title_unique("s2", "Refactor auth").unwrap(), "Refactor auth #2");
    assert_eq!(db.set_title_unique("s1", "Refactor auth").unwrap(), "Refactor auth"); // itself: no clash
    let err = db.set_title("s1", "   ").unwrap_err();
    assert_eq!(state_error(&err), Some(&StateError::EmptyTitle));
    assert_eq!(db.set_title_unique("s1", &"x".repeat(500)).unwrap().chars().count(), 120);
    assert!(db.set_title("ghost", "t").is_err());
}

#[test]
fn setters_change_one_column_and_refuse_unknown_sessions() {
    let db = db();
    seed(&db, "s1");
    db.set_model("s1", "gpt-x").unwrap();
    db.set_pinned("s1", true).unwrap();
    db.set_archived("s1", true).unwrap();
    let info = db.get_session("s1").unwrap().unwrap();
    assert_eq!(info.model, "gpt-x");
    assert!(info.pinned && info.archived);
    db.set_archived("s1", false).unwrap();
    assert!(!db.get_session("s1").unwrap().unwrap().archived);
    for result in [
        db.set_model("x", "m"),
        db.set_pinned("x", true),
        db.set_archived("x", true),
        db.set_hidden("x", true),
    ] {
        assert_eq!(state_error(&result.unwrap_err()), Some(&StateError::SessionNotFound("x".into())));
    }
}

#[test]
fn resolve_by_id_title_or_unique_prefix() {
    let db = db();
    seed(&db, "20260101_000000_aaaa1111");
    seed(&db, "20260102_000000_bbbb2222");
    seed(&db, "20260102_000000_bbbb3333");
    db.set_title("20260101_000000_aaaa1111", "Alpha").unwrap();
    let resolve = |s: &str| db.resolve_session(s);
    assert_eq!(resolve("20260101_000000_aaaa1111").unwrap().as_deref(), Some("20260101_000000_aaaa1111"));
    assert_eq!(resolve("Alpha").unwrap().as_deref(), Some("20260101_000000_aaaa1111"));
    assert_eq!(resolve("  Alpha ").unwrap().as_deref(), Some("20260101_000000_aaaa1111"));
    assert_eq!(resolve("20260101").unwrap().as_deref(), Some("20260101_000000_aaaa1111"));
    assert_eq!(resolve("20260102_000000_bbbb3").unwrap().as_deref(), Some("20260102_000000_bbbb3333"));
    assert_eq!(resolve("alpha").unwrap(), None); // titles are exact
    assert_eq!(resolve("2027").unwrap(), None);
    assert_eq!(resolve("").unwrap(), None);
    assert_eq!(resolve("%").unwrap(), None); // no wildcard
    assert_eq!(resolve("_").unwrap(), None);
    let err = resolve("2026").unwrap_err();
    match state_error(&err) {
        Some(StateError::AmbiguousSession { needle, candidates }) => {
            assert_eq!(needle, "2026");
            assert_eq!(candidates.len(), 3);
        }
        other => panic!("expected ambiguity, got {other:?}"),
    }
    assert!(err.to_string().contains("matches 3 sessions"), "{err}");
    assert!(state_error(&resolve("20260102").unwrap_err()).is_some());
    // An exact id wins even when it is also a prefix of another id.
    seed(&db, "abc");
    seed(&db, "abcd");
    assert_eq!(resolve("abc").unwrap().as_deref(), Some("abc"));
}

#[test]
fn listing_is_newest_first_and_filters() {
    let db = db();
    for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
        seed(&db, id);
        set_updated(&db, id, 100.0 + i as f64);
    }
    db.set_archived("c", true).unwrap();
    db.set_hidden("d", true).unwrap();
    let ids = |list: Vec<crate::SessionInfo>| list.into_iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(ids(db.list_sessions(10, false).unwrap()), vec!["b", "a"]);
    assert_eq!(ids(db.list_sessions(10, true).unwrap()), vec!["c", "b", "a"]);
    assert_eq!(ids(db.list_sessions(1, true).unwrap()), vec!["c"]);
    db.set_pinned("a", true).unwrap();
    let pinned = ListFilter { pinned_first: true, include_hidden: true, ..ListFilter::default() };
    assert_eq!(ids(db.list_sessions_filtered(&pinned).unwrap()), vec!["a", "d", "b"]);
    db.create_session("child", "telegram", "m", Some("a")).unwrap();
    set_updated(&db, "child", 200.0);
    let tg = ListFilter { source: Some("telegram".into()), ..ListFilter::default() };
    assert_eq!(ids(db.list_sessions_filtered(&tg).unwrap()), vec!["child"]);
    let roots = ListFilter { roots_only: true, ..ListFilter::default() };
    assert_eq!(ids(db.list_sessions_filtered(&roots).unwrap()), vec!["b", "a"]);
    let paged = ListFilter { limit: 1, offset: 1, ..ListFilter::default() };
    assert_eq!(ids(db.list_sessions_filtered(&paged).unwrap()), vec!["b"]);
}

#[test]
fn latest_session_skips_archived_and_hidden() {
    let db = db();
    assert_eq!(db.latest_session(None).unwrap(), None);
    seed(&db, "old");
    set_updated(&db, "old", 1.0);
    db.create_session("tg", "telegram", "m", None).unwrap();
    set_updated(&db, "tg", 2.0);
    seed(&db, "gone");
    set_updated(&db, "gone", 3.0);
    db.set_archived("gone", true).unwrap();
    seed(&db, "sub");
    set_updated(&db, "sub", 4.0);
    db.set_hidden("sub", true).unwrap();
    assert_eq!(db.latest_session(None).unwrap().as_deref(), Some("tg"));
    assert_eq!(db.latest_session(Some("cli")).unwrap().as_deref(), Some("old"));
    assert_eq!(db.latest_session(Some("discord")).unwrap(), None);
    // Appending moves a session to the front.
    db.append_messages("old", &users(&["back"])).unwrap();
    assert_eq!(db.latest_session(None).unwrap().as_deref(), Some("old"));
}

#[test]
fn usage_accumulates() {
    let db = db();
    seed(&db, "s1");
    db.add_usage("s1", &Usage { input_tokens: 10, output_tokens: 5, ..Usage::default() }).unwrap();
    db.add_usage_with(
        "s1",
        &Usage { input_tokens: 7, cache_read_tokens: 3, ..Usage::default() },
        1,
        Some(0.01),
    )
    .unwrap();
    let usage = db.get_session("s1").unwrap().unwrap().usage;
    assert_eq!(
        usage,
        Usage {
            input_tokens: 17,
            output_tokens: 5,
            cache_read_tokens: 3,
            cache_write_tokens: 0,
            reasoning_tokens: 0
        }
    );
    assert!(db.add_usage("ghost", &Usage::default()).is_err());
    seed(&db, "s2");
    db.append_messages("s1", &users(&["a", "b"])).unwrap();
    let totals = db.usage_totals(0.0).unwrap();
    assert_eq!((totals.sessions, totals.messages, totals.api_calls), (2, 2, 2));
    assert_eq!(totals.usage.input_tokens, 17);
    assert!((totals.cost_usd.unwrap() - 0.01).abs() < 1e-9);
    assert_eq!(totals.unpriced_sessions, 1);
}

#[test]
fn meta_round_trip() {
    let db = db();
    assert_eq!(db.get_meta("k").unwrap(), None);
    db.set_meta("k", "v1").unwrap();
    db.set_meta("k", "v2").unwrap();
    assert_eq!(db.get_meta("k").unwrap().as_deref(), Some("v2"));
}

// ── messages ─────────────────────────────────────────────────────────────────────────────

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

#[test]
fn messages_round_trip_exactly() {
    let db = db();
    seed(&db, "s1");
    let transcript = rich_transcript();
    db.append_messages("s1", &transcript).unwrap();
    assert_eq!(db.load_messages("s1").unwrap(), transcript);
    let info = db.get_session("s1").unwrap().unwrap();
    assert_eq!(info.message_count, transcript.len() as u64);
    assert_eq!(db.count_messages("s1").unwrap(), transcript.len() as u64);
    let stored = db.load_stored_messages("s1", false).unwrap();
    assert_eq!(
        stored.iter().map(|m| m.seq).collect::<Vec<_>>(),
        (0..transcript.len() as i64).collect::<Vec<_>>()
    );
    assert!(stored.iter().all(|m| m.active && m.timestamp > 0.0));
}

#[test]
fn appends_continue_the_sequence_and_empty_appends_do_nothing() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["a", "b"])).unwrap();
    db.append_messages("s1", &[]).unwrap();
    db.append_messages("s1", &users(&["c"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["a", "b", "c"]);
    assert_eq!(db.get_session("s1").unwrap().unwrap().message_count, 3);
}

#[test]
fn appending_to_an_unknown_session_fails_cleanly() {
    let db = db();
    let err = db.append_messages("ghost", &users(&["x"])).unwrap_err();
    assert_eq!(state_error(&err), Some(&StateError::SessionNotFound("ghost".into())));
    assert_eq!(
        db.raw(|c| c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap()),
        0
    );
}

#[test]
fn a_failure_mid_batch_writes_nothing() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["before"])).unwrap();
    let before = db.get_session("s1").unwrap().unwrap();
    inject_failure(&db);

    let err = db.append_messages("s1", &users(&["ok 1", "ok 2", "boom", "ok 3"])).unwrap_err();
    assert!(format!("{err:#}").contains("injected failure"), "{err:#}");

    // Nothing of the failed batch is visible: transcript, archived rows, counters, index.
    assert_eq!(contents(&db, "s1"), vec!["before"]);
    assert_eq!(db.load_stored_messages("s1", true).unwrap().len(), 1);
    assert_eq!(db.get_session("s1").unwrap().unwrap(), before);
    assert!(db.search("ok", 10, None).unwrap().is_empty());
    // And no later, unrelated write commits it (the Python build's bug #6).
    db.set_title("s1", "later write").unwrap();
    db.append_messages("s1", &users(&["after"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["before", "after"]);
    assert_eq!(db.get_session("s1").unwrap().unwrap().message_count, 2);
    assert!(db.search("ok", 10, None).unwrap().is_empty());
}

#[test]
fn a_failed_replace_leaves_the_transcript_as_it_was() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["first", "reply"])).unwrap();
    inject_failure(&db);
    // The archive UPDATE runs before the failing insert.
    assert!(db.replace_messages("s1", &users(&["summary", "boom"])).is_err());
    db.append_messages("s1", &users(&["next"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["first", "reply", "next"]);
    assert_eq!(db.load_stored_messages("s1", true).unwrap().len(), 3); // no stray summary row
    assert_eq!(compression_count(&db, "s1"), 0);
    assert_eq!(db.count_messages("s1").unwrap(), 3);
}

#[test]
fn a_failed_branch_creates_no_session() {
    let db = db();
    seed(&db, "src");
    db.append_messages("src", &users(&["fine"])).unwrap();
    db.raw(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER fail_branch BEFORE INSERT ON messages WHEN new.session_id = 'copy' \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap()
    });
    assert!(db.branch_session("src", "copy").is_err());
    assert!(db.get_session("copy").unwrap().is_none());
}

#[test]
fn compaction_archives_old_rows_that_stay_searchable() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["the zebra question", "answer"])).unwrap();
    db.replace_messages("s1", &users(&["summary of earlier work"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["summary of earlier work"]);
    let all = db.load_stored_messages("s1", true).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all.iter().filter(|m| m.active).count(), 1);
    assert_eq!(db.get_session("s1").unwrap().unwrap().message_count, 1);
    assert_eq!(compression_count(&db, "s1"), 1);
    let hits = db.search("zebra", 10, None).unwrap();
    assert_eq!(hits.iter().map(|h| h.session_id.as_str()).collect::<Vec<_>>(), vec!["s1"]);
    let active_only = SearchOptions { active_only: true, ..SearchOptions::default() };
    assert!(db.search_with("zebra", &active_only).unwrap().is_empty());
}

#[test]
fn an_undo_keeps_the_shared_prefix_rows() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["m0", "m1", "m2", "m3"])).unwrap();
    let before = db.load_stored_messages("s1", false).unwrap();
    db.replace_messages("s1", &users(&["m0", "m1"])).unwrap();
    let after = db.load_stored_messages("s1", false).unwrap();
    assert_eq!(after, before[..2].to_vec()); // same rows, ids and timestamps
    assert_eq!(db.load_stored_messages("s1", true).unwrap().len(), 4); // nothing duplicated
    let compacted: i64 =
        db.raw(|c| c.query_row("SELECT SUM(compacted) FROM messages", [], |r| r.get(0)).unwrap());
    assert_eq!(compacted, 0); // an undo is not a compaction
    assert_eq!(compression_count(&db, "s1"), 0);
    // Replacing with the same transcript changes nothing.
    db.replace_messages("s1", &users(&["m0", "m1"])).unwrap();
    assert_eq!(db.load_stored_messages("s1", true).unwrap().len(), 4);
    // Edit-and-resend after the undo continues after every stored seq.
    db.replace_messages("s1", &users(&["m0", "m1", "edited"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["m0", "m1", "edited"]);
    db.replace_messages("s1", &[]).unwrap();
    assert!(contents(&db, "s1").is_empty());
}

#[test]
fn a_compaction_that_keeps_recent_messages_does_not_store_them_twice() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["old 1", "old 2", "recent 1", "recent 2"])).unwrap();
    let before = db.load_stored_messages("s1", false).unwrap();
    db.replace_messages("s1", &users(&["summary", "recent 1", "recent 2"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["summary", "recent 1", "recent 2"]);
    let after = db.load_stored_messages("s1", false).unwrap();
    assert_eq!(after[1].row_id, before[2].row_id);
    assert_eq!(after[2].row_id, before[3].row_id);
    assert!(after[0].seq < after[1].seq && after[1].seq < after[2].seq);
    assert_eq!(db.load_stored_messages("s1", true).unwrap().len(), 5);
    assert_eq!(db.search("recent", 10, None).unwrap().len(), 2);
    assert_eq!(compression_count(&db, "s1"), 1);
    // Appends still go after everything.
    db.append_messages("s1", &users(&["newest"])).unwrap();
    assert_eq!(contents(&db, "s1"), vec!["summary", "recent 1", "recent 2", "newest"]);
}

#[test]
fn truncate_rewinds_the_active_transcript() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["m0", "m1", "m2", "m3"])).unwrap();
    assert_eq!(db.truncate_messages("s1", 2).unwrap(), 2);
    assert_eq!(contents(&db, "s1"), vec!["m0", "m1"]);
    assert_eq!(db.truncate_messages("s1", 5).unwrap(), 0);
    assert_eq!(db.get_session("s1").unwrap().unwrap().message_count, 2);
}

#[test]
fn delete_removes_messages_and_detaches_children() {
    let db = db();
    seed(&db, "parent");
    db.create_session("child", "cli", "m", Some("parent")).unwrap();
    db.append_messages("parent", &users(&["gone soon"])).unwrap();
    assert!(db.delete_session("parent").unwrap());
    assert!(db.get_session("parent").unwrap().is_none());
    assert!(db.search("gone", 10, None).unwrap().is_empty());
    assert_eq!(
        db.raw(|c| c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap()),
        0
    );
    let fts_rows: i64 = db.raw(|c| {
        c.query_row("SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'gone'", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(fts_rows, 0);
    assert_eq!(db.get_session("child").unwrap().unwrap().parent_id, None);
    assert!(!db.delete_session("parent").unwrap());
}

#[test]
fn prune_deletes_only_old_unpinned_sessions() {
    let db = db();
    let day = 86_400.0;
    let now = 1_000.0 * day;
    for id in ["fresh", "old", "old-pinned", "old-kept"] {
        seed(&db, id);
    }
    db.create_session("old-child", "cli", "m", Some("old")).unwrap();
    db.create_session("young-child", "cli", "m", Some("old")).unwrap();
    db.append_messages("old", &users(&["forgettable"])).unwrap();
    let ages = [
        ("fresh", 1.0),
        ("old", 100.0),
        ("old-pinned", 100.0),
        ("old-kept", 100.0),
        ("old-child", 200.0),
        ("young-child", 2.0),
    ];
    for (id, age) in ages {
        set_updated(&db, id, now - age * day);
    }
    db.set_pinned("old-pinned", true).unwrap();
    let options =
        PruneOptions { older_than_days: 90.0, now: Some(now), keep: vec!["old-kept".into()], dry_run: true };
    assert_eq!(db.prune_with(&options).unwrap(), 2);
    assert!(db.get_session("old").unwrap().is_some()); // a dry run deletes nothing
    assert_eq!(db.prune_with(&PruneOptions { dry_run: false, ..options.clone() }).unwrap(), 2);
    let left: HashSet<String> = db
        .list_sessions_filtered(&ListFilter { include_archived: true, ..ListFilter::default() })
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    let expected: HashSet<String> =
        ["fresh", "old-pinned", "old-kept", "young-child"].iter().map(|s| s.to_string()).collect();
    assert_eq!(left, expected);
    assert_eq!(db.get_session("young-child").unwrap().unwrap().parent_id, None);
    assert!(db.search("forgettable", 10, None).unwrap().is_empty());
    assert_eq!(db.prune_with(&PruneOptions { dry_run: false, ..options }).unwrap(), 0);
    // The plain form uses the clock; those timestamps are decades ago, but the pinned and
    // just-written ones survive.
    seed(&db, "brand-new");
    assert_eq!(db.prune(30).unwrap(), 3); // fresh, old-kept, young-child (all at "now" = 1970s)
    assert!(db.get_session("brand-new").unwrap().is_some());
    assert!(db.get_session("old-pinned").unwrap().is_some());
}

#[test]
fn branching_copies_the_active_transcript_without_replay_data() {
    let db = db();
    seed(&db, "src");
    db.set_title("src", "Deploy plan").unwrap();
    db.append_messages("src", &users(&["dropped by compaction"])).unwrap();
    db.replace_messages("src", &rich_transcript()).unwrap();
    db.branch_session("src", "b1").unwrap();
    let info = db.get_session("b1").unwrap().unwrap();
    assert_eq!(info.parent_id.as_deref(), Some("src"));
    assert_eq!(info.title, "Deploy plan (branch)");
    assert_eq!((info.source.as_str(), info.model.as_str()), ("cli", "m"));
    let expected: Vec<Message> = rich_transcript()
        .into_iter()
        .map(|mut m| {
            m.provider_data = None;
            m
        })
        .collect();
    assert_eq!(db.load_messages("b1").unwrap(), expected);
    assert_eq!(info.message_count, expected.len() as u64);
    assert_eq!(db.load_stored_messages("b1", true).unwrap().len(), expected.len()); // archived rows stay behind
    // The source is untouched, a second branch gets a unique title, and errors are typed.
    assert_eq!(db.load_messages("src").unwrap(), rich_transcript());
    assert_eq!(db.branch_session_titled("src", "b2", None).unwrap(), "Deploy plan (branch) #2");
    assert_eq!(db.branch_session_titled("src", "b3", Some(" Try  B ")).unwrap(), "Try B");
    let exists = db.branch_session("src", "b1").unwrap_err();
    assert_eq!(state_error(&exists), Some(&StateError::SessionExists("b1".into())));
    let missing = db.branch_session("ghost", "b9").unwrap_err();
    assert_eq!(state_error(&missing), Some(&StateError::SessionNotFound("ghost".into())));
    // A branch can be appended to independently.
    db.append_messages("b1", &users(&["only in the branch"])).unwrap();
    assert_eq!(db.load_messages("src").unwrap().len(), rich_transcript().len());
    assert_eq!(db.search("only in the branch", 10, None).unwrap()[0].session_id, "b1");
}

#[test]
fn exports_render_the_transcript() {
    let db = db();
    seed(&db, "s1");
    db.set_title("s1", "Files").unwrap();
    db.append_messages("s1", &rich_transcript()).unwrap();
    let md = db.export_markdown("s1").unwrap();
    assert!(md.starts_with("# Files\n\n- Session: `s1`"), "{md}");
    for needle in [
        "## System\n\nbe brief",
        "## User\n\nlist files",
        "**Tool call** `terminal`",
        "\"command\": \"ls -la\"",
        "## Tool result: `terminal`",
        "_[1 attachment]_",
        "<summary>Reasoning</summary>\n\nneed ls",
        "One file: a.txt",
    ] {
        assert!(md.contains(needle), "missing {needle:?} in\n{md}");
    }
    let parsed: serde_json::Value = serde_json::from_str(&db.export_json("s1").unwrap()).unwrap();
    assert_eq!(parsed["format"], 1);
    assert_eq!(parsed["session"]["id"], "s1");
    assert_eq!(parsed["session"]["title"], "Files");
    let messages = parsed["messages"].as_array().unwrap();
    assert_eq!(messages.len(), rich_transcript().len());
    assert_eq!(messages[2]["tool_calls"][0]["name"], "terminal");
    assert!(messages[0]["timestamp"].as_f64().unwrap() > 0.0);
    let back: Message = serde_json::from_value(messages[2].clone()).unwrap();
    assert_eq!(back, rich_transcript()[2]);
    assert!(db.export_markdown("ghost").is_err());
    assert!(db.export_json("ghost").is_err());
}

// ── search ───────────────────────────────────────────────────────────────────────────────

#[test]
fn search_treats_operators_and_odd_input_as_plain_text() {
    let db = db();
    seed(&db, "s1");
    db.append_messages(
        "s1",
        &users(&[r#"deploy "blue-green" AND rollback NOT now (phase:2) 100% done_now"#]),
    )
    .unwrap();
    for query in [
        r#""blue-green""#,
        "AND",
        "OR",
        "NOT",
        "rollback NOT",
        "deploy*",
        "col:on (paren",
        "\"",
        "\"\"\"",
        "'",
        "-",
        "^deploy",
        "NEAR(deploy rollback)",
        "deploy + rollback",
        "a\\b",
        "%",
        "_",
        "*",
        "{ } [ ] ;",
        "search_text:deploy",
        "\u{0}",
        "   ",
        "",
    ] {
        db.search(query, 10, None).unwrap_or_else(|e| panic!("{query:?} raised {e}"));
    }
    assert_eq!(db.search("rollback", 10, None).unwrap()[0].session_id, "s1");
    assert_eq!(db.search(r#""blue-green""#, 10, None).unwrap().len(), 1);
    assert_eq!(db.search("NOT now", 10, None).unwrap().len(), 1);
    assert_eq!(db.search("(phase:2)", 10, None).unwrap().len(), 1);
    assert_eq!(db.search("100%", 10, None).unwrap().len(), 1);
    assert!(db.search("rollback missingword", 10, None).unwrap().is_empty()); // every term required
    assert!(db.search("   ", 10, None).unwrap().is_empty());
    assert!(db.search("rollback", 0, None).unwrap().is_empty());
}

#[test]
fn search_handles_unicode_cjk_and_emoji() {
    let db = db();
    seed(&db, "s1");
    db.append_messages(
        "s1",
        &users(&[
            "我们明天去东京塔",
            "東京 タワー に 行きました",
            "Встреча в Москве",
            "Lunch at the café 🎉 tomorrow",
            "🚀🚀 launch",
            "서울에서 만나요",
        ]),
    )
    .unwrap();
    let found = |q: &str| db.search(q, 10, None).unwrap();
    // Inside an unbroken CJK run (one token for unicode61): found by the LIKE fallback.
    let hits = found("东京");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains(">>东京<<"), "{:?}", hits[0].snippet);
    assert_eq!(found("東京").len(), 1); // a space-separated word: FTS
    assert_eq!(found("タワー").len(), 1);
    assert_eq!(found("Москве").len(), 1);
    assert_eq!(found("москве").len(), 1); // unicode61 folds case beyond ASCII
    assert_eq!(found("cafe").len(), 1); // diacritics removed
    assert_eq!(found("café").len(), 1);
    assert_eq!(found("🎉").len(), 1); // emoji: LIKE
    assert!(found("🎉")[0].snippet.contains(">>🎉<<"));
    assert_eq!(found("🚀").len(), 1);
    assert_eq!(found("서울").len(), 1);
    assert!(found("北京").is_empty());
    assert!(found("🍕").is_empty());
}

#[test]
fn search_is_newest_first_scoped_and_limited() {
    let db = db();
    seed(&db, "s1");
    seed(&db, "s2");
    db.set_title("s2", "Second").unwrap();
    db.append_messages("s1", &users(&["shared needle one"])).unwrap();
    db.append_messages("s2", &users(&["shared needle two"])).unwrap();
    db.raw(|c| c.execute("UPDATE messages SET timestamp = 5 WHERE session_id = 's1'", []).unwrap());
    db.raw(|c| c.execute("UPDATE messages SET timestamp = 9 WHERE session_id = 's2'", []).unwrap());
    let hits = db.search("needle", 10, None).unwrap();
    assert_eq!(hits.iter().map(|h| h.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);
    assert_eq!((hits[0].title.as_str(), hits[0].role.as_str(), hits[0].timestamp), ("Second", "user", 9.0));
    assert!(hits[0].snippet.contains(">>needle<<"), "{}", hits[0].snippet);
    assert_eq!(db.search("needle", 1, None).unwrap().len(), 1);
    let excluded = db.search("needle", 10, Some("s2")).unwrap();
    assert_eq!(excluded.iter().map(|h| h.session_id.as_str()).collect::<Vec<_>>(), vec!["s1"]);
    let scoped = SearchOptions { session_id: Some("s1".into()), ..SearchOptions::default() };
    assert_eq!(db.search_with("needle", &scoped).unwrap().len(), 1);
    let roles = SearchOptions { roles: vec!["assistant".into()], ..SearchOptions::default() };
    assert!(db.search_with("needle", &roles).unwrap().is_empty());
}

#[test]
fn match_any_finds_messages_sharing_some_terms() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["deploys run from the ops laptop", "unrelated chatter"])).unwrap();
    assert!(db.search("where do deploys run?", 10, None).unwrap().is_empty());
    let any = SearchOptions { match_any: true, prefix_from: 4, ..SearchOptions::default() };
    let hits = db.search_with("where do deploy happen?", &any).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("deploys"), "{}", hits[0].snippet);
}

#[test]
fn like_fallback_treats_wildcards_literally() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &users(&["50% done_now"])).unwrap();
    assert_eq!(db.search("50% done_now", 10, None).unwrap().len(), 1);
    assert!(db.search("5_% d", 10, None).unwrap().is_empty());
    assert_eq!(db.search("%", 10, None).unwrap().len(), 1); // the literal percent sign is there
    assert!(db.search("5%", 10, None).unwrap().is_empty()); // FTS: no token "5"; LIKE: no "5%"
}

#[test]
fn tool_calls_are_searchable_by_name_and_arguments_not_json_keys() {
    let db = db();
    seed(&db, "s1");
    db.append_messages("s1", &rich_transcript()).unwrap();
    let hits = db.search("terminal", 10, None).unwrap();
    assert!(hits.iter().any(|h| h.role == "assistant"));
    assert!(hits.iter().any(|h| h.role == "tool"));
    assert_eq!(db.search("-la", 10, None).unwrap().len(), 1);
    assert!(db.search("arguments", 10, None).unwrap().is_empty());
    assert!(db.search("cut_off", 10, None).unwrap().is_empty());
}

#[test]
fn image_data_is_stored_but_never_indexed() {
    let db = db();
    seed(&db, "s1");
    let payload = "A".repeat(200_000);
    let mut image = Message::user("");
    image.content = None;
    image.parts = Some(vec![
        json!({"type": "text", "text": "tiny caption"}),
        json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{payload}")}}),
    ]);
    db.append_messages("s1", std::slice::from_ref(&image)).unwrap();
    assert!(db.search(&"A".repeat(50), 10, None).unwrap().is_empty());
    assert_eq!(db.search("caption", 10, None).unwrap().len(), 1);
    assert_eq!(db.load_messages("s1").unwrap()[0], image);
    let indexed: String =
        db.raw(|c| c.query_row("SELECT search_text FROM messages", [], |r| r.get(0)).unwrap());
    assert_eq!(indexed, "tiny caption");
}

// ── concurrency ──────────────────────────────────────────────────────────────────────────

#[test]
fn threads_appending_to_one_handle_lose_nothing() {
    let db = Arc::new(db());
    seed(&db, "s1");
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                for i in 0..50 {
                    let batch = vec![
                        Message::user(format!("t{t} m{i} a")),
                        Message::assistant(format!("t{t} m{i} b")),
                    ];
                    db.append_messages("s1", &batch).unwrap();
                    if i % 10 == 0 {
                        db.search("m1", 5, None).unwrap();
                        db.add_usage("s1", &Usage { input_tokens: 1, ..Usage::default() }).unwrap();
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    check_interleaving(&db.load_stored_messages("s1", false).unwrap(), 8, 50);
    let info = db.get_session("s1").unwrap().unwrap();
    assert_eq!(info.message_count, 800);
    assert_eq!(info.usage.input_tokens, 8 * 5);
}

#[test]
fn separate_handles_on_one_file_wait_for_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    seed(&SessionDb::open(&path).unwrap(), "s1");
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let path = path.clone();
            std::thread::spawn(move || {
                let db = SessionDb::open(&path).unwrap(); // its own connection, as another process
                for i in 0..25 {
                    db.append_messages(
                        "s1",
                        &[Message::user(format!("t{t} m{i} a")), Message::assistant(format!("t{t} m{i} b"))],
                    )
                    .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let db = SessionDb::open(&path).unwrap();
    check_interleaving(&db.load_stored_messages("s1", false).unwrap(), 4, 25);
}

/// Every batch landed whole and in order, with unique, gap-free sequence numbers.
fn check_interleaving(rows: &[crate::StoredMessage], threads: usize, per_thread: usize) {
    assert_eq!(rows.len(), threads * per_thread * 2);
    let seqs: Vec<i64> = rows.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, (0..rows.len() as i64).collect::<Vec<_>>());
    for pair in rows.chunks(2) {
        let (a, b) = (pair[0].message.text(), pair[1].message.text());
        assert_eq!(a.trim_end_matches(" a"), b.trim_end_matches(" b"), "a batch was split");
        assert_eq!((pair[0].message.role, pair[1].message.role), (Role::User, Role::Assistant));
    }
    for t in 0..threads {
        let prefix = format!("t{t} ");
        let mine: Vec<&str> = rows
            .iter()
            .map(|r| r.message.text())
            .filter(|text| text.starts_with(&prefix) && text.ends_with(" a"))
            .collect();
        let expected: Vec<String> = (0..per_thread).map(|i| format!("t{t} m{i} a")).collect();
        assert_eq!(mine, expected);
    }
}
