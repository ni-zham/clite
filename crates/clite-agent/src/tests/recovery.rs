use super::*;

#[tokio::test]
async fn retryable_errors_are_retried_with_status() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::Http {
            status: 503,
            message: "busy".into(),
            retryable: true,
            retry_after: Some(0.01),
        }),
        Step::Reply(text("after retry")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "after retry");
    assert_eq!(provider.calls(), 2);
    let retries = statuses(&drain(&mut rx), StatusKind::Retry);
    assert_eq!(retries.len(), 1);
    assert!(retries[0].contains("retrying"), "{}", retries[0]);
}

#[tokio::test]
async fn exhausted_retries_fall_back_to_the_next_route() {
    let h = harness();
    let failing = || {
        Step::Fail(ProviderError::Http {
            status: 500,
            message: "down".into(),
            retryable: true,
            retry_after: Some(0.0),
        })
    };
    let primary = Scripted::new(vec![failing(), failing(), failing()]);
    let backup = Scripted::named("backup", vec![Step::Reply(text("from backup"))], None);
    let agent = h.agent(
        &format!("{QUIET}agent:\n  api_max_retries: 1\n"),
        primary.clone(),
        vec![(route("backup"), backup.clone())],
    );
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "from backup");
    assert_eq!(primary.calls(), 2);
    assert_eq!(backup.calls(), 1);
    let events = drain(&mut rx);
    let fallback = statuses(&events, StatusKind::Fallback);
    assert_eq!(fallback.len(), 1);
    assert!(fallback[0].contains("backup-model"), "{}", fallback[0]);
}

#[tokio::test]
async fn non_retryable_errors_end_the_turn() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Fail(ProviderError::Http {
        status: 401,
        message: "bad key".into(),
        retryable: false,
        retry_after: None,
    })]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    assert!(!report.completed);
    assert!(report.error.as_deref().unwrap_or("").contains("bad key"), "{report:?}");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn a_failed_call_never_repeats_an_oauth_token() {
    let token = "fake-agent-oauth-token-not-real";
    clite_core::credentials::register(token);
    let h = harness();
    let provider = Scripted::new(vec![Step::Fail(ProviderError::Http {
        status: 401,
        message: format!(
            "token {token} expired (sent Authorization: Bearer fake-other-bearer-value-not-real)"
        ),
        retryable: false,
        retry_after: None,
    })]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    let error = report.error.clone().unwrap_or_default();
    assert!(error.contains("token [REDACTED] expired"), "{report:?}");
    assert!(!error.contains("fake-other-bearer-value-not-real"), "{report:?}");
    assert!(!report.final_text.contains(token), "{report:?}");
    clite_core::credentials::unregister(token);
}

#[tokio::test]
async fn empty_responses_are_retried() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("")), Step::Reply(text("real answer"))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "real answer");
    assert_eq!(provider.calls(), 2);
}

#[tokio::test]
async fn length_cut_asks_for_a_continuation_with_a_warning() {
    let h = harness();
    let mut cut = text("first half ");
    cut.finish_reason = FinishReason::Length;
    let provider = Scripted::new(vec![Step::Reply(cut), Step::Reply(text("second half"))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("long"), sink).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(provider.calls(), 2);
    assert!(!statuses(&drain(&mut rx), StatusKind::Warning).is_empty());
    assert!(report.final_text.contains("second half"));
}

#[tokio::test]
async fn context_too_long_compresses_and_retries() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::ContextTooLong("prompt is too long".into())),
        Step::Reply(text("## Goal\nsummary of the middle")),
        Step::Reply(text("answer after compression")),
    ]);
    let agent = h.agent(SMALL_PROTECT, provider.clone(), vec![]);
    seed(&agent, 8);
    let before = agent.message_count();
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("next"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "answer after compression");
    assert!(agent.message_count() < before);
    assert_eq!(agent.compression_count(), 1);
    let events = drain(&mut rx);
    assert!(!statuses(&events, StatusKind::Compressing).is_empty());
    assert!(!statuses(&events, StatusKind::Compressed).is_empty());
    // The store holds the compressed transcript.
    assert_eq!(h.store.load_messages(&agent.session_id).unwrap().len(), agent.message_count());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn messages_appended_during_compression_survive() {
    let h = harness();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::new(vec![Step::Gate(gate.clone(), text("## Goal\nthe summary"))]);
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.compress_between_turns(None).await });
    // Wait until the summary request is in flight, then append.
    tokio::time::sleep(Duration::from_millis(50)).await;
    agent.append_message(Message::user("arrived while compressing"));
    gate.notify_one();
    let result = task.await.unwrap();
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    let messages = agent.messages();
    assert_eq!(messages.last().unwrap().text(), "arrived while compressing");
    assert!(messages.iter().any(|m| m.text().contains("the summary")));
}

