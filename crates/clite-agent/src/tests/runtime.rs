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
    let r = rt.slash("/steer go left").await;
    assert!(r.action.is_none() && r.text.starts_with("Added: go left"), "{}", r.text);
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
    let report = agent.run_turn(Message::user("change a"), EventSink::none(), TurnControl::new()).await;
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

// ── one conversation, one thing at a time ───────────────────────────────────────────────

/// A turn of `rt` on a task of its own.
fn start(rt: &Arc<Runtime>, message: &str) -> tokio::task::JoinHandle<TurnReport> {
    let (rt, message) = (rt.clone(), message.to_string());
    tokio::spawn(async move { rt.run_turn_report(message, EventSink::none()).await.unwrap() })
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(5), "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_turn_waits_for_a_command_and_goes_on_with_what_it_left() {
    let h = harness();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::new(vec![
        Step::Gate(gate.clone(), text("## Goal\nthe summary")),
        Step::Reply(text("the answer")),
    ]);
    let rt = h.runtime(SMALL_PROTECT, provider.clone());
    seed(&rt.agent(), 6);
    let compress = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.slash("/compress").await })
    };
    until("the summary is asked for", || provider.calls() == 1).await;
    let turn = start(&rt, "and now?");
    until("the turn is taken", || rt.is_busy()).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(provider.calls(), 1, "the turn waits");
    gate.notify_one();
    let done = compress.await.unwrap();
    assert!(!done.is_error && done.text.starts_with("Compressed"), "{}", done.text);
    assert_eq!(turn.await.unwrap().final_text, "the answer");
    let asked = provider.requests.lock().unwrap()[1].clone();
    assert!(asked.messages.iter().any(|m| m.text().contains("the summary")), "{:?}", asked.messages);
    assert!(!asked.messages.iter().any(|m| m.text().starts_with("question 2 ")), "{:?}", asked.messages);
}

#[tokio::test]
async fn a_new_session_reaches_the_turn_that_waited_for_it() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::named("test", vec![], Some("hello")));
    rt.run_turn("first".into(), EventSink::none()).await.unwrap();
    let old = rt.agent();
    // What `/new` does, slowed down.
    let held = rt.hold_conversation().await.unwrap();
    let turn = start(&rt, "second");
    until("the turn is taken", || rt.is_busy()).await;
    rt.replace_agent(None);
    drop(held);
    assert!(turn.await.unwrap().completed);
    assert_eq!(old.message_count(), 2, "nothing more went into the old session");
    assert_eq!(rt.history().len(), 2);
    assert_eq!(rt.history()[0].text(), "second");
}

#[tokio::test]
async fn commands_wait_for_each_other_and_a_stop_reaches_a_turn_that_waits() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("unused"));
    let rt = h.runtime(QUIET, provider.clone());
    let held = rt.hold_conversation().await.unwrap();
    let new = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.slash("/new").await })
    };
    let turn = start(&rt, "look at this");
    until("the turn is taken", || rt.is_busy()).await;
    assert!(rt.steer("and this"));
    rt.interrupt();
    let report = turn.await.unwrap();
    assert!(report.interrupted && report.unread.is_empty(), "{report:?}");
    assert_eq!(provider.calls(), 0);
    assert!(!rt.is_busy());
    // Neither is lost: the model reads both with the next message.
    let added = |text| crate::messages::steer_note(text);
    assert_eq!(rt.agent().pending_notes(), vec![added("look at this"), added("and this")]);
    assert!(!new.is_finished());
    drop(held);
    assert_eq!(new.await.unwrap().action, Some(SlashAction::NewSession));
}

// ── what the user adds while a turn runs ────────────────────────────────────────────────

#[tokio::test]
async fn what_the_user_adds_while_the_answer_is_written_is_answered_too() {
    let h = harness();
    let gate = Arc::new(Notify::new());
    let provider =
        Scripted::new(vec![Step::Gate(gate.clone(), text("Blue.")), Step::Reply(text("Green, then."))]);
    let rt = h.runtime(QUIET, provider.clone());
    let turn = start(&rt, "which colour?");
    until("the model is asked", || provider.calls() == 1).await;
    assert!(!rt.slash("/steer not blue").await.is_error);
    gate.notify_one();
    let report = turn.await.unwrap();
    assert_eq!(report.final_text, "Blue.\n\nGreen, then.");
    assert!(report.completed && report.unread.is_empty(), "{report:?}");
    let asked = provider.requests.lock().unwrap()[1].clone();
    let last: Vec<&str> = asked.messages.iter().rev().take(2).map(|m| m.text()).collect();
    assert_eq!(last, vec!["[The user adds, while you work: not blue]", "Blue."]);
    // The note is not something the user sees as a message.
    assert_eq!(rt.history().iter().filter(|m| m.role == Role::User).count(), 1);
    assert!(!rt.steer("too late"), "no turn runs");
}

