use super::*;

#[test]
fn approval_words() {
    assert_eq!(parse_approval("/approve"), Some(ApprovalChoice::Once));
    assert_eq!(parse_approval("/approve session"), Some(ApprovalChoice::Session));
    assert_eq!(parse_approval("Always!"), Some(ApprovalChoice::Always));
    assert_eq!(parse_approval("yes."), Some(ApprovalChoice::Once));
    assert_eq!(parse_approval("/deny"), Some(ApprovalChoice::Deny));
    assert_eq!(parse_approval("n"), Some(ApprovalChoice::Deny));
    assert_eq!(parse_approval("maybe later"), None);
}

#[test]
fn daily_reset_window() {
    use chrono::{Local, TimeZone};
    let at = |d: u32, h: u32| Local.with_ymd_and_hms(2026, 3, d, h, 0, 0).unwrap().timestamp() as f64;
    assert!(daily_reset_due(at(1, 23), at(2, 5), 4));
    assert!(!daily_reset_due(at(2, 5), at(2, 23), 4));
    assert!(!daily_reset_due(at(1, 23), at(2, 3), 4));
}

#[tokio::test]
async fn an_allowed_user_gets_an_answer() {
    let h = harness().await;
    h.local.inject("alice", "hello gateway");
    let texts = h.local.wait_for("You said: hello gateway", WAIT).await.expect("answer");
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(h.local.typing_count() >= 1);
    assert_eq!(h.runner.session_keys().await.len(), 1);
}

#[tokio::test]
async fn strangers_get_a_pairing_code_in_a_dm_and_silence_in_a_group() {
    let h = harness().await;
    let group = LocalAdapter::source("mallory", ChatType::Group, Some("room"));
    h.local.inject_from(group, "hello from the group");
    h.local.inject("mallory", "hello");
    let texts = h.local.wait_for("pair approve local", WAIT).await.expect("pairing reply");
    assert_eq!(texts.len(), 1, "the group message is never answered: {texts:?}");
    assert!(texts[0].starts_with("I do not know you yet."));
    assert!(!texts[0].contains("You said"));

    let code =
        texts[0].split("pair approve local ").nth(1).unwrap().split_whitespace().next().unwrap().to_string();
    let approved = h.runner.pairing.approve("local", &code, None).unwrap().expect("code is valid");
    assert_eq!(approved.user_id, "mallory");
    h.local.inject("mallory", "now?");
    h.local.wait_for("You said: now?", WAIT).await.expect("paired users are answered");
}

#[tokio::test]
async fn a_text_approval_runs_the_command() {
    let h = harness_with("", LocalAdapter::build(&["alice"], false, false)).await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    h.local.inject("alice", "!terminal {\"command\": \"rm -rf build\"}");
    let texts = h.local.wait_for("needs your approval", WAIT).await.expect("prompt");
    assert!(has(&texts, "rm -rf build"));
    assert!(has(&texts, "Reply /approve (once)"));
    h.local.inject("alice", "perhaps");
    h.local.wait_for("Please answer /approve", WAIT).await.expect("unclear answers are asked again");
    h.local.inject("alice", "/approve");
    h.local.wait_for("The terminal tool returned", WAIT).await.expect("turn finishes");
    assert!(!h.work.join("build").exists(), "the approved command ran");
}

