use super::*;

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