#[tokio::test]
async fn compression_with_protect_last_zero_does_not_panic() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("## Goal\nsummary"));
    let agent = h.agent(
        "memory:\n  memory_enabled: false\ncompression:\n  protect_first_n: 1\n  protect_last_n: 0\n",
        provider,
        vec![],
    );
    seed(&agent, 5);
    let result = agent.compress_between_turns(None).await;
    assert!(matches!(result, Compression::Changed { .. } | Compression::Nothing), "{result:?}");
}

#[tokio::test]
async fn compress_refuses_while_a_turn_runs() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    agent.try_begin_turn();
    assert!(matches!(agent.compress_between_turns(None).await, Compression::Busy));
    agent.end_turn();
}

// ── a process that died in the middle of a turn ─────────────────────────────────────────

/// Every tool result comes directly after the message that made the call, as providers demand.
fn assert_results_follow_calls(messages: &[Message]) {
    for (i, m) in messages.iter().enumerate().filter(|(_, m)| !m.tool_calls.is_empty()) {
        let mut called: Vec<&str> = m.tool_calls.iter().map(|c| c.id.as_str()).collect();
        let mut next: Vec<&str> = messages[i + 1..]
            .iter()
            .take_while(|r| r.role == Role::Tool)
            .filter_map(|r| r.tool_call_id.as_deref())
            .collect();
        called.sort_unstable();
        next.sort_unstable();
        assert_eq!(next, called, "{messages:?}");
    }
}

#[tokio::test]
async fn a_call_cut_off_by_a_crash_is_answered_before_the_conversation_goes_on() {
    for between_turns in [false, true] {
        let h = harness();
        // What a process leaves behind that died while the second of two tools ran.
        let tool_calls = calls(&[("c1", "write", json!({})), ("c2", "write", json!({}))]).tool_calls;
        let cut_off = Message { tool_calls, ..Message::assistant("") };
        h.store.create_session("s1", "cli", "test-model", None).unwrap();
        h.store
            .append_messages(
                "s1",
                &[Message::user("save both"), cut_off, Message::tool_result("c1", "write", "{\"ok\": 1}")],
            )
            .unwrap();

        let provider = Scripted::named("test", vec![], Some("ok"));
        let source =
            Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
        let agent =
            Agent::new(h.setup(config(QUIET), source), Some("s1".into()), route("test"), provider.clone());
        if between_turns {
            assert!(agent.append_between_turns(Message::assistant("Shall I go on?")));
        }
        for text in ["go on", "and now?"] {
            assert!(agent.try_begin_turn());
            let report = agent.run_turn(Message::user(text), EventSink::none()).await;
            agent.end_turn();
            assert!(report.completed, "{report:?}");
        }
        for request in provider.requests.lock().unwrap().iter() {
            assert_results_follow_calls(&request.messages);
        }
        let stored = h.store.load_messages("s1").unwrap();
        assert_results_follow_calls(&stored);
        // The tool may have run: the model must not read that it did not.
        assert_eq!(stored[3].tool_call_id.as_deref(), Some("c2"));
        assert!(stored[3].text().contains("may have"), "{}", stored[3].text());
    }
}