#[tokio::test]
async fn what_comes_as_the_turn_ends_is_handed_back() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::named("test", vec![], Some("done")));
    let late = Arc::downgrade(&rt);
    // Fires once the answer is there, just before the turn is over.
    clite_core::hooks::bus_for(&h.paths.home)
        .register(
            "post_llm_call",
            "test-plugin",
            "observer",
            Arc::new(move |_| {
                if let Some(rt) = late.upgrade() {
                    assert!(rt.steer("one more thing"));
                }
                Ok(None)
            }),
        )
        .unwrap();
    let report = rt.run_turn_report("work".into(), EventSink::none()).await.unwrap();
    assert!(report.completed);
    assert_eq!(report.unread, vec!["one more thing"]);
    assert!(rt.agent().pending_notes().is_empty(), "it is not told twice");
}

#[tokio::test]
async fn a_mode_that_is_switched_back_leaves_no_note() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "sleep_read", json!({"ms": 150, "tag": "r"}))])),
        Step::Reply(text("one")),
        Step::Reply(text("two")),
        Step::Reply(calls(&[("c2", "sleep_read", json!({"ms": 150, "tag": "r"}))])),
        Step::Reply(text("three")),
    ]);
    let rt = h.runtime(QUIET, provider.clone());
    let notes = |request: usize| -> Vec<String> {
        let asked = provider.requests.lock().unwrap()[request].clone();
        asked.messages.iter().map(|m| m.text()).filter(|t| t.contains("mode")).map(str::to_string).collect()
    };
    // Switched to plan and back while a tool runs: the model has nothing to know.
    let turn = start(&rt, "look");
    until("the first call", || provider.calls() == 1).await;
    rt.set_mode(PermissionMode::Plan).unwrap();
    rt.set_mode(PermissionMode::Normal).unwrap();
    turn.await.unwrap();
    assert!(notes(1)[1..].is_empty(), "{:?}", notes(1));
    // Switched while no turn runs, and back again before the next one.
    rt.set_mode(PermissionMode::Plan).unwrap();
    rt.set_mode(PermissionMode::Normal).unwrap();
    rt.run_turn("and now".into(), EventSink::none()).await.unwrap();
    assert!(notes(2)[1..].is_empty(), "{:?}", notes(2));
    // A switch that stays is told before the next call, and is not shown as the user's words.
    let turn = start(&rt, "again");
    until("the fourth call", || provider.calls() == 4).await;
    rt.set_mode(PermissionMode::Plan).unwrap();
    turn.await.unwrap();
    assert!(notes(4).last().unwrap().starts_with("[Plan mode is on."), "{:?}", notes(4));
    let users: Vec<String> =
        rt.history().iter().filter(|m| m.role == Role::User).map(|m| m.text().to_string()).collect();
    assert_eq!(users, vec!["look", "and now", "again"]);
}

#[tokio::test]
async fn a_turn_after_plan_mode_knows_that_it_is_over() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("ok"));
    let rt = h.runtime(QUIET, provider.clone());
    rt.set_mode(PermissionMode::Plan).unwrap();
    rt.run_turn("plan it".into(), EventSink::none()).await.unwrap();
    rt.set_mode(PermissionMode::Normal).unwrap();
    rt.run_turn("go".into(), EventSink::none()).await.unwrap();
    rt.run_turn("more".into(), EventSink::none()).await.unwrap();
    let asked = provider.requests.lock().unwrap()[2].clone();
    let user: Vec<&str> = asked.messages.iter().filter(|m| m.role == Role::User).map(|m| m.text()).collect();
    assert!(user[0].contains("Plan mode is on."), "{user:?}");
    assert!(user[1].contains("switched to normal mode"), "{user:?}");
    assert_eq!(user[2], "more");
    assert_eq!(rt.history()[2].text(), "go");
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

