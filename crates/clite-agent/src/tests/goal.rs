use super::*;

#[tokio::test]
async fn goal_keeps_working_until_the_checker_says_done() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "echo", json!({"text": "step"}))])),
        Step::Reply(text("Half way.")),
        Step::Reply(text("CONTINUE the tests")),
        Step::Reply(text("All done, tests pass.")),
        Step::Reply(text("DONE tests pass")),
    ]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    let r = rt.slash("/goal make the tests pass").await;
    assert_eq!(r.action, Some(SlashAction::Submit("make the tests pass".into())));
    assert_eq!(rt.goal().unwrap().target, "make the tests pass");
    let SlashAction::Submit(input) = r.action.unwrap() else { unreachable!() };
    let (sink, mut rx) = EventSink::channel();
    let outcome = rt.run_turn(input, sink).await.unwrap();
    assert_eq!(outcome.final_text, "All done, tests pass.");
    assert!(rt.goal().is_none());
    let notes = statuses(&drain(&mut rx), StatusKind::Goal);
    assert_eq!(
        notes,
        vec!["Goal turn 1 of 20: still missing the tests", "Goal met after 2 turns: tests pass"]
    );
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    // The first turn carries the goal note; the checker sees the goal and the work.
    assert!(
        requests[0].messages.iter().any(|m| m.text().contains("goal for this session: make the tests pass"))
    );
    let check = requests[2].messages[0].text().to_string();
    assert!(check.contains("<goal>\nmake the tests pass\n</goal>"));
    assert!(check.contains("- echo {\"text\":\"step\"}"));
    assert!(check.contains("Half way."));
    // The follow-up note is internal: the transcript shows the user's words and the answers.
    let history: Vec<String> =
        rt.history().iter().filter(|m| m.role == Role::User).map(|m| m.text().to_string()).collect();
    assert_eq!(history, vec!["make the tests pass"]);
    assert!(outcome.usage.input_tokens >= 500);
}

#[tokio::test]
async fn the_checker_sees_the_work_of_a_turn_that_was_compressed() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Fail(ProviderError::ContextTooLong("prompt is too long".into())),
        Step::Reply(text("## Goal\nthe summary")),
        Step::Reply(text("Done.")),
        Step::Reply(text("DONE it is written")),
    ]);
    let rt = h.runtime(&format!("{SMALL_PROTECT}title:\n  enabled: false\n"), provider.clone());
    seed(&rt.agent(), 6);
    rt.slash("/goal write a").await;
    let outcome = rt.run_turn("write a".into(), EventSink::none()).await.unwrap();
    assert_eq!(outcome.final_text, "Done.", "{outcome:?}");
    let check = provider.requests.lock().unwrap()[4].messages[0].text().to_string();
    assert!(check.contains("- write {\"tag\":\"a\"}"), "{check}");
}

#[tokio::test]
async fn goal_waits_on_the_user_and_goes_on_after_the_answer() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(text("Which port should it listen on?")),
        Step::Reply(text("BLOCKED which port to use")),
        Step::Reply(text("Listening on 8080.")),
        Step::Reply(text("DONE the server runs")),
    ]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    rt.slash("/goal run the server").await;
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("run the server".into(), sink).await.unwrap();
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec!["Goal waiting on you: which port to use. Reply to go on, or /goal stop."]
    );
    assert_eq!(rt.goal().unwrap().blocked.as_deref(), Some("which port to use"));
    assert!(rt.slash("/goal").await.text.contains("Waiting on you: which port to use"));
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("8080".into(), sink).await.unwrap();
    assert_eq!(statuses(&drain(&mut rx), StatusKind::Goal), vec!["Goal met after 2 turns: the server runs"]);
    assert!(rt.goal().is_none());
}

#[tokio::test]
async fn goal_stops_at_the_turn_limit() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(text("one")),
        Step::Reply(text("CONTINUE more")),
        Step::Reply(text("two")),
        Step::Reply(text("CONTINUE still more")),
    ]);
    let rt = h.runtime(&format!("{GOAL_QUIET}goal:\n  max_turns: 2\n"), provider.clone());
    rt.slash("/goal finish").await;
    let (sink, mut rx) = EventSink::channel();
    let outcome = rt.run_turn("finish".into(), sink).await.unwrap();
    assert_eq!(outcome.final_text, "two");
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec![
            "Goal turn 1 of 2: still missing more",
            "Goal stopped at the turn limit (2, goal.max_turns). Still missing: still more",
        ]
    );
    assert!(rt.goal().is_none());
    assert_eq!(provider.calls(), 4);
}

#[tokio::test]
async fn goal_ends_when_the_checker_is_unclear() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("done?")), Step::Reply(text("Hmm, maybe."))]);
    let rt = h.runtime(GOAL_QUIET, provider);
    rt.slash("/goal x").await;
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("x".into(), sink).await.unwrap();
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec!["Goal stopped: the checker gave no clear answer. Send /goal x to try again."]
    );
    assert!(rt.goal().is_none());
}

#[tokio::test]
async fn interrupting_a_goal_ends_it() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    rt.slash("/goal long work").await;
    let rt2 = rt.clone();
    let (sink, mut rx) = EventSink::channel();
    let task = tokio::spawn(async move { rt2.run_turn("long work".into(), sink).await });
    loop {
        if let Some(AgentEvent::Delta { .. }) = rx.recv().await {
            break;
        }
    }
    assert_eq!(rt.slash("/stop").await.action, Some(SlashAction::Stop));
    let outcome = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert!(outcome.interrupted);
    assert_eq!(statuses(&drain(&mut rx), StatusKind::Goal), vec!["Goal stopped after 1 turn."]);
    assert!(rt.goal().is_none());
    // No checker call after the interrupt.
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn goal_slash_forms() {
    let h = harness();
    let rt = h.runtime(GOAL_QUIET, Scripted::new(vec![]));
    assert!(rt.slash("/goal").await.text.starts_with("No goal set."));
    assert_eq!(rt.slash("/goal stop").await.text, "No goal set.");
    let r = rt.slash("/goal list").await;
    assert!(r.is_error);
    assert_eq!(r.text, crate::slash::LONG_TERM_GOALS_LATER);
    assert!(rt.slash("/goal pause 3").await.is_error);
    assert!(rt.slash("/goals show 3").await.is_error);
    // A keyword followed by more words is a target.
    let r = rt.slash("/goal stop the flaky test").await;
    assert_eq!(r.action, Some(SlashAction::Submit("stop the flaky test".into())));
    let status = rt.slash("/goal").await;
    assert!(status.text.starts_with("Goal: stop the flaky test\nTurns: 0 of 20"));
    assert_eq!(status.data["max_turns"], 20);
    assert!(rt.slash("/status").await.text.contains("Goal:     stop the flaky test (0 turns so far)"));
    assert_eq!(rt.slash("/goal clear").await.text, "Goal cleared.");
    assert!(rt.goal().is_none());
}