#[tokio::test]
async fn a_button_press_answers_only_its_own_prompt() {
    let h = harness().await;
    std::fs::create_dir_all(h.work.join("build")).unwrap();
    h.local.inject("alice", "!terminal {\"command\": \"rm -rf build\"}");
    h.local.wait_for("Choose an approval option.", WAIT).await.expect("prompt with buttons");
    let prompt =
        h.local.outbox().into_iter().find(|m| m.text.contains("Choose an approval option.")).unwrap();
    let keyboard = prompt.buttons.clone().expect("buttons");
    let deny = keyboard.iter().flatten().find(|b| b.text == "Deny").unwrap().data.clone().unwrap();
    let source = LocalAdapter::source("alice", ChatType::Dm, None);

    h.local.press(source.clone(), &deny, "999");
    h.local.press(source.clone(), "ap:nope:maybe", &prompt.message_id);
    h.local.press(source.clone(), &deny, &prompt.message_id);
    h.local.wait_for("The terminal tool returned", WAIT).await.expect("turn finishes");
    let answers = h.local.callback_answers();
    assert_eq!(
        answers,
        vec!["This approval has expired.", "Invalid approval selection.", "Approval recorded."]
    );
    assert!(h.work.join("build").exists(), "a denied command does not run");
    let edited = h.local.outbox().into_iter().find(|m| m.message_id == prompt.message_id).unwrap();
    assert_eq!(edited.text, "Approval: deny.");
    assert!(edited.buttons.unwrap().is_empty());

    h.local.press(source, &deny, &prompt.message_id);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.local.callback_answers().last().unwrap(), "This approval has expired.");
}

