use super::*;

#[tokio::test]
async fn runtime_turn_new_and_history() {
    let h = harness();
    let provider = Scripted::named("test", vec![Step::Reply(text("first answer"))], Some("later answer"));
    let rt = h.runtime(QUIET, provider);
    let outcome = rt.run_turn("hello".into(), EventSink::none()).await.unwrap();
    assert_eq!(outcome.final_text, "first answer");
    assert!(!rt.title().is_empty());
    let history = rt.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].text(), "hello");
    let first = rt.session_id();

    let r = rt.slash("/new").await;
    assert_eq!(r.action, Some(SlashAction::NewSession));
    assert_ne!(rt.session_id(), first);
    assert_eq!(rt.title(), "");
    assert!(rt.history().is_empty());

    // Resume the first session by id prefix.
    let r = rt.slash(&format!("/resume {}", &first[..first.len() - 2])).await;
    assert_eq!(r.action, Some(SlashAction::Resumed), "{}", r.text);
    assert_eq!(rt.session_id(), first);
    assert_eq!(rt.history().len(), 2);
}

#[tokio::test]
async fn slash_undo_retry_title_and_unknown() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("an answer"));
    let rt = h.runtime(QUIET, provider);
    assert_eq!(rt.slash("/undo").await.text, "Nothing to undo.");
    rt.run_turn("question one".into(), EventSink::none()).await.unwrap();
    let r = rt.slash("/retry").await;
    assert_eq!(r.action, Some(SlashAction::Submit("question one".into())));
    assert!(rt.history().is_empty());
    rt.run_turn("question two".into(), EventSink::none()).await.unwrap();
    let r = rt.slash("/title My session").await;
    assert_eq!(r.text, "Title set: My session");
    assert_eq!(rt.title(), "My session");
    assert_eq!(h.store.get_session(&rt.session_id()).unwrap().unwrap().title, "My session");
    let r = rt.slash("/frobnicate").await;
    assert!(r.is_error);
    assert_eq!(r.text, "Unknown command: /frobnicate. Type /help to list commands.");
    let r = rt.slash("/q").await;
    assert_eq!(r.action, Some(SlashAction::Quit));
    let r = rt.slash("/help").await;
    assert!(r.text.contains("/compress [focus]"));
    let r = rt.slash("/sessions").await;
    assert!(!r.data["sessions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn busy_runtime_refuses_most_commands() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let rt = h.runtime(QUIET, provider);
    let rt2 = rt.clone();
    let (sink, mut rx) = EventSink::channel();
    let task = tokio::spawn(async move { rt2.run_turn("long".into(), sink).await });
    loop {
        if let Some(AgentEvent::Delta { .. }) = rx.recv().await {
            break;
        }
    }
    assert!(rt.is_busy());
    let r = rt.slash("/model other").await;
    assert!(r.is_error);
    assert!(!r.text.starts_with("RpcError"));
    assert_eq!(
        r.text,
        "/model can't run while the agent is working. Wait for the turn to finish, or /stop it first."
    );
    assert!(rt.slash("/compress").await.is_error);
    assert!(!rt.slash("/help").await.is_error);
    assert!(!rt.slash("/status").await.is_error);
    assert!(!rt.slash("/usage").await.is_error);
    assert!(!rt.slash("/tasks").await.is_error);
    assert_eq!(rt.slash("/queue later please").await.action, Some(SlashAction::Queue("later please".into())));
    assert_eq!(rt.slash("/steer go left").await.action, Some(SlashAction::Queue("go left".into())));
    assert!(rt.run_turn("second".into(), EventSink::none()).await.is_err());
    let r = rt.slash("/stop").await;
    assert_eq!(r.action, Some(SlashAction::Stop));
    let outcome = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert!(outcome.interrupted);
    assert!(!rt.is_busy());
}

#[tokio::test]
async fn slash_branch_export_pin_and_copy() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("copy me"));
    let rt = h.runtime(QUIET, provider);
    rt.run_turn("hi".into(), EventSink::none()).await.unwrap();
    let original = rt.session_id();

    let r = rt.slash("/copy").await;
    assert_eq!(r.action, Some(SlashAction::Clipboard("copy me".into())));

    let r = rt.slash("/pin").await;
    assert!(r.text.contains("pinned"));
    assert!(h.store.get_session(&original).unwrap().unwrap().pinned);

    let out = h.paths.home.join("t.md");
    let r = rt.slash(&format!("/export {}", out.display())).await;
    assert!(!r.is_error, "{}", r.text);
    let md = std::fs::read_to_string(&out).unwrap();
    assert!(md.contains("## User") && md.contains("copy me"));
    assert!(rt.slash("/export x.txt").await.is_error);

    let r = rt.slash("/branch").await;
    assert_eq!(r.action, Some(SlashAction::Resumed), "{}", r.text);
    assert_ne!(rt.session_id(), original);
    assert_eq!(rt.history().len(), 2);
    let info = h.store.get_session(&rt.session_id()).unwrap().unwrap();
    assert_eq!(info.parent_id.as_deref(), Some(original.as_str()));
}

