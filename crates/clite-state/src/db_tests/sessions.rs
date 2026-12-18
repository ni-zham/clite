use super::*;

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

#[test]
fn a_session_records_when_and_why_it_ended() {
    let db = db();
    seed(&db, "s1");
    assert_eq!(db.session_end("s1").unwrap(), None);
    let before = db.get_session("s1").unwrap().unwrap().updated_at;
    assert!(db.end_session("s1", "mcp_timeout").unwrap());
    let end = db.session_end("s1").unwrap().unwrap();
    assert_eq!(end.reason, "mcp_timeout");
    assert!(end.ended_at > 0.0);
    // Ending is not activity: the session keeps its place in the list.
    assert_eq!(db.get_session("s1").unwrap().unwrap().updated_at, before);
    // A later end replaces the reason; a resumed session is live again.
    db.end_session("s1", "mcp_complete").unwrap();
    assert_eq!(db.session_end("s1").unwrap().unwrap().reason, "mcp_complete");
    assert!(db.reopen_session("s1").unwrap());
    assert_eq!(db.session_end("s1").unwrap(), None);
    // No such session: nothing to record.
    assert!(!db.end_session("ghost", "mcp_complete").unwrap());
    assert!(!db.reopen_session("ghost").unwrap());
    assert_eq!(db.session_end("ghost").unwrap(), None);
}
