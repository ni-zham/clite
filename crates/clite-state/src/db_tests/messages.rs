use super::*;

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

#[test]
fn the_first_message_text_of_a_role_is_one_row() {
    let db = db();
    seed(&db, "s1");
    assert_eq!(db.first_message_text("s1", "user").unwrap(), None);
    db.append_messages(
        "s1",
        &[Message::assistant("hello"), Message::user("first ask"), Message::user("second")],
    )
    .unwrap();
    assert_eq!(db.first_message_text("s1", "user").unwrap().as_deref(), Some("first ask"));
    assert_eq!(db.first_message_text("s1", "assistant").unwrap().as_deref(), Some("hello"));
}

#[test]
fn user_message_times_count_conversations_not_clites_own_runs() {
    let db = db();
    db.create_session("chat", "telegram", "m", None).unwrap();
    db.create_session("job", "cron", "m", None).unwrap();
    db.create_session("child", "cli", "m", Some("chat")).unwrap();
    db.append_messages("chat", &users(&["pagi", "cek stok"])).unwrap();
    db.append_messages("chat", &[Message::assistant("siap")]).unwrap();
    db.append_messages("job", &users(&["run the report"])).unwrap();
    db.append_messages("child", &users(&["subtask"])).unwrap();
    db.conn().execute("UPDATE messages SET timestamp = 1000 + seq WHERE session_id = 'chat'", []).unwrap();
    assert_eq!(db.user_message_times(0.0, 10).unwrap(), vec![1001.0, 1000.0]);
    assert_eq!(db.user_message_times(1000.5, 10).unwrap(), vec![1001.0]);
    assert_eq!(db.user_message_times(0.0, 1).unwrap(), vec![1001.0]);
}