#[tokio::test]
async fn slash_model_mode_and_status() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("ok"));
    let rt = h.runtime(QUIET, provider);
    let r = rt.slash("/model").await;
    assert!(r.text.contains("test-model"));
    assert_eq!(r.data["current"], "test-model");
    let r = rt.slash("/model bigger-model").await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(rt.model(), "bigger-model");
    let r = rt.slash("/yolo").await;
    assert!(r.is_error && r.text.contains("--dangerously-skip-approvals"), "{}", r.text);
    assert!(!rt.yolo());
    let r = rt.slash("/mode bypass").await;
    assert!(r.is_error);
    assert_eq!(rt.mode(), PermissionMode::Normal);
    let r = rt.slash("/mode plan").await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(r.data["mode"], "plan");
    assert_eq!(rt.mode(), PermissionMode::Plan);
    assert_eq!(rt.cycle_mode(), PermissionMode::Auto);
    assert_eq!(rt.cycle_mode(), PermissionMode::Normal);
    assert!(rt.slash("/mode sideways").await.is_error);
    let r = rt.slash("/status").await;
    assert!(r.text.contains("bigger-model"));
    assert!(r.text.contains("mode normal"), "{}", r.text);
    assert_eq!(r.data["mode"], "normal");
    let r = rt.slash("/context").await;
    assert!(r.text.contains("Context window"));
}

#[tokio::test]
async fn image_attachments_ride_on_the_next_message() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("I see it"));
    let rt = h.runtime(QUIET, provider.clone());
    let png = h.paths.home.join("pic.png");
    std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0]).unwrap();
    let r = rt.slash(&format!("/image {}", png.display())).await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(rt.pending_image_count(), 1);
    rt.run_turn("what is this".into(), EventSink::none()).await.unwrap();
    assert_eq!(rt.pending_image_count(), 0);
    let req = provider.requests.lock().unwrap()[0].clone();
    let user = req.messages.iter().find(|m| m.role == Role::User).unwrap();
    let parts = user.parts.as_ref().expect("image parts");
    assert!(parts.iter().any(|p| p.to_string().contains("data:image/png;base64,")));
}

#[test]
fn every_python_command_is_present() {
    for name in [
        "new",
        "reset",
        "retry",
        "undo",
        "history",
        "title",
        "sessions",
        "resume",
        "branch",
        "queue",
        "export",
        "pin",
        "archive",
        "compress",
        "rollback",
        "checkpoints",
        "stop",
        "steer",
        "quit",
        "exit",
        "q",
        "model",
        "provider",
        "yolo",
        "config",
        "profile",
        "verbose",
        "tool_progress",
        "memory",
        "help",
        "?",
        "status",
        "context",
        "usage",
        "tasks",
        "copy",
        "image",
        "attach",
        "skills",
        "debug",
    ] {
        assert!(crate::slash::resolve(name).is_some(), "missing /{name}");
    }
    let busy: Vec<&str> = crate::slash::COMMANDS.iter().filter(|c| c.busy_allowed).map(|c| c.name).collect();
    assert_eq!(
        busy,
        vec!["queue", "stop", "steer", "goal", "quit", "clear", "mode", "help", "status", "usage", "tasks"]
    );
}

#[tokio::test]
async fn plan_mode_refuses_changing_tools_and_tells_the_model() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("c1", "write", json!({"tag": "a"})),
            ("c2", "sleep_read", json!({"ms": 1, "tag": "r"})),
        ])),
        Step::Reply(text("planned")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.set_mode_cell(Arc::new(clite_core::ModeCell::new(PermissionMode::Plan, false)));
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("change a"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "planned");
    let results: Vec<String> =
        agent.messages().iter().filter(|m| m.role == Role::Tool).map(|m| m.text().to_string()).collect();
    assert!(results[0].contains("plan"), "{}", results[0]);
    assert!(!results[1].contains("plan mode"), "{}", results[1]);
    let first = provider.requests.lock().unwrap()[0].clone();
    assert!(
        first.messages.iter().any(|m| m.text().contains("<mode-context>")),
        "the turn carries the plan note"
    );
    // Like recalled memory, the note rides on the stored message and is stripped for display.
    let user = agent.messages().into_iter().find(|m| m.role == Role::User).unwrap();
    assert_eq!(crate::memory::strip_turn_context(user.text()), "change a");
}

#[test]
fn plan_mode_keeps_the_computer_tool_for_screenshots() {
    // The gate refuses its input in plan mode; screenshots and the cursor still work.
    let tool = clite_tools::tools::computer::ComputerTool::native();
    assert!(crate::agent::allowed_in_plan(&tool));
}

// ── checkpoints and /rollback ───────────────────────────────────────────────────────────

