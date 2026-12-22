use super::*;

fn journal(dir: &tempfile::TempDir) -> Journal {
    Journal::open(&dir.path().join("journal"), true).unwrap()
}

fn session(j: &Journal, id: &str) {
    j.record(id, Event::Session { source: "cli".into(), model: "m1".into(), parent_id: None }).unwrap();
}

#[test]
fn crc32_matches_the_standard_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn records_round_trip_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "s1");
    j.record("s1", Event::Append { messages: vec![Message::user("hi"), Message::assistant("hello")] })
        .unwrap();
    let seq = j.record("s1", Event::Title { title: "Greeting".into() }).unwrap();
    assert_eq!(seq, 3);
    let out = j.read("s1").unwrap();
    assert_eq!(out.damage, None);
    assert_eq!(out.records.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(out.records.iter().all(|r| r.session == "s1" && r.v == VERSION));
    // A second journal on the same directory (a new process) continues the numbering.
    let again = journal(&dir);
    assert_eq!(again.record("s1", Event::Hidden { hidden: true }).unwrap(), 4);
}

#[cfg(unix)]
#[test]
fn files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "s1");
    let file = std::fs::metadata(j.path_for("s1").unwrap()).unwrap().permissions().mode() & 0o777;
    let folder = std::fs::metadata(j.dir()).unwrap().permissions().mode() & 0o777;
    assert_eq!((file, folder), (0o600, 0o700));
}

#[test]
fn replay_folds_appends_replaces_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    j.record("s1", Event::Session { source: "tui".into(), model: "m1".into(), parent_id: Some("p".into()) })
        .unwrap();
    j.record("s1", Event::Append { messages: vec![Message::user("a"), Message::assistant("b")] }).unwrap();
    j.record("s1", Event::Append { messages: vec![Message::user("c")] }).unwrap();
    j.record("s1", Event::Replace { messages: vec![Message::system("summary"), Message::user("c")] })
        .unwrap();
    j.record("s1", Event::Append { messages: vec![Message::assistant("d")] }).unwrap();
    j.record("s1", Event::Model { model: "m2".into() }).unwrap();
    j.record("s1", Event::Title { title: "T".into() }).unwrap();
    j.record("s1", Event::Pinned { pinned: true }).unwrap();
    let r = j.replay("s1").unwrap();
    assert_eq!(r.records, 8);
    assert_eq!((r.source.as_str(), r.model.as_str(), r.parent_id.as_deref()), ("tui", "m2", Some("p")));
    assert_eq!(r.title.as_deref(), Some("T"));
    assert_eq!(r.pinned, Some(true));
    assert_eq!(r.hidden, None);
    assert_eq!(r.messages, vec![Message::system("summary"), Message::user("c"), Message::assistant("d")]);
}

#[test]
fn a_torn_tail_is_ignored_and_cut_off_by_the_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "s1");
    j.record("s1", Event::Append { messages: vec![Message::user("kept")] }).unwrap();
    let path = j.path_for("s1").unwrap();
    // A crash in the middle of the third write.
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"0badc0de {\"v\":1,\"seq\":3,\"ts\":1.0,\"sess").unwrap();
    drop(f);
    let out = j.read("s1").unwrap();
    assert_eq!(out.records.len(), 2);
    assert_eq!(out.damage, Some(Damage::TornTail { line: 3 }));
    // A new process writes on: the torn piece goes, numbering carries on from the last good line.
    let next = journal(&dir);
    assert_eq!(next.record("s1", Event::Append { messages: vec![Message::user("after")] }).unwrap(), 3);
    let out = next.read("s1").unwrap();
    assert_eq!(out.damage, None);
    assert_eq!(next.replay("s1").unwrap().messages, vec![Message::user("kept"), Message::user("after")]);
}

#[test]
fn a_write_that_failed_halfway_does_not_spoil_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "s1");
    // What a full disk leaves of a line, with the journal still open in this process.
    let mut file = OpenOptions::new().append(true).open(j.path_for("s1").unwrap()).unwrap();
    file.write_all(b"0badc0de {\"v\":1,\"seq\":2").unwrap();
    assert_eq!(j.record("s1", Event::Hidden { hidden: true }).unwrap(), 2);
    let out = j.read("s1").unwrap();
    assert_eq!((out.damage, out.records.len()), (None, 2));
}

