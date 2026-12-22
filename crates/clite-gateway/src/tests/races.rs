//! What happens when things overlap: messages during a turn, a question nobody answers, a slow
//! chat, and a gateway that stops while there is something to do.

use super::*;
use crate::service::Service;

/// A command that has to be approved.
const RISKY: &str = r#"!terminal {"command": "rm -rf build"}"#;
const ASK: &str = r#"!clarify {"question": "Which branch?"}"#;

const NO_BUTTONS: fn() -> Arc<LocalAdapter> = || LocalAdapter::build(&["alice", "bob"], false, false);

async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn count(texts: &[String], needle: &str) -> usize {
    texts.iter().filter(|t| t.contains(needle)).count()
}

// ── questions ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_approval_nobody_gives_does_not_lock_the_chat() {
    let h = harness_with("approvals:\n  timeout: 1\n", LocalAdapter::new(&["alice"])).await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    h.local.inject("alice", RISKY);
    h.local.wait_for("The terminal tool returned", WAIT).await.expect("silence is a no");
    h.local.wait_for("Approval: no answer.", WAIT).await.expect("the question is closed");
    assert!(h.work.join("build").exists());
    let prompt = h.local.outbox().into_iter().find(|m| m.text == "Approval: no answer.").unwrap();
    assert!(prompt.buttons.unwrap().is_empty(), "it can not be answered any more");
    // The next message is a message again, not a bad answer to the old question.
    h.local.inject("alice", "hello");
    let texts = h.local.wait_for("You said: hello", WAIT).await.expect("an ordinary message");
    assert!(!has(&texts, "Please answer"), "{texts:?}");
}

#[tokio::test]
async fn stop_ends_a_turn_that_waits_for_an_answer() {
    let h = harness_with("", NO_BUTTONS()).await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    for (n, (question, asked)) in [(RISKY, "needs your approval"), (ASK, "Which branch?")].iter().enumerate()
    {
        h.local.inject("alice", question);
        h.local.wait_for(asked, WAIT).await.expect("asked");
        h.local.inject("alice", "/stop");
        until("the turn ends", || count(&h.local.texts(), "Stopping…") == n + 1).await;
        h.local.inject("alice", &format!("after {n}"));
        h.local.wait_for(&format!("You said: after {n}"), WAIT).await.expect("the chat goes on");
    }
    let texts = h.local.texts();
    assert!(!has(&texts, "tool returned") && !has(&texts, "Please answer"), "{texts:?}");
}

#[tokio::test]
async fn a_file_answers_a_question_but_no_approval() {
    let h = harness_with("", NO_BUTTONS()).await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    h.local.add_upload("f", b"the plan");
    let file = |text: &str| MessageEvent {
        text: text.into(),
        source: alice(),
        message_id: "m1".into(),
        attachments: vec![Attachment {
            kind: "document".into(),
            file_id: "f".into(),
            file_name: "plan.txt".into(),
            ..Attachment::default()
        }],
        ..MessageEvent::default()
    };
    h.local.inject("alice", RISKY);
    h.local.wait_for("needs your approval", WAIT).await.expect("asked");
    h.runner.dispatch(file(""));
    h.local.wait_for("Please answer /approve", WAIT).await.expect("a file approves nothing");
    h.local.inject("alice", "/deny");
    h.local.wait_for("The terminal tool returned", WAIT).await.expect("denied");
    h.local.inject("alice", ASK);
    h.local.wait_for("Which branch?", WAIT).await.expect("asked");
    h.runner.dispatch(file("this one"));
    let texts = h.local.wait_for("The clarify tool returned", WAIT).await.expect("answered");
    let done = texts.iter().find(|t| t.contains("The clarify tool returned")).unwrap();
    assert!(done.contains("this one") && done.contains("plan.txt"), "{done}");
    assert!(h.work.join("build").exists());
}