#[tokio::test]
async fn rollback_undoes_the_file_tools_turn_by_turn() {
    let h = harness();
    let work = h._dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let file = work.join("a.txt");
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("w1", "write_file", json!({"path": "a.txt", "content": "one\n"}))])),
        Step::Reply(text("Created.")),
        Step::Reply(calls(&[(
            "p1",
            "patch",
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
        )])),
        Step::Reply(text("Patched.")),
    ]);
    let options = RuntimeOptions {
        paths: h.paths.clone(),
        config: config(GOAL_QUIET),
        platform: "cli".into(),
        provider: None,
        model: None,
        toolsets: None,
        cwd: Some(work.clone()),
        yolo: false,
        mode: None,
        resume: None,
        max_turns: None,
    };
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let builtin = clite_tools::builtin_tools();
    let tools: Vec<Arc<dyn Tool>> =
        builtin.into_iter().filter(|t| matches!(t.name(), "write_file" | "patch")).collect();
    let rt = Runtime::with_parts(
        options,
        Arc::new(ApproveAll),
        RuntimeParts {
            route: route("test"),
            provider,
            source,
            store: Some(h.store.clone() as Arc<dyn Store>),
            memory: None,
            tools,
        },
    )
    .unwrap();
    assert_eq!(rt.slash("/checkpoints").await.text, crate::slash::NO_CHECKPOINTS);
    rt.run_turn("make a.txt".into(), EventSink::none()).await.unwrap();
    rt.run_turn("change it".into(), EventSink::none()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n");
    let listing = rt.slash("/checkpoints").await.text;
    assert!(listing.contains("turn 1"), "{listing}");
    assert!(listing.contains(&format!("  created  {}", file.display())), "{listing}");
    assert!(listing.contains(&format!("  modified {}", file.display())), "{listing}");
    assert!(rt.slash("/rollback two").await.is_error);
    assert!(rt.slash("/rollback 0").await.is_error);
    let r = rt.slash("/rollback").await;
    assert_eq!(r.text, "Rolled back 1 turn: 1 file restored, 0 files removed.");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");
    let r = rt.slash("/rollback").await;
    assert_eq!(r.text, "Rolled back 1 turn: 0 files restored, 1 file removed.");
    assert!(!file.exists());
    assert_eq!(rt.slash("/rollback").await.text, crate::slash::NO_CHECKPOINTS);
}

#[tokio::test]
async fn usage_reports_the_estimated_cost_and_keeps_it_across_resume() {
    let h = harness();
    // USD per million tokens: each scripted reply reads 100 tokens and writes 10.
    let priced = format!("{QUIET}pricing:\n  overrides:\n    test-model: {{input: 1.0, output: 10.0}}\n");
    let provider = Scripted::named("test", vec![Step::Reply(text("one"))], Some("two"));
    let rt = h.runtime(&priced, provider);
    rt.run_turn("hello".into(), EventSink::none()).await.unwrap();
    let after_one = rt.cost_usd().unwrap();
    assert!(after_one >= 0.0002 - 1e-12, "{after_one}");
    let report = rt.run_turn_report("again".into(), EventSink::none()).await.unwrap();
    assert!((report.cost_usd.unwrap() - 0.0002).abs() < 1e-12, "{report:?}");
    let total = rt.cost_usd().unwrap();
    let r = rt.slash("/usage").await;
    assert!(
        r.text.contains(&format!("Estimated cost:     {}", clite_providers::format_cost(Some(total)))),
        "{}",
        r.text
    );
    assert!(r.text.contains("Model calls:"), "{}", r.text);
    assert!((r.data["estimated_cost_usd"].as_f64().unwrap() - total).abs() < 1e-12);

    let first = rt.session_id();
    rt.slash("/new").await;
    assert_eq!(rt.cost_usd(), None);
    rt.slash(&format!("/resume {first}")).await;
    assert!((rt.cost_usd().unwrap() - total).abs() < 1e-12);

    // An unpriced model: the cost is unknown, never zero.
    let h2 = harness();
    let rt2 = h2.runtime(QUIET, Scripted::named("test", vec![Step::Reply(text("x"))], None));
    rt2.run_turn("hello".into(), EventSink::none()).await.unwrap();
    assert_eq!(rt2.cost_usd(), None);
    let shown = rt2.slash("/usage").await.text;
    assert!(shown.contains("Estimated cost:     unknown"), "{shown}");
    assert!(shown.contains("Not in the cost:    test-model (no price known"), "{shown}");
}

#[tokio::test]
async fn slash_hosts_lists_the_inventory() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::named("test", vec![], Some("ok")));
    let r = rt.slash("/hosts").await;
    assert!(!r.is_error, "{}", r.text);
    assert!(r.text.contains("Terminal backend: local"), "{}", r.text);
    assert!(r.text.contains("No hosts configured"), "{}", r.text);
    assert_eq!(r.data["hosts"], serde_json::json!([]));
}