/// Two processes that go on with one session (the gateway and a terminal), and a third that
/// clears old journals.
#[test]
fn several_writers_of_one_session_keep_one_order() {
    let dir = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for n in 0..4 {
            let j = Journal::open(&dir.path().join("journal"), false).unwrap();
            scope.spawn(move || {
                for i in 0..40 {
                    let text = format!("{n}-{i} {}", "x".repeat(4000));
                    j.record("s1", Event::Append { messages: vec![Message::user(text)] }).unwrap();
                    if n == 0 {
                        assert_eq!(j.prune(30.0), 0);
                        j.remove("another").unwrap();
                    }
                }
            });
        }
    });
    let out = journal(&dir).read("s1").unwrap();
    assert_eq!(out.damage, None);
    assert_eq!(out.records.iter().map(|r| r.seq).collect::<Vec<_>>(), (1..=160).collect::<Vec<_>>());
}

#[test]
fn a_bad_checksum_stops_reading_and_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "s1");
    j.record("s1", Event::Append { messages: vec![Message::user("one")] }).unwrap();
    j.record("s1", Event::Append { messages: vec![Message::user("two")] }).unwrap();
    let path = j.path_for("s1").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("\"one\"", "\"0ne\"", 1)).unwrap();
    let out = j.read("s1").unwrap();
    assert_eq!(out.records.len(), 1);
    assert_eq!(out.damage, Some(Damage::Corrupt { line: 2, reason: "checksum mismatch".into() }));
}

#[test]
fn session_ids_cannot_escape_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    for bad in ["", "../x", "a/b", ".hidden", "a b"] {
        assert!(j.record(bad, Event::Hidden { hidden: true }).is_err(), "{bad:?}");
    }
    assert!(j.record("20261217_120000_ab12cd", Event::Hidden { hidden: true }).is_ok());
}

#[test]
fn sessions_remove_and_prune() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    session(&j, "b");
    session(&j, "a");
    std::fs::write(j.dir().join("notes.txt"), "x").unwrap();
    assert_eq!(j.sessions().unwrap(), vec!["a".to_string(), "b".to_string()]);
    assert!(j.remove("a").unwrap());
    assert!(!j.remove("a").unwrap());
    assert_eq!(j.prune(30.0), 0);
    assert_eq!(j.prune(0.0), 0);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    File::options().write(true).open(j.path_for("b").unwrap()).unwrap().set_modified(old).unwrap();
    assert_eq!(j.prune(30.0), 1);
    assert!(j.sessions().unwrap().is_empty());
}

#[test]
fn restore_rebuilds_a_lost_session_and_fills_a_lagging_one() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(&dir);
    let db = SessionDb::open(&dir.path().join("state.db")).unwrap();
    session(&j, "s1");
    j.record("s1", Event::Append { messages: vec![Message::user("a"), Message::assistant("b")] }).unwrap();
    j.record("s1", Event::Title { title: "Lost".into() }).unwrap();

    // The database never saw the session.
    assert_eq!(restore_into(&db, &j, "s1", false).unwrap(), Restored::Created { messages: 2 });
    let info = db.get_session("s1").unwrap().unwrap();
    assert_eq!((info.title.as_str(), info.source.as_str(), info.model.as_str()), ("Lost", "cli", "m1"));
    assert_eq!(db.load_messages("s1").unwrap(), vec![Message::user("a"), Message::assistant("b")]);
    assert_eq!(restore_into(&db, &j, "s1", false).unwrap(), Restored::Unchanged);

    // The database lost the last turn.
    j.record("s1", Event::Append { messages: vec![Message::user("c")] }).unwrap();
    assert_eq!(restore_into(&db, &j, "s1", false).unwrap(), Restored::Updated { messages: 1 });
    assert_eq!(db.load_messages("s1").unwrap().len(), 3);

    // The database moved on without the journal: left alone unless forced.
    db.append_messages("s1", &[Message::assistant("elsewhere")]).unwrap();
    assert_eq!(restore_into(&db, &j, "s1", false).unwrap(), Restored::Diverged);
    assert_eq!(db.load_messages("s1").unwrap().len(), 4);
    assert_eq!(restore_into(&db, &j, "s1", true).unwrap(), Restored::Updated { messages: 3 });
    assert_eq!(db.load_messages("s1").unwrap().len(), 3);

    assert_eq!(restore_into(&db, &j, "nothing", false).unwrap(), Restored::Empty);
}
