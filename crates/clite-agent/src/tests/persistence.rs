use super::*;

#[tokio::test]
async fn a_message_between_turns_waits_for_no_turn_and_can_be_taken_back() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::new(vec![Step::Hang]));
    let (sink, mut rx) = EventSink::channel();
    let rt2 = rt.clone();
    let turn = tokio::spawn(async move { rt2.run_turn("hang".into(), sink).await });
    while !matches!(rx.recv().await, Some(AgentEvent::Delta { .. })) {}
    assert!(!rt.append_between_turns(Message::assistant("Mau dilanjutkan?")), "a turn is running");
    assert!(!rt.retract_last_assistant("Mau dilanjutkan?"));
    rt.interrupt();
    turn.await.unwrap().unwrap();

    assert!(!rt.slash("/new").await.is_error);
    let agent = rt.agent();
    assert!(rt.append_between_turns(Message::assistant("Mau dilanjutkan?")));
    assert!(agent.session_ready(), "the session is stored before its first turn");
    assert_eq!(agent.messages().last().map(|m| m.text().to_string()).as_deref(), Some("Mau dilanjutkan?"));
    assert!(!rt.is_busy());
    assert!(!rt.retract_last_assistant("something else"));
    assert!(rt.retract_last_assistant("Mau dilanjutkan?"));
    assert!(agent.messages().is_empty());
    assert!(!rt.retract_last_assistant("Mau dilanjutkan?"), "only once");
}

// ── automatic memory consolidation ──────────────────────────────────────────────────────

/// When the last consolidation pass on `paths` started, as stored in its session database.
fn last_consolidation_pass(paths: &Paths) -> Option<String> {
    clite_state::SessionDb::open(&paths.state_db())
        .ok()?
        .get_meta(clite_memory::consolidate::LAST_PASS_KEY)
        .ok()
        .flatten()
}

async fn wait_for_pass(paths: &Paths, after: Option<&str>) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = last_consolidation_pass(paths)
            && Some(v.as_str()) != after
        {
            return v;
        }
        assert!(Instant::now() < deadline, "no consolidation pass ran (last: {after:?})");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_new_session_and_a_finished_compression_consolidate_memory() {
    let h = harness();
    // The pass's own model is the mock provider; a tiny interval lets the second trigger run.
    let yaml = "model:\n  provider: mock\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n  \
                consolidation:\n    interval_seconds: 0.001\ncompression:\n  protect_first_n: 1\n  protect_last_n: 2\n";
    let provider = Scripted::named("test", vec![], Some("## Goal\nthe summary"));
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(yaml), source);
    setup.memory = Some(Arc::new(crate::memory::FileMemory::open(&h.paths.memories_dir(), 2200, 1375)));
    let agent = Agent::new(setup, None, route("test"), provider);
    assert!(last_consolidation_pass(&h.paths).is_none());
    agent.ensure_session();
    let first = wait_for_pass(&h.paths, None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    seed(&agent, 6);
    let result = agent.compress_now(None, "manual", &CancellationToken::new()).await;
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    wait_for_pass(&h.paths, Some(&first)).await;
}

#[tokio::test]
async fn no_consolidation_without_a_vault_or_when_switched_off() {
    let h = harness();
    // The harness agent has no memory files, so no vault: nothing is consolidated.
    let provider = Scripted::new(vec![]);
    let agent = h.agent("model:\n  provider: mock\n", provider, vec![]);
    agent.ensure_session();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(last_consolidation_pass(&h.paths).is_none());
    let off = Arc::new(config("memory:\n  consolidation:\n    enabled: false\n"));
    assert!(!crate::consolidation::trigger(&h.paths, &off, crate::consolidation::Trigger::SessionStart));
}

#[tokio::test]
async fn a_turn_is_written_to_the_durable_journal_before_the_store() {
    let h = harness();
    let journaled = crate::store::journaled(
        h.store.clone() as Arc<dyn Store>,
        &h.paths,
        &config("journal:\n  fsync: true\n"),
    );
    let provider = Scripted::new(vec![Step::Reply(text("Hello there."))]);
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.store = Some(journaled.clone());
    let agent = Agent::new(setup, None, route("test"), provider);
    let report =
        agent.run_turn(Message::user("say hello to the team"), EventSink::none(), TurnControl::new()).await;
    assert!(report.completed, "{report:?}");

    let journal = clite_state::journal::Journal::open(&h.paths.journal_dir(), true).unwrap();
    let replayed = journal.replay(&agent.session_id).unwrap();
    assert_eq!(replayed.damage, None);
    assert_eq!(replayed.source, "cli");
    assert_eq!(replayed.messages, h.store.load_messages(&agent.session_id).unwrap());
    assert_eq!(replayed.title.as_deref(), Some(agent.title().as_str()));

    // Deleting the session leaves no journal behind.
    assert!(journaled.delete_session(&agent.session_id).unwrap());
    assert!(journal.sessions().unwrap().is_empty());

    // Switched off, the store is handed back as it is.
    let plain = crate::store::journaled(
        h.store.clone() as Arc<dyn Store>,
        &h.paths,
        &config("journal:\n  enabled: false\n"),
    );
    assert!(Arc::ptr_eq(&plain, &(h.store.clone() as Arc<dyn Store>)));
}
