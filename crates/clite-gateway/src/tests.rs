//! Gateway behaviour, end to end through the local adapter and the mock provider.

use std::sync::Arc;
use std::time::Duration;

use clite_core::messaging::MessageGateway;
use clite_rpc::hub::DefaultFactory;

use crate::event::{Attachment, ChatType, MessageEvent};
use crate::local::LocalAdapter;
use crate::platform::Platform;
use crate::runner::{Runner, RunnerOptions, daily_reset_due, parse_approval};
use clite_core::ApprovalChoice;

const WAIT: Duration = Duration::from_secs(15);

struct Harness {
    _dir: tempfile::TempDir,
    runner: Arc<Runner>,
    local: Arc<LocalAdapter>,
    work: std::path::PathBuf,
}

async fn harness_with(extra: &str, local: Arc<LocalAdapter>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let config = format!(
        "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nterminal:\n  cwd: {}\n{extra}",
        work.display()
    );
    std::fs::write(home.join("config.yaml"), config).unwrap();
    let paths = clite_core::Paths::at(&home);
    let mut factory = DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = Runner::new(RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(local.clone() as Arc<dyn Platform>).await.unwrap();
    runner.start();
    Harness { _dir: dir, runner, local, work }
}

async fn harness() -> Harness {
    harness_with("", LocalAdapter::new(&["alice"])).await
}

fn has(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|t| t.contains(needle))
}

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
    h.runner.dispatch(event).await;
    let texts = h.local.wait_for("You said", WAIT).await.unwrap();
    assert!(
        has(&texts, "I could not take that file: document: big.bin (99000000 bytes) is larger than"),
        "{texts:?}"
    );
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
