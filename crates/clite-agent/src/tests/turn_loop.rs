use super::*;

#[tokio::test]
async fn plain_answer_streams_persists_and_titles() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("Hello there."))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    assert!(agent.try_begin_turn());
    let report = agent.run_turn(Message::user("say hello to the team"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "Hello there.");
    let events = drain(&mut rx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Step { iteration: 1 })));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Delta { text } if text == "Hello there.")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage { .. })));
    assert_eq!(statuses(&events, StatusKind::Title).len(), 1);
    assert!(!agent.title().is_empty());

    // The request carries the system prompt and the tool schemas.
    let req = provider.requests.lock().unwrap()[0].clone();
    assert_eq!(req.messages[0].role, Role::System);
    assert!(req.tools.iter().any(|t| t.name == "sleep_read"));
    assert!(req.tools.iter().any(|t| t.name == "session_search"));

    // Persisted: user + assistant, with the title.
    let stored = h.store.load_messages(&agent.session_id).unwrap();
    assert_eq!(stored.iter().map(|m| m.role).collect::<Vec<_>>(), vec![Role::User, Role::Assistant]);
    let info = h.store.get_session(&agent.session_id).unwrap().unwrap();
    assert_eq!(info.title, agent.title());
    assert_eq!(info.source, "cli");
}

#[tokio::test]
async fn tool_calls_loop_until_a_final_answer() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("write a"), sink).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(report.final_text, "done");
    assert_eq!(report.api_calls, 2);
    let roles: Vec<Role> = agent.messages().iter().map(|m| m.role).collect();
    assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::Assistant]);
    let events = drain(&mut rx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { name, .. } if name == "write")));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolComplete { result, .. } if result.contains("\"ok\"")))
    );
    // The second request sees the tool result.
    let second = provider.requests.lock().unwrap()[1].clone();
    assert!(second.messages.iter().any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c1")));
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn read_only_tools_run_in_parallel_and_keep_order() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("a", "sleep_read", json!({"ms": 300, "tag": "slow"})),
            ("b", "sleep_read", json!({"ms": 10, "tag": "fast"})),
            ("c", "sleep_read", json!({"ms": 150, "tag": "mid"})),
        ])),
        Step::Reply(text("ok")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let started = Instant::now();
    let report = agent.run_turn(Message::user("read"), EventSink::none()).await;
    agent.end_turn();
    assert!(report.completed);
    assert!(started.elapsed() < Duration::from_millis(440), "ran sequentially: {:?}", started.elapsed());
    assert_eq!(*h.done.lock().unwrap(), vec!["fast", "mid", "slow"]);
    let ids: Vec<String> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn mixed_batches_run_sequentially_in_order() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("a", "sleep_read", json!({"ms": 80, "tag": "r1"})),
            ("b", "write", json!({"tag": "w1"})),
            ("c", "sleep_read", json!({"ms": 1, "tag": "r2"})),
        ])),
        Step::Reply(text("ok")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    agent.run_turn(Message::user("go"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(*h.done.lock().unwrap(), vec!["r1", "w1", "r2"]);
}

#[tokio::test]
async fn bad_calls_are_answered_with_errors() {
    let h = harness();
    let mut response = calls(&[("a", "nope", json!({})), ("b", "write", json!({"tag": "x"}))]);
    response.tool_calls[1].arguments = "{not json".into();
    response.tool_calls.push(ToolCall {
        id: "c".into(),
        name: "write".into(),
        arguments: "{\"ta".into(),
        cut_off: true,
    });
    let provider = Scripted::new(vec![Step::Reply(response), Step::Reply(text("recovered"))]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("go"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "recovered");
    let results: Vec<String> =
        agent.messages().iter().filter(|m| m.role == Role::Tool).map(|m| m.text().to_string()).collect();
    assert_eq!(results.len(), 3);
    assert!(results[0].contains("Unknown tool: nope"), "{}", results[0]);
    assert!(results[1].contains("error"), "{}", results[1]);
    assert!(results[2].contains("error"), "{}", results[2]);
    assert!(h.done.lock().unwrap().is_empty());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn max_turns_stops_the_loop() {
    let h = harness();
    let looping: Vec<Step> = (0..10)
        .map(|i| Step::Reply(calls(&[(&format!("c{i}"), "write", json!({"tag": i.to_string()}))])))
        .collect();
    let provider = Scripted::named("test", looping, Some("wrapped up"));
    let agent = h.agent(&format!("{QUIET}agent:\n  max_turns: 3\n"), provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("loop"), EventSink::none()).await;
    agent.end_turn();
    assert!(provider.calls() <= 5, "{} calls", provider.calls());
    assert!(!report.final_text.is_empty());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn interrupt_mid_tool_answers_every_call() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(calls(&[
        ("a", "hang", json!({})),
        ("b", "write", json!({"tag": "never"})),
    ]))]);
    let agent = h.agent(QUIET, provider, vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.run_turn(Message::user("hang"), sink).await });
    loop {
        match rx.recv().await {
            Some(AgentEvent::ToolStart { name, .. }) if name == "hang" => break,
            Some(_) => {}
            None => panic!("turn ended before the tool started"),
        }
    }
    agent.interrupt();
    let report = tokio::time::timeout(Duration::from_secs(5), task).await.expect("interrupt hung").unwrap();
    agent.end_turn();
    assert!(report.interrupted);
    assert!(!report.completed);
    let messages = agent.messages();
    assert_paired(&messages);
    assert!(h.done.lock().unwrap().is_empty(), "the second call must not run after the interrupt");
    // The next turn works.
    assert!(agent.try_begin_turn());
    agent.end_turn();
}

#[tokio::test]
async fn interrupt_mid_stream_keeps_history_consistent() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang, Step::Reply(text("second answer"))]);
    let agent = h.agent(QUIET, provider, vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.run_turn(Message::user("first"), sink).await });
    loop {
        match rx.recv().await {
            Some(AgentEvent::Delta { .. }) => break,
            Some(_) => {}
            None => panic!("no delta"),
        }
    }
    agent.interrupt();
    let report = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    agent.end_turn();
    assert!(report.interrupted);
    let messages = agent.messages();
    assert_eq!(messages[0].role, Role::User);
    assert_paired(&messages);
    // A new turn after the interrupt runs normally.
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("again"), EventSink::none()).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(report.final_text, "second answer");
}