#[tokio::test]
async fn two_commands_at_once_are_approved_one_after_the_other() {
    let h = harness_with("", NO_BUTTONS()).await;
    let session = h.runner.session_for(&alice()).await.unwrap();
    let ask = |command: &str| {
        let (runner, session) = (h.runner.clone(), session.clone());
        let request = clite_core::ApprovalRequest {
            command: command.into(),
            description: "deletes files".into(),
            pattern_keys: Vec::new(),
            choices: Vec::new(),
            tool_name: "terminal".into(),
        };
        tokio::spawn(async move { runner.ask_approval(&session, request).await })
    };
    let first = ask("rm one");
    h.local.wait_for("rm one", WAIT).await.expect("the first is asked");
    let second = ask("rm two");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!has(&h.local.texts(), "rm two"), "an answer would not say which one it is for");
    h.local.inject("alice", "yes");
    assert_eq!(first.await.unwrap(), ApprovalChoice::Once);
    h.local.wait_for("rm two", WAIT).await.expect("then the second");
    h.local.inject("alice", "no");
    assert_eq!(second.await.unwrap(), ApprovalChoice::Deny);
}

// ── turns ────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn messages_in_a_row_are_all_answered_in_order() {
    let h = harness_with("display:\n  busy_ack: false\n  busy_input_mode: queue\n", NO_BUTTONS()).await;
    for n in 0..30 {
        h.local.inject("alice", &format!("message {n}"));
        if n % 3 == 0 {
            tokio::time::sleep(Duration::from_millis(7)).await;
        }
    }
    let texts = h.local.wait_count(30, WAIT).await.expect("every one is answered");
    let expected: Vec<String> = (0..30).map(|n| format!("You said: message {n}")).collect();
    assert_eq!(texts, expected);
}

#[tokio::test]
async fn what_is_said_after_a_message_and_before_the_answer_is_one_message() {
    let h = harness_with("display:\n  busy_input_mode: interrupt\n", NO_BUTTONS()).await;
    h.local.inject("alice", "!sleep 5");
    until("the turn runs", || h.local.typing_count() > 0).await;
    for text in ["one", "two", "three"] {
        h.local.inject("alice", text);
    }
    let texts = h.local.wait_for("three", WAIT).await.expect("answered");
    let said: String = texts.join("\n");
    let at = |word: &str| said.find(word).unwrap_or_else(|| panic!("no {word} in {said}"));
    assert!(at("one") < at("two") && at("two") < at("three"), "{said}");
}

#[tokio::test]
async fn queue_puts_a_message_last_and_says_so_once() {
    let h = harness_with("display:\n  busy_input_mode: interrupt\n", NO_BUTTONS()).await;
    h.local.inject("alice", "!sleep 1");
    until("the turn runs", || h.local.typing_count() > 0).await;
    h.local.inject("alice", "/queue then this");
    let texts = h.local.wait_for("You said: then this", WAIT).await.expect("runs afterwards");
    assert!(has(&texts, "sleeping z"), "it does not interrupt: {texts:?}");
    assert_eq!(texts.len(), 3, "one acknowledgement and two answers: {texts:?}");
    assert_eq!(count(&texts, "Queued: then this."), 1, "{texts:?}");
}

#[tokio::test]
async fn new_during_a_turn_leaves_it_behind() {
    let h = harness_with("", NO_BUTTONS()).await;
    h.local.inject("alice", "!sleep 5");
    until("the turn runs", || h.local.typing_count() > 0).await;
    let key = h.runner.session_keys().await.pop().unwrap();
    let first = h.runner.session_map.get(&key).unwrap();
    h.local.inject("alice", "/new");
    h.local.inject("alice", "fresh");
    let texts = h.local.wait_for("You said: fresh", WAIT).await.expect("answered in the new one");
    assert!(has(&texts, "Stopping running turn and resetting session…"), "{texts:?}");
    let session = h.runner.session_for(&alice()).await.unwrap();
    assert_ne!(session.runtime().session_id(), first);
    let messages = session.runtime().agent().messages();
    assert!(!messages.iter().any(|m| m.text().contains("sleep")), "{messages:?}");
}

