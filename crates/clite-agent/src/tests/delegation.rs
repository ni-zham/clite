use super::*;

#[tokio::test]
async fn delegation_runs_a_child_and_reports_progress() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("w", "write", json!({"tag": "child"}))])),
        Step::Reply(text("child finished")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let (sink, mut rx) = EventSink::channel();
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    ctx.events = sink;
    let result = delegator.delegate(2, "write the tag".into(), "".into(), vec![], &ctx).await;
    assert_eq!(result, Ok("child finished".to_string()));
    assert_eq!(*h.done.lock().unwrap(), vec!["child"]);
    let events = drain(&mut rx);
    let kinds: Vec<SubagentEvent> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { event, .. } => Some(*event),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        vec![SubagentEvent::Start, SubagentEvent::Tool, SubagentEvent::Text, SubagentEvent::Complete]
    );
    let payloads: Vec<&Value> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert!(payloads.iter().all(|p| p["index"] == 2), "every event carries the task's place");
    assert_eq!(payloads[2]["text"], "child finished");
    // The parent's history is untouched.
    assert_eq!(agent.message_count(), 0);
}

#[tokio::test]
async fn delegation_depth_limit() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("unused"));
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let child = agent.spawn_child(route("test"), provider, h.tools(), 5);
    assert_eq!(child.depth, 1);
    let delegator = AgentDelegator { parent: Arc::downgrade(&child) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    let result = delegator.delegate(0, "deeper".into(), "".into(), vec![], &ctx).await;
    let err = result.unwrap_err();
    assert!(err.contains("Delegation depth limit reached (1)"), "{err}");
}

#[tokio::test]
async fn interrupting_the_parent_cancels_the_child() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    let cancel = CancellationToken::new();
    ctx.cancel = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        delegator.delegate(0, "hang".into(), "".into(), vec![], &ctx),
    )
    .await
    .expect("child not cancelled");
    assert!(result.unwrap_err().contains("interrupted"));
}

#[tokio::test]
async fn background_delegation_returns_at_once_and_reports_as_a_note() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let results = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = results.clone();
    bus.register(
        "subagent_result",
        "test-plugin",
        "observer",
        Arc::new(move |args| {
            log.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::new(vec![
        Step::Gate(gate.clone(), calls(&[("w", "write", json!({"tag": "bg"}))])),
        Step::Reply(text("background finished")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let (sink, mut rx) = EventSink::channel();
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    ctx.events = sink;
    let id = delegator.delegate_background(0, "write in the back".into(), "".into(), vec![], &ctx).unwrap();
    assert_eq!(id.len(), 12);
    // It returned while the child still waits on its model.
    assert_eq!(agent.background_running(), 1);
    assert!(agent.pending_notes().is_empty());
    gate.notify_one();
    agent.wait_for_background(Duration::from_secs(5)).await;
    assert_eq!(*h.done.lock().unwrap(), vec!["bg"]);
    let notes = agent.pending_notes();
    assert_eq!(
        notes,
        vec!["[Background delegation finished] subagent 1 (write in the back) done: background finished"]
    );
    let results = results.lock().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["parent_session_id"], json!(agent.session_id));
    assert_eq!(results[0]["spawn_id"], json!(id));
    let report = &results[0]["report"];
    assert_eq!(report["status"], "completed");
    assert_eq!(report["summary"], "background finished");
    assert_eq!(report["goal"], "write in the back");
    assert_eq!(report["index"], 0);
    assert!(report["session_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(report.get("duration_seconds").is_some() && report.get("api_calls").is_some());
    let events = drain(&mut rx);
    let payloads: Vec<&Value> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert!(!payloads.is_empty());
    assert!(payloads.iter().all(|p| p["background"] == true && p["spawn_id"] == json!(id)));
}

#[tokio::test]
async fn interrupting_the_parent_stops_background_subagents() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    delegator.delegate_background(0, "hang".into(), "".into(), vec![], &ctx).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    agent.stop_background();
    agent.wait_for_background(Duration::from_secs(5)).await;
    assert_eq!(agent.background_running(), 0);
    let notes = agent.pending_notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("subagent 1 (hang) interrupted"), "{notes:?}");
}

#[tokio::test]
async fn a_turn_that_is_being_stopped_starts_no_background_subagent() {
    let h = harness();
    let agent = h.agent(QUIET, Scripted::new(vec![Step::Hang]), vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    // Stopped before the subagent is on the list of what the stop reaches.
    ctx.cancel.cancel();
    agent.stop_background();
    delegator.delegate_background(0, "hang".into(), "".into(), vec![], &ctx).unwrap();
    agent.wait_for_background(Duration::from_secs(5)).await;
    assert_eq!(agent.background_running(), 0, "it ran on");
}

#[tokio::test]
async fn background_delegation_respects_the_depth_limit() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("unused"));
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let child = agent.spawn_child(route("test"), provider, h.tools(), 5);
    let delegator = AgentDelegator { parent: Arc::downgrade(&child) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    let err = delegator.delegate_background(0, "deeper".into(), "".into(), vec![], &ctx).unwrap_err();
    assert!(err.contains("Delegation depth limit reached (1)"), "{err}");
    assert_eq!(child.background_running(), 0);
}