#[tokio::test]
async fn vision_analyze_asks_the_helper_model_and_returns_only_its_text() {
    let h = harness();
    std::fs::write(h.paths.home.join("pic.png"), b"\x89PNG\r\n\x1a\nfake-pixels").unwrap();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "vision_analyze", json!({"path": "pic.png", "prompt": "what colour?"}))])),
        Step::Reply(text("  a red square  ")),
        Step::Reply(text("It is red.")),
    ]);
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(clite_tools::media::vision::VisionAnalyzeTool));
    let agent = Agent::new(setup, None, route("test"), provider.clone());
    let (sink, _rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("look at pic.png"), sink).await;
    agent.end_turn();
    assert_eq!(report.final_text, "It is red.");
    let requests = provider.requests.lock().unwrap().clone();
    // The helper request carries the picture and the question, and no tools.
    let helper = &requests[1];
    assert!(helper.tools.is_empty());
    let parts = helper.messages[0].parts.clone().unwrap();
    assert_eq!(parts[0]["text"], "what colour?");
    assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    // The main model sees only the helper's words.
    let tool = requests[2].messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let content = tool.content.clone().unwrap();
    assert!(content.contains("a red square"), "{content}");
    assert!(tool.parts.is_none());

    // A missing file and a non-image are reported, not sent.
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("c1", "vision_analyze", json!({"path": "missing.png"})),
            ("c2", "vision_analyze", json!({"path": "notes.txt"})),
            ("c3", "vision_analyze", json!({"path": ""})),
        ])),
        Step::Reply(text("ok")),
    ]);
    std::fs::write(h.paths.home.join("notes.txt"), "words").unwrap();
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(clite_tools::media::vision::VisionAnalyzeTool));
    let agent = Agent::new(setup, None, route("test"), provider.clone());
    let (sink, _rx) = EventSink::channel();
    agent.try_begin_turn();
    agent.run_turn(Message::user("look"), sink).await;
    agent.end_turn();
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "no helper request for a bad path");
    let results: Vec<String> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.clone().unwrap_or_default())
        .collect();
    assert!(results[0].contains("missing.png"), "{results:?}");
    assert!(results[1].contains("not an image"), "{results:?}");
    assert!(results[2].contains("path is required"), "{results:?}");
}

/// Whether a process whose command line holds `marker` is alive (not a zombie).
#[cfg(target_os = "linux")]
fn runs(marker: &str) -> bool {
    std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
        let line = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
        String::from_utf8_lossy(&line).replace('\0', " ").contains(marker)
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_interrupt_ends_the_command_that_runs() {
    // Several rounds: whether the command was told to stop used to be a matter of luck.
    let mut left = 0;
    for round in 0..12 {
        let h = harness();
        let marker = format!("sleep 73{:02}.{}", round, std::process::id());
        let provider = Scripted::new(vec![Step::Reply(calls(&[(
            "c1",
            "terminal",
            json!({"command": format!("echo begun; {marker}")}),
        )]))]);
        let source =
            Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
        let mut setup = h.setup(config(QUIET), source);
        setup.tools = clite_tools::builtin_tools();
        let agent = Agent::new(setup, None, route("test"), provider);
        assert!(agent.try_begin_turn());
        let turn = {
            let agent = agent.clone();
            tokio::spawn(async move { agent.run_turn(Message::user("go"), EventSink::none()).await })
        };
        let begun = Instant::now();
        while !runs(&marker) {
            assert!(begun.elapsed() < Duration::from_secs(10), "the command never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        agent.interrupt();
        let report = tokio::time::timeout(Duration::from_secs(10), turn).await.unwrap().unwrap();
        agent.end_turn();
        assert!(report.interrupted, "{report:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        if runs(&marker) {
            left += 1;
            let _ = std::process::Command::new("pkill").args(["-f", &marker]).status();
        }
    }
    assert_eq!(left, 0, "commands still running after the interrupt");
}