#[tokio::test]
async fn approve_with_nothing_pending_and_commands_while_busy() {
    let h = harness().await;
    h.local.inject("alice", "/approve");
    h.local.wait_for("Nothing is waiting for approval.", WAIT).await.expect("nothing pending");
    h.local.inject("alice", "!sleep 3");
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.local.inject("alice", "/history");
    h.local.wait_for("/history has to wait: I am still working.", WAIT).await.expect("busy refusal");
    h.local.inject("alice", "/stop");
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn a_message_during_a_turn_interrupts_it_and_runs_next() {
    let h = harness().await;
    h.local.inject("alice", "!sleep 5");
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.local.inject("alice", "second thought");
    let texts = h.local.wait_for("You said: second thought", WAIT).await.expect("the new message runs");
    assert!(!has(&texts, "Something went wrong"), "{texts:?}");
}

#[tokio::test]
async fn queue_mode_runs_messages_one_by_one() {
    let h = harness_with("display:\n  busy_input_mode: queue\n", LocalAdapter::new(&["alice"])).await;
    h.local.inject("alice", "!sleep 1");
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.local.inject("alice", "one");
    h.local.inject("alice", "two");
    let texts = h.local.wait_for("You said: two", WAIT).await.expect("both run");
    let one = texts.iter().position(|t| t == "You said: one").expect("first queued message answered alone");
    let two = texts.iter().position(|t| t == "You said: two").unwrap();
    assert!(one < two);
}

#[tokio::test]
async fn sethome_and_send_to_respect_the_allowed_targets() {
    let h = harness().await;
    assert!(h.runner.send_to("local", "hi", None).await.unwrap_err().contains("no home channel is set"));
    h.local.inject("alice", "/sethome");
    h.local.wait_for("Set this chat as the home channel for local.", WAIT).await.expect("sethome");
    assert_eq!(h.runner.send_to("local", "to home", None).await.unwrap(), "local:alice");
    let refused = h.runner.send_to("local:12345", "anywhere", None).await.unwrap_err();
    assert!(refused.contains("is not allowed"), "{refused}");
    assert!(h.runner.send_to("slack:1", "x", None).await.unwrap_err().contains("is not connected"));
    let origin = serde_json::json!({"platform": "local", "chat_id": "bob"});
    assert_eq!(h.runner.send_to("local:bob", "back to origin", Some(&origin)).await.unwrap(), "local:bob");
    assert!(h.local.texts().contains(&"back to origin".to_string()));
    let file = h.work.join("report.txt");
    std::fs::write(&file, "data").unwrap();
    h.runner.send_file_to("local", &file.display().to_string(), "the report", None).await.unwrap();
    assert_eq!(h.local.files().len(), 1);
}

#[tokio::test]
async fn new_starts_a_fresh_session_and_records_it() {
    let h = harness().await;
    h.local.inject("alice", "remember me");
    h.local.wait_for("You said: remember me", WAIT).await.unwrap();
    let key = h.runner.session_keys().await.pop().unwrap();
    let first = h.runner.session_map.get(&key).unwrap();
    h.local.inject("alice", "/new");
    h.local.wait_count(2, WAIT).await.unwrap();
    let second = h.runner.session_map.get(&key).unwrap();
    assert_ne!(first, second);
}

#[tokio::test]
async fn an_oversized_file_is_refused_with_a_message() {
    let h = harness().await;
    let source = LocalAdapter::source("alice", ChatType::Dm, None);
    let event = MessageEvent {
        text: "look".into(),
        source,
        message_id: "m1".into(),
        attachments: vec![Attachment {
            kind: "document".into(),
            file_id: "f".into(),
            file_name: "big.bin".into(),
            size: Some(99_000_000),
            ..Attachment::default()
        }],
        ..MessageEvent::default()
    };
    h.runner.dispatch(event);
    let texts = h.local.wait_for("You said", WAIT).await.unwrap();
    assert!(
        has(&texts, "I could not take that file: document: big.bin (99000000 bytes) is larger than"),
        "{texts:?}"
    );
}

fn pdf_event(name: &str) -> MessageEvent {
    MessageEvent {
        text: "ringkas".into(),
        source: LocalAdapter::source("alice", ChatType::Dm, None),
        message_id: "m1".into(),
        attachments: vec![Attachment {
            kind: "document".into(),
            file_id: "pdf".into(),
            file_name: name.into(),
            ..Attachment::default()
        }],
        ..MessageEvent::default()
    }
}

const DIGITAL_PDF: &[u8] = include_bytes!("../../../clite-agent/tests/fixtures/ocr/digital.pdf");

#[tokio::test]
async fn an_attached_pdf_is_read_before_the_model_sees_the_message() {
    let h = harness().await;
    h.local.add_upload("pdf", DIGITAL_PDF);
    h.runner.dispatch(pdf_event("faktur.pdf"));
    let texts = h.local.wait_for("INV-2026-0042", WAIT).await.unwrap();
    assert!(has(&texts, "attachment-1-faktur.pdf, page 1 (text in the PDF)"), "{texts:?}");
}

#[tokio::test]
async fn with_ocr_off_a_pdf_is_left_for_the_file_tools() {
    let h = harness_with("ocr:\n  mode: off\n", LocalAdapter::new(&["alice"])).await;
    h.local.add_upload("pdf", DIGITAL_PDF);
    h.runner.dispatch(pdf_event("faktur.pdf"));
    let texts = h.local.wait_for("Read it with the file tools", WAIT).await.unwrap();
    assert!(!has(&texts, "INV-2026-0042"), "{texts:?}");
}

#[tokio::test]
async fn long_answers_are_split_and_code_gets_copy_buttons() {
    let h = harness().await;
    h.local.inject("alice", "!long 900");
    let texts = h.local.wait_count(2, WAIT).await.expect("split");
    assert!(texts.iter().all(|t| t.chars().count() <= 2000));
    h.local.inject("alice", "run this:\n```\nls -la\n```");
    h.local.wait_for("ls -la", WAIT).await.unwrap();
    let last = h.local.outbox().into_iter().rev().find(|m| m.text.contains("ls -la")).unwrap();
    let buttons = last.buttons.expect("copy buttons");
    assert_eq!(buttons[0][0].copy_text.as_deref(), Some("ls -la"));
}

#[tokio::test]
async fn stopping_disconnects_and_drops_the_sessions() {
    // The global messaging hook is shared by the tests running in parallel, so this checks the
    // runner's own state; the tools' availability is tested in clite-tools.
    let h = harness().await;
    assert!(h.runner.is_running());
    h.local.inject("alice", "hi");
    h.local.wait_for("You said: hi", WAIT).await.unwrap();
    h.runner.stop().await;
    assert!(!h.runner.is_running());
    assert!(h.runner.session_keys().await.is_empty());
    assert!(h.runner.platforms().is_empty());
}

#[tokio::test]
async fn a_queued_message_is_answered_at_once_and_runs_after_the_current_one() {
    let h = harness_with(
        "display:\n  busy_input_mode: queue\n  operator_titles: [Baginda]\n  busy_ack_language: id\n",
        LocalAdapter::new(&["alice"]),
    )
    .await;
    h.local.inject("alice", "!sleep 2");
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.local.inject("alice", "bikin laporan penjualan");
    let texts =
        h.local.wait_for("You said: bikin laporan penjualan", WAIT).await.expect("the queued one runs");
    let ack = texts.iter().position(|t| t.contains("Baginda") && t.contains("“bikin laporan penjualan”"));
    let ack = ack.unwrap_or_else(|| panic!("no acknowledgement in {texts:?}"));
    let answer = texts.iter().position(|t| t == "You said: bikin laporan penjualan").unwrap();
    assert!(ack < answer, "{texts:?}");
    assert!(texts[ack].contains("“!sleep 2”"), "{texts:?}");
}

#[tokio::test]
async fn the_acknowledgement_can_be_turned_off() {
    let h = harness_with(
        "display:\n  busy_input_mode: queue\n  busy_ack: false\n",
        LocalAdapter::new(&["alice"]),
    )
    .await;
    h.local.inject("alice", "!sleep 1");
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.local.inject("alice", "bikin laporan penjualan");
    let texts = h.local.wait_for("You said: bikin laporan penjualan", WAIT).await.expect("runs");
    assert!(!texts.iter().any(|t| t.contains("Bos")), "{texts:?}");
}

const CLARIFY: &str = r#"!clarify {"question": "Which branch?", "choices": ["main", {"label": "dev", "description": "the work branch"}]}"#;

#[tokio::test]
async fn a_clarify_question_comes_with_a_button_per_choice() {
    let h = harness().await;
    h.local.inject("alice", CLARIFY);
    h.local.wait_for("Pick an answer below", WAIT).await.expect("question with buttons");
    let prompt = h.local.outbox().into_iter().find(|m| m.text.contains("Pick an answer below")).unwrap();
    assert!(prompt.text.contains("2. dev: the work branch"), "{}", prompt.text);
    let keyboard = prompt.buttons.clone().expect("buttons");
    let labels: Vec<&str> = keyboard.iter().flatten().map(|b| b.text.as_str()).collect();
    assert_eq!(labels, vec!["main", "dev", "Type my own answer"]);
    let dev = keyboard[1][0].data.clone().unwrap();
    let source = LocalAdapter::source("alice", ChatType::Dm, None);
    h.local.press(LocalAdapter::source("mallory", ChatType::Dm, None), &dev, &prompt.message_id);
    h.local.press(source.clone(), "cq:nope:1", &prompt.message_id);
    h.local.press(source.clone(), &dev, &prompt.message_id);
    h.local.wait_for("The clarify tool returned", WAIT).await.expect("turn finishes");
    let done = h.local.outbox().into_iter().find(|m| m.text.contains("The clarify tool returned")).unwrap();
    assert!(done.text.contains("answer: dev"), "{}", done.text);
    let answers = h.local.callback_answers();
    assert_eq!(answers, vec!["You are not authorized.", "This question has expired.", "Answer sent."]);
    let edited = h.local.outbox().into_iter().find(|m| m.message_id == prompt.message_id).unwrap();
    assert_eq!(edited.text, "Which branch?\n\nAnswer: dev");
    assert!(edited.buttons.unwrap().is_empty(), "the buttons go once it is answered");
}

#[tokio::test]
async fn type_my_own_answer_waits_for_the_next_message() {
    let h = harness().await;
    h.local.inject("alice", CLARIFY);
    h.local.wait_for("Pick an answer below", WAIT).await.expect("question with buttons");
    let prompt = h.local.outbox().into_iter().find(|m| m.text.contains("Pick an answer below")).unwrap();
    let other = prompt.buttons.clone().unwrap().last().unwrap()[0].data.clone().unwrap();
    let source = LocalAdapter::source("alice", ChatType::Dm, None);
    h.local.press(source.clone(), &other, &prompt.message_id);
    h.local.press(source.clone(), &other, &prompt.message_id);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let waiting = h.local.outbox().into_iter().find(|m| m.message_id == prompt.message_id).unwrap();
    assert!(
        waiting.text.ends_with("Pick an answer below, or type your own.\n\nType your answer as a message.")
    );
    assert_eq!(waiting.buttons.unwrap().len(), 3, "the choices stay");
    h.local.inject("alice", "staging, please");
    h.local.wait_for("The clarify tool returned", WAIT).await.expect("turn finishes");
    let done = h.local.outbox().into_iter().find(|m| m.text.contains("The clarify tool returned")).unwrap();
    assert!(done.text.contains("staging, please"), "{}", done.text);
    let edited = h.local.outbox().into_iter().find(|m| m.message_id == prompt.message_id).unwrap();
    assert_eq!(edited.text, "Which branch?\n\nAnswer: staging, please");
}

#[tokio::test]
async fn without_buttons_a_clarify_question_is_numbered() {
    let h = harness_with("", LocalAdapter::build(&["alice"], false, false)).await;
    h.local.inject("alice", CLARIFY);
    let texts = h.local.wait_for("Reply with a number", WAIT).await.expect("numbered question");
    assert!(has(&texts, "1. main\n2. dev: the work branch"), "{texts:?}");
    h.local.inject("alice", "2");
    h.local.wait_for("The clarify tool returned", WAIT).await.expect("turn finishes");
    let done = h.local.outbox().into_iter().find(|m| m.text.contains("The clarify tool returned")).unwrap();
    assert!(done.text.contains("answer: dev"), "{}", done.text);
}

// ── read receipts ────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_queued_message_is_marked_read_then_worked_on_then_answered_and_replied_to() {
    let h = harness_with("display:\n  busy_input_mode: queue\n", LocalAdapter::new(&["alice"])).await;
    let first = h.local.inject("alice", "!sleep 2");
    assert_eq!(h.local.wait_reaction(&first, "✍", WAIT).await, [Some("✍".to_string())]);
    let second = h.local.inject("alice", "bikin laporan penjualan");
    assert_eq!(h.local.wait_reaction(&second, "👀", WAIT).await, [Some("👀".to_string())]);
    h.local.wait_for("You said: bikin laporan penjualan", WAIT).await.expect("the queued one runs");
    let marks = |id: &str| h.local.reactions_on(id).into_iter().flatten().collect::<Vec<_>>();
    assert_eq!(h.local.wait_reaction(&second, "👌", WAIT).await.last(), Some(&Some("👌".to_string())));
    assert_eq!(marks(&first), ["✍", "👌"]);
    assert_eq!(marks(&second), ["👀", "✍", "👌"]);

    // The queued message is replied to twice: at once, and with its answer.
    let replies: Vec<Sent> =
        h.local.outbox().into_iter().filter(|m| m.reply_to.as_deref() == Some(second.as_str())).collect();
    assert_eq!(replies.len(), 2, "{:?}", h.local.outbox());
    assert!(replies[0].text.contains("“bikin laporan penjualan”"), "{replies:?}");
    assert_eq!(replies[1].text, "You said: bikin laporan penjualan");
}

#[tokio::test]
async fn a_failed_turn_is_marked_and_receipts_can_be_turned_off() {
    let h = harness().await;
    let failing = h.local.inject("alice", "!error 401");
    let marks = h.local.wait_reaction(&failing, "😢", WAIT).await;
    assert_eq!(marks.last(), Some(&Some("😢".to_string())), "{marks:?} {:?}", h.local.texts());

    let h = harness_with("display:\n  read_receipts: false\n", LocalAdapter::new(&["alice"])).await;
    let quiet = h.local.inject("alice", "hi");
    h.local.wait_for("You said: hi", WAIT).await.unwrap();
    assert!(h.local.reactions_on(&quiet).is_empty());
}

#[tokio::test]
async fn a_stopped_turn_loses_its_mark() {
    let h = harness().await;
    let long = h.local.inject("alice", "!sleep 5");
    h.local.wait_reaction(&long, "✍", WAIT).await;
    h.local.inject("alice", "/stop");
    let marks = h.local.wait_reaction(&long, "none", Duration::from_secs(3)).await;
    assert_eq!(marks.last(), Some(&None), "{marks:?}");
}