#[tokio::test]
async fn a_direct_chat_is_answered_in_the_thread_it_writes_in() {
    let h = harness_with("", NO_BUTTONS()).await;
    let thread = |id: &str| crate::event::SessionSource { thread_id: Some(id.into()), ..alice() };
    for id in ["t1", "t2"] {
        h.local.inject_from(thread(id), &format!("in {id}"));
        h.local.wait_for(&format!("You said: in {id}"), WAIT).await.expect("answered");
        let answer = h.local.outbox().pop().unwrap();
        assert_eq!(answer.thread_id.as_deref(), Some(id));
    }
    // Also what it asks there.
    h.local.inject_from(thread("t3"), ASK);
    h.local.wait_for("Which branch?", WAIT).await.expect("asked");
    assert_eq!(h.local.outbox().pop().unwrap().thread_id.as_deref(), Some("t3"));
    assert_eq!(h.runner.session_keys().await.len(), 1, "it is one conversation");
}

#[tokio::test]
async fn a_changed_config_counts_from_the_next_message_on() {
    let h = harness().await;
    h.local.inject("mallory", "hello");
    h.local.wait_for("I do not know you yet.", WAIT).await.expect("a stranger");
    let file = h.runner.paths.config_file();
    let config = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{config}gateway:\n  allow_all_users: true\n")).unwrap();
    h.local.inject("mallory", "and now?");
    h.local.wait_for("You said: and now?", WAIT).await.expect("everybody is welcome");
}

// ── sessions ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_session_reset_waits_until_nothing_runs() {
    let extra = "gateway:\n  session_reset:\n    mode: idle\n    idle_minutes: 0.005\ndisplay:\n  busy_input_mode: queue\n  busy_ack: false\n";
    let h = harness_with(extra, NO_BUTTONS()).await;
    h.local.inject("alice", "!sleep 1.5");
    tokio::time::sleep(Duration::from_millis(900)).await; // longer than the 0.3 s it may be idle
    h.local.inject("alice", "one");
    let texts = h.local.wait_for("You said: one", WAIT).await.expect("answered");
    assert!(has(&texts, "sleeping z"), "the turn was not cut off: {texts:?}");
    assert!(!has(&texts, "Starting a new conversation"), "{texts:?}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    h.local.inject("alice", "two");
    h.local.wait_for("Starting a new conversation per session reset policy", WAIT).await.expect("reset");
    h.local.wait_for("You said: two", WAIT).await.expect("answered in the new one");
}

#[tokio::test]
async fn an_idle_session_is_closed_and_its_conversation_goes_on() {
    let h = harness_with("gateway:\n  agent_cache_ttl_seconds: 0.3\n", NO_BUTTONS()).await;
    h.local.inject("alice", ASK);
    h.local.wait_for("Which branch?", WAIT).await.expect("asked");
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.local.inject("bob", "hello");
    h.local.wait_for("You said: hello", WAIT).await.expect("bob is answered");
    assert_eq!(h.runner.session_keys().await.len(), 2, "a question that waits is no idle session");
    h.local.inject("alice", "main");
    h.local.wait_for("answer: main", WAIT).await.expect("the answer counts");
    let first = h.runner.session_map.get("local:dm:alice").unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    h.local.inject("bob", "again");
    h.local.wait_for("You said: again", WAIT).await.expect("bob is answered");
    assert_eq!(h.runner.session_keys().await, ["local:dm:bob"]);
    h.local.inject("alice", "back");
    h.local.wait_for("You said: back", WAIT).await.expect("alice is answered");
    assert_eq!(h.runner.session_map.get("local:dm:alice").unwrap(), first);
    let session = h.runner.session_for(&alice()).await.unwrap();
    assert!(session.runtime().agent().messages().iter().any(|m| m.text().contains("Which branch?")));
}