#[test]
fn out_of_the_box_nothing_asks_and_c_lite_starts_in_auto_mode() {
    use clite_core::PermissionMode;
    // The owner's rule (2026-12-28, "lepas semua approval"): out of the box nothing is asked,
    // and every surface starts in auto mode, so no session has to press Shift+Tab first.
    let defaults = Config::default();
    assert_eq!(defaults.get_str("approvals.ask"), "none");
    assert_eq!(defaults.get_str("approvals.mode"), "auto");
    assert!(defaults.get_str("approvals.edits").is_empty());
    assert_eq!(PermissionMode::from_setting(&defaults.get_str("approvals.mode")), PermissionMode::Auto);
    assert!(crate::runtime::mode_hint(&defaults, PermissionMode::Auto).is_none());
    // A config that asks about everything gets a hint when auto mode comes on, and is left as it is.
    let all = config("approvals:\n  ask: all\n  edits: all\n");
    let hint = crate::runtime::mode_hint(&all, PermissionMode::Auto).unwrap();
    assert!(hint.contains("approvals.ask and approvals.edits"), "{hint}");
    assert!(crate::runtime::mode_hint(&all, PermissionMode::Normal).is_none());
}

#[tokio::test]
async fn a_runtime_with_the_built_in_settings_starts_in_auto_mode() {
    let h = harness();
    let rt = h.runtime_with(Config::from_yaml(QUIET).unwrap(), Scripted::named("test", vec![], Some("ok")));
    assert_eq!(rt.mode(), clite_core::PermissionMode::Auto);
    // A config that names another start mode keeps it.
    let rt = h.runtime_with(
        Config::from_yaml("approvals:\n  mode: normal\n").unwrap(),
        Scripted::named("test", vec![], Some("ok")),
    );
    assert_eq!(rt.mode(), clite_core::PermissionMode::Normal);
}

#[tokio::test]
async fn slash_backup_restores_only_once_the_user_says_yes() {
    use clite_backup::testing::{fake_drive, sign_in};
    use clite_tools::environments::credentials::{MemoryKeyring, Secret, set_keyring_backend};
    set_keyring_backend(Arc::new(MemoryKeyring::new()));
    let h = harness();
    let (base, drive) = fake_drive().await;
    let yaml = format!("{QUIET}{}", clite_backup::testing::config_yaml(&base));
    let rt = h.runtime(&yaml, Scripted::new(vec![]));

    // Not signed in yet: the menu, and a plain way to sign in.
    let r = rt.slash("/backup").await;
    assert!(
        !r.is_error && r.text.contains("Signed in      no") && r.text.contains("/backup restore <n> --yes"),
        "{}",
        r.text
    );
    assert_eq!(r.data["signed_in"], false);
    let r = rt.slash("/backup now").await;
    assert!(r.is_error && r.text.contains("clite-rust backup login"), "{}", r.text);
    assert!(rt.slash("/backup frobnicate").await.is_error);
    assert!(rt.slash("/backup restore").await.text.contains("Usage"));
    assert!(rt.slash("/help").await.text.contains("/backup"));

    sign_in(&h.paths.home);
    clite_backup::save_passphrase(&Secret::new("a passphrase long enough".into())).unwrap();
    std::fs::write(h.paths.config_file(), "model:\n  provider: deepseek\n").unwrap();
    std::fs::write(h.paths.env_file(), "DEEPSEEK_API_KEY=sk-before-the-backup\n").unwrap();
    let r = rt.slash("/backup now").await;
    assert!(!r.is_error && r.text.contains(".env sealed with your passphrase (1 keys)"), "{}", r.text);
    assert_eq!(drive.lock().unwrap().contents.len(), 1);
    let r = rt.slash("/backup list").await;
    assert!(r.text.contains(" 1. ") && r.data["backups"].as_array().unwrap().len() == 1, "{}", r.text);

    std::fs::write(h.paths.config_file(), "model:\n  provider: openai\n").unwrap();
    std::fs::write(h.paths.env_file(), "DEEPSEEK_API_KEY=sk-changed-since\n").unwrap();
    let r = rt.slash("/backup restore 1").await;
    assert!(r.text.contains("replaced") && r.text.contains("Nothing was written"), "{}", r.text);
    assert_eq!(std::fs::read_to_string(h.paths.config_file()).unwrap(), "model:\n  provider: openai\n");

    let r = rt.slash("/backup restore 1 --yes").await;
    assert!(!r.is_error && r.text.contains("Restored") && r.text.contains("kept in"), "{}", r.text);
    assert_eq!(std::fs::read_to_string(h.paths.config_file()).unwrap(), "model:\n  provider: deepseek\n");
    assert_eq!(h.paths.secret("DEEPSEEK_API_KEY").as_deref(), Some("sk-before-the-backup"));
    assert!(rt.slash("/backup restore 1").await.text.contains("nothing to restore"));
    assert!(rt.slash("/backup logout").await.text.contains("Signed out"));
}
