use super::*;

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

/// `clite-rust` in two terminals and a gateway, all started together on a new home.
#[test]
fn a_new_database_can_be_opened_by_many_at_once() {
    for _ in 0..12 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for n in 0..6 {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    let db = SessionDb::open(path).unwrap_or_else(|e| panic!("opener {n}: {e:#}"));
                    db.create_session(&format!("s{n}"), "cli", "m", None).unwrap();
                });
            }
        });
        assert_eq!(SessionDb::open(&path).unwrap().list_sessions(10, true).unwrap().len(), 6);
    }
}

#[test]
fn opening_and_closing_do_not_wait_for_somebody_who_is_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(SessionDb::open(&path).unwrap());
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    assert!(SessionDb::open(&path).unwrap().list_sessions(10, true).unwrap().is_empty());
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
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
fn a_version_2_database_gains_the_session_end_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        schema::migrate_to(&mut conn, 2).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions(id, source, created_at, updated_at) VALUES ('old', 'mcp', 1, 1);",
        )
        .unwrap();
    }
    let db = SessionDb::open(&path).unwrap();
    assert_eq!(db.raw(|c| schema::current_version(c).unwrap()), SCHEMA_VERSION);
    assert_eq!(db.session_end("old").unwrap(), None);
    db.end_session("old", "mcp_shutdown").unwrap();
    drop(db);
    let db = SessionDb::open(&path).unwrap();
    assert_eq!(db.session_end("old").unwrap().unwrap().reason, "mcp_shutdown");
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