// ── chats side by side ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_slow_chat_holds_up_nobody_else() {
    let h = harness_with("", NO_BUTTONS()).await;
    h.local.hold_chat("bob", true);
    h.local.inject("bob", "/sethome");
    h.local.inject("bob", "second");
    h.local.inject("alice", "hello");
    h.local.wait_for("You said: hello", WAIT).await.expect("alice does not wait for bob");
    h.local.hold_chat("bob", false);
    let texts = h.local.wait_for("You said: second", WAIT).await.expect("then bob, in order");
    let home = texts.iter().position(|t| t.starts_with("Set this chat as the home channel")).unwrap();
    assert!(home < texts.iter().position(|t| t == "You said: second").unwrap(), "{texts:?}");
}

#[tokio::test]
async fn an_answer_the_platform_puts_off_still_arrives() {
    let h = harness().await;
    h.local.put_off_sends(3);
    h.local.inject("alice", "hello");
    let texts = h.local.wait_for("You said: hello", WAIT).await.expect("sent again");
    assert_eq!(texts, ["You said: hello"]);
}

#[tokio::test]
async fn what_the_operator_writes_waits_until_c_lite_has_spoken() {
    let h = harness_with("autonomy:\n  escalate_to: local:alice\n", NO_BUTTONS()).await;
    h.local.hold_chat("alice", true);
    let runner = h.runner.clone();
    let said = tokio::spawn(async move { runner.post_initiative("Shall I tidy up?", "").await });
    until("it begins to speak", || h.runner.session("local:dm:alice").is_some()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.local.inject("alice", "yes please");
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.local.hold_chat("alice", false);
    assert!(said.await.unwrap());
    let texts = h.local.wait_for("You said: yes please", WAIT).await.expect("answered");
    assert_eq!(texts, ["Shall I tidy up?", "You said: yes please"]);
    let session = h.runner.session_for(&alice()).await.unwrap();
    let texts: Vec<String> =
        session.runtime().agent().messages().iter().map(|m| m.text().to_string()).collect();
    assert!(texts[0].contains("Shall I tidy up?") && texts[1].contains("yes please"), "{texts:?}");
}

// ── stopping and starting again ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_restart_is_not_missed_by_who_listens_later() {
    let h = harness().await;
    h.local.inject("alice", "/restart");
    h.local.wait_for("♻ Restarting gateway.", WAIT).await.expect("answered first");
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::timeout(Duration::from_secs(2), h.runner.restart.notified()).await.expect("still there");
}

fn run_as_a_service(h: &Harness) {
    let console = "clite-rust gateway restart".to_string();
    assert!(h.runner.service.set(Service { drain: Duration::from_secs(45), console }).is_ok());
}

#[tokio::test]
async fn a_restart_says_what_to_do_when_it_goes_wrong_and_when_it_is_done() {
    let h = harness_with("", NO_BUTTONS()).await;
    run_as_a_service(&h);
    // In a thread, where the good news belongs too.
    let mut thread = LocalAdapter::source("alice", ChatType::Dm, None);
    thread.thread_id = Some("t1".into());
    h.local.inject_from(thread, "/restart");
    let texts = h.local.wait_for("Restarting gateway", WAIT).await.unwrap();
    assert_eq!(
        texts,
        [
            "♻ Restarting gateway. If you are not notified within 60 seconds, restart it from the console with: \
          `clite-rust gateway restart`"
        ]
    );
    h.local.inject("bob", "/restart"); // twice, so it is asked for once more
    until("both were heard", || count(&h.local.texts(), "Restarting gateway") == 2).await;
    h.local.inject("bob", "/restart");
    until("bob again", || count(&h.local.texts(), "Restarting gateway") == 3).await;
    h.runner.stop().await;

    let next = start_at(h.dir, NO_BUTTONS()).await;
    until("both were told", || next.local.outbox().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut told: Vec<_> =
        next.local.outbox().into_iter().map(|m| (m.chat_id, m.thread_id, m.text)).collect();
    told.sort();
    let back = "♻ The gateway is back.".to_string();
    assert_eq!(
        told,
        [("alice".into(), Some("t1".to_string()), back.clone()), ("bob".into(), None, back)],
        "each once, where they asked"
    );
    next.runner.stop().await;
    let third = start_at(next.dir, NO_BUTTONS()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(third.local.outbox().is_empty(), "nobody asked this time");
}

#[tokio::test]
async fn a_restart_that_has_to_wait_for_a_turn_says_so() {
    let h = harness_with("", NO_BUTTONS()).await;
    run_as_a_service(&h);
    h.local.inject("alice", "!sleep 1");
    until("the turn runs", || h.local.typing_count() > 0).await;
    h.local.inject("bob", "/restart");
    let texts = h.local.wait_for("Restarting gateway", WAIT).await.unwrap();
    assert!(has(&texts, "What is running gets up to 45 seconds to finish."), "{texts:?}");
    assert!(has(&texts, "within 105 seconds"), "{texts:?}");
}

#[tokio::test]
async fn messages_that_come_while_it_stops_are_answered_by_the_next_gateway() {
    let extra = "display:\n  busy_input_mode: queue\n  busy_ack: false\n";
    let h = harness_with(extra, NO_BUTTONS()).await;
    h.local.inject("alice", "!sleep 1");
    until("the turn runs", || h.local.typing_count() > 0).await;
    h.local.inject("alice", "one"); // waits for its turn
    h.local.inject("bob", "hello");
    h.local.wait_for("You said: hello", WAIT).await.expect("bob is answered");
    h.runner.begin_drain();
    h.local.inject("alice", "two");
    h.local.inject("alice", "three");
    let texts = h.local.wait_for("sleeping z", WAIT).await.expect("what runs may finish");
    assert!(!has(&texts, "You said: one"), "nothing new begins: {texts:?}");
    until("it was told", || count(&h.local.texts(), "Your message is kept") == 1).await;
    until("no turn runs", || !h.runner.session("local:dm:alice").is_some_and(|s| s.busy())).await;
    let before = h.local.texts();
    assert_eq!(count(&before, "Your message is kept"), 1, "said once: {before:?}");
    h.runner.stop().await;

    let next = start_at(h.dir, NO_BUTTONS()).await;
    let texts = next.local.wait_for("You said: three", WAIT).await.expect("answered now");
    assert_eq!(texts, ["You said: one", "You said: two", "You said: three"]);
    next.runner.stop().await;
    let third = start_at(next.dir, NO_BUTTONS()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(third.local.texts().is_empty(), "answered once: {:?}", third.local.texts());
}

#[tokio::test]
async fn a_message_nobody_got_to_before_the_end_is_kept_too() {
    let h = harness_with("", NO_BUTTONS()).await;
    h.local.hold_chat("alice", true);
    h.local.inject("alice", "/sethome"); // its answer does not get through
    until("it was handled", || h.runner.home_channels.path.exists()).await;
    h.local.inject("alice", "still here?");
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::timeout(Duration::from_secs(5), h.runner.stop()).await.expect("a slow chat is no reason");
    let next = start_at(h.dir, NO_BUTTONS()).await;
    let texts = next.local.wait_for("You said: still here?", WAIT).await.expect("answered now");
    assert_eq!(texts.len(), 1, "a command that ran does not run again: {texts:?}");
}

#[tokio::test]
async fn stopping_ends_a_question() {
    let h = harness().await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    h.local.inject("alice", RISKY);
    h.local.wait_for("needs your approval", WAIT).await.expect("asked");
    let started = std::time::Instant::now();
    h.runner.stop().await;
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(has(&h.local.texts(), "Approval: no answer."), "{:?}", h.local.texts());
    assert!(h.work.join("build").exists());
}
