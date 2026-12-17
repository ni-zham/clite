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

// ── the /model and /reasoning pickers ────────────────────────────────────────────────────

use crate::controls::{
    ModelPicker, button_label, groups_from_models, model_picker_view, reasoning_picker_view, visible_models,
};
use crate::local::Sent;

/// Two local config providers that need no key: a flat one with ten models and a grouped
/// router. Their base URL is never contacted by these tests.
const PICKER_PROVIDERS: &str = "providers:\n  wide:\n    base_url: http://127.0.0.1:9/v1\n    models: [w0, w1, w2, w3, w4, w5, w6, w7, w8, w9]\n  router:\n    base_url: http://127.0.0.1:9/v1\n    grouped_models: true\n    models: [a/x, b/y, a/z]\n";

fn alice() -> crate::event::SessionSource {
    LocalAdapter::source("alice", ChatType::Dm, None)
}

fn sent(h: &Harness, message_id: &str) -> Sent {
    h.local.outbox().into_iter().find(|m| m.message_id == message_id).expect("message")
}

/// The callback data of the button labelled `label`.
fn button(message: &Sent, label: &str) -> String {
    let keyboard = message.buttons.clone().unwrap_or_default();
    let found = keyboard.iter().flatten().find(|b| b.text == label);
    found.and_then(|b| b.data.clone()).unwrap_or_else(|| panic!("no {label:?} button in {keyboard:?}"))
}

fn labels(message: &Sent) -> Vec<String> {
    message.buttons.clone().unwrap_or_default().into_iter().flatten().map(|b| b.text).collect()
}

/// Press a button and wait until the press is answered; that answer is returned.
async fn tap(h: &Harness, source: crate::event::SessionSource, data: &str, message_id: &str) -> String {
    let before = h.local.callback_answers().len();
    h.local.press(source, data, message_id);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let answers = h.local.callback_answers();
        if answers.len() > before {
            return answers[before].clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "the press was never answered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Send `/model` (or `/reasoning`) and return the picker message.
async fn open_picker(h: &Harness, command: &str, needle: &str) -> Sent {
    let before = h.local.outbox().len();
    h.local.inject("alice", command);
    h.local.wait_for(needle, WAIT).await.expect("picker");
    h.local.outbox().into_iter().skip(before).find(|m| m.text.contains(needle)).expect("picker message")
}

#[test]
fn button_labels_fit_the_platform_without_splitting_a_character() {
    assert_eq!(button_label("mock", false, None), "mock");
    assert_eq!(button_label("mock", true, None), "✓ mock");
    assert_eq!(button_label("abcdef", false, Some(6)), "abcdef");
    assert_eq!(button_label("abcdef", false, Some(5)), "ab…");
    // "✓ " takes four bytes and "…" three; "é" is two bytes and is never cut in half.
    assert_eq!(button_label("éééé", false, Some(6)), "é…");
    assert_eq!(button_label("héllo wörld", true, Some(10)), "✓ hé…");
    for limit in 0..20 {
        let label = button_label("ünïcödé-länger-name", true, Some(limit.max(7)));
        assert!(label.len() <= limit.max(7), "{label:?} exceeds {limit}");
    }
}

#[test]
fn groups_and_visible_models() {
    let models: Vec<String> = ["b/y", "a/x", "flat", "a/z"].iter().map(|s| s.to_string()).collect();
    assert_eq!(groups_from_models(&models), vec!["a", "b"]);
    assert!(groups_from_models(&["one".to_string()]).is_empty());
    let mut picker = ModelPicker { models: models.clone(), ..ModelPicker::default() };
    assert_eq!(visible_models(&picker), models);
    picker.groups = groups_from_models(&models);
    picker.group = Some("a".into());
    assert_eq!(visible_models(&picker), vec!["a/x", "a/z"]);
}

#[test]
fn the_model_picker_view_pages_and_marks_the_current_choice() {
    let providers: Vec<String> = (0..17).map(|i| format!("p{i}")).collect();
    let mut picker = ModelPicker { key: "k1".into(), providers, page: 99, ..ModelPicker::default() };
    let (text, rows) = model_picker_view(&mut picker, "p16", "m", Some(64));
    assert_eq!(picker.page, 2, "the page is clamped");
    assert_eq!(text, "Model: m\nChoose a provider (3/3).");
    assert_eq!(rows[0][0].text, "✓ p16");
    assert_eq!(rows[0][0].data.as_deref(), Some("mp:k1:provider:16"));
    let nav: Vec<&str> = rows[1].iter().map(|b| b.text.as_str()).collect();
    assert_eq!(nav, vec!["◀ Prev", "3/3"]);
    assert_eq!(rows[1][1].data.as_deref(), Some("mp:k1:noop"));
    assert_eq!(rows.last().unwrap()[0].text, "Cancel");
    assert!(!rows.iter().flatten().any(|b| b.text == "◀ Back"), "no way back from the first step");

    picker.page = 0;
    let (_, rows) = model_picker_view(&mut picker, "p16", "m", None);
    assert_eq!(rows.iter().take(4).map(Vec::len).collect::<Vec<_>>(), vec![2, 2, 2, 2]);
    let nav: Vec<&str> = rows[4].iter().map(|b| b.text.as_str()).collect();
    assert_eq!(nav, vec!["1/3", "Next ▶"]);
    assert_eq!(rows[4][1].data.as_deref(), Some("mp:k1:page:1"));

    // Inside a group the group prefix is dropped from the labels.
    let models: Vec<String> = ["a/x", "b/y", "a/z"].iter().map(|s| s.to_string()).collect();
    let mut picker = ModelPicker {
        key: "k2".into(),
        provider: Some("router".into()),
        groups: groups_from_models(&models),
        models,
        ..ModelPicker::default()
    };
    let (text, rows) = model_picker_view(&mut picker, "router", "a/z", None);
    assert_eq!(text, "Provider: router\nChoose a group (1/1).");
    assert_eq!(rows[0].iter().map(|b| b.text.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    picker.group = Some("a".into());
    let (text, rows) = model_picker_view(&mut picker, "router", "a/z", None);
    assert_eq!(text, "Provider: router / a\nChoose a model (1/1).");
    assert_eq!(rows[0].iter().map(|b| b.text.as_str()).collect::<Vec<_>>(), vec!["x", "✓ z"]);
    assert_eq!(rows[0][1].data.as_deref(), Some("mp:k2:select:1"));
    assert_eq!(rows[1][0].text, "◀ Back");
}

#[test]
fn the_reasoning_picker_view() {
    let (text, rows) = reasoning_picker_view("k", "", None);
    assert_eq!(text, "Reasoning effort: model default. Pick one:");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].len(), 4);
    assert_eq!(rows[0][0].text, "✓ default");
    assert_eq!(rows[0][0].data.as_deref(), Some("rp:k:set:default"));
    assert_eq!(rows[2][0].text, "Cancel");
    let (text, rows) = reasoning_picker_view("k", "high", None);
    assert_eq!(text, "Reasoning effort: high. Pick one:");
    assert!(rows.iter().flatten().any(|b| b.text == "✓ high"));
    assert!(rows.iter().flatten().any(|b| b.text == "default"));
}

#[tokio::test]
async fn model_is_answered_in_text_where_buttons_are_not_shown() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::build(&["alice"], false, false)).await;
    h.local.inject("alice", "/model");
    let texts = h.local.wait_for("Switch with /model", WAIT).await.expect("text answer");
    assert!(!has(&texts, "Choose a provider"));
    h.local.inject("alice", "/reasoning");
    h.local.wait_for("Set with /reasoning", WAIT).await.expect("text answer");
    assert!(h.local.outbox().iter().all(|m| m.buttons.is_none()));
}

#[tokio::test]
async fn a_model_with_arguments_still_switches_directly() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    h.local.inject("alice", "/model wide:w3");
    h.local.wait_for("Switched to w3 via wide.", WAIT).await.expect("switched");
    assert!(!has(&h.local.texts(), "Choose a provider"));
}

#[tokio::test]
async fn the_model_picker_goes_provider_then_page_then_model() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    assert!(picker.text.starts_with("Model: mock-1\n"), "{}", picker.text);
    assert!(labels(&picker).contains(&"✓ mock".to_string()), "{:?}", labels(&picker));
    let id = picker.message_id.clone();

    assert_eq!(tap(&h, alice(), &button(&picker, "wide"), &id).await, "");
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: wide\nChoose a model (1/2).");
    assert!(labels(&view).contains(&"w7".to_string()));
    assert!(!labels(&view).contains(&"w8".to_string()));
    assert_eq!(tap(&h, alice(), &button(&view, "1/2"), &id).await, "", "the page number is a silent no-op");

    assert_eq!(tap(&h, alice(), &button(&view, "Next ▶"), &id).await, "");
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: wide\nChoose a model (2/2).");
    assert_eq!(labels(&view), vec!["w8", "w9", "◀ Prev", "2/2", "◀ Back", "Cancel"]);

    assert_eq!(tap(&h, alice(), &button(&view, "w9"), &id).await, "Model switched.");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Switched to w9.");
    assert!(done.buttons.unwrap().is_empty(), "the buttons are removed");
    assert_eq!(
        tap(&h, alice(), &button(&view, "w8"), &id).await,
        "This model picker has expired. Run /model again."
    );

    let again = open_picker(&h, "/model", "Choose a provider").await;
    assert!(again.text.starts_with("Model: w9\n"), "{}", again.text);
    assert!(labels(&again).contains(&"✓ wide".to_string()));
    assert!(labels(&again).contains(&"mock".to_string()));
}

#[tokio::test]
async fn back_and_cancel_in_the_model_picker() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    tap(&h, alice(), &button(&picker, "✓ mock"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: mock\nChoose a model (1/1).");
    assert!(labels(&view).contains(&"✓ mock-1".to_string()), "{:?}", labels(&view));

    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    let view = sent(&h, &id);
    assert!(view.text.contains("Choose a provider"), "{}", view.text);

    assert_eq!(tap(&h, alice(), &button(&view, "Cancel"), &id).await, "");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Model selection cancelled.");
    assert!(done.buttons.unwrap().is_empty());
    assert_eq!(
        tap(&h, alice(), &button(&view, "wide"), &id).await,
        "This model picker has expired. Run /model again."
    );
}

#[tokio::test]
async fn a_grouped_provider_is_picked_by_group_first() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    tap(&h, alice(), &button(&picker, "router"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router\nChoose a group (1/1).");
    assert_eq!(labels(&view), vec!["a", "b", "◀ Back", "Cancel"]);

    tap(&h, alice(), &button(&view, "a"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router / a\nChoose a model (1/1).");
    assert_eq!(labels(&view), vec!["x", "z", "◀ Back", "Cancel"]);

    // Back goes to the groups, and a group picked again still lists its models.
    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router\nChoose a group (1/1).");
    tap(&h, alice(), &button(&view, "a"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(labels(&view), vec!["x", "z", "◀ Back", "Cancel"]);

    assert_eq!(tap(&h, alice(), &button(&view, "z"), &id).await, "Model switched.");
    assert_eq!(sent(&h, &id).text, "Switched to a/z.");

    // From the groups, back returns to the providers.
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    assert!(labels(&picker).contains(&"✓ router".to_string()));
    tap(&h, alice(), &button(&picker, "✓ router"), &id).await;
    let view = sent(&h, &id);
    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    assert!(sent(&h, &id).text.contains("Choose a provider"));
}

#[tokio::test]
async fn model_picker_taps_from_others_or_elsewhere_are_refused() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice", "carol"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    let wide = button(&picker, "wide");
    let expired = "This model picker has expired. Run /model again.";

    let stranger = LocalAdapter::source("mallory", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, stranger, &wide, &id).await, "You are not authorized.");
    let carol = LocalAdapter::source("carol", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, carol, &wide, &id).await, expired);
    let other_chat = LocalAdapter::source("alice", ChatType::Group, Some("room"));
    assert_eq!(tap(&h, other_chat, &wide, &id).await, expired);
    let mut in_thread = alice();
    in_thread.thread_id = Some("t1".into());
    assert_eq!(tap(&h, in_thread, &wide, &id).await, expired);
    assert_eq!(tap(&h, alice(), &wide, "999").await, expired, "another message");
    assert_eq!(tap(&h, alice(), "mp:nope:provider:0", &id).await, expired);
    assert_eq!(tap(&h, alice(), "mp:broken", &id).await, "Invalid model selection.");
    let key = wide.split(':').nth(1).unwrap().to_string();
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:provider:99"), &id).await, "Invalid provider selection.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:select:0"), &id).await, "Invalid model selection.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:page:x"), &id).await, "Invalid model page.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:explode"), &id).await, "Invalid model selection.");
    assert_eq!(sent(&h, &id).text, picker.text, "nothing changed the picker");

    assert_eq!(tap(&h, alice(), &wide, &id).await, "");
    assert!(sent(&h, &id).text.starts_with("Provider: wide"));
}

#[tokio::test]
async fn a_picker_tap_waits_for_the_turn_to_end() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let reasoning = open_picker(&h, "/reasoning", "Pick one:").await;
    h.local.inject("alice", "!sleep 3");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        tap(&h, alice(), &button(&picker, "wide"), &picker.message_id).await,
        "The model change has to wait until the current turn ends."
    );
    assert_eq!(
        tap(&h, alice(), &button(&reasoning, "high"), &reasoning.message_id).await,
        "The change has to wait until the current turn ends."
    );
    h.local.inject("alice", "/model");
    h.local.wait_for("/model has to wait: I am still working.", WAIT).await.expect("busy refusal");
    h.local.inject("alice", "/stop");
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn the_reasoning_picker_sets_or_leaves_the_level() {
    let h = harness_with("", LocalAdapter::new(&["alice", "carol"])).await;
    let picker = open_picker(&h, "/reasoning", "Pick one:").await;
    assert_eq!(picker.text, "Reasoning effort: model default. Pick one:");
    assert!(labels(&picker).contains(&"✓ default".to_string()));
    let id = picker.message_id.clone();
    let high = button(&picker, "high");

    let carol = LocalAdapter::source("carol", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, carol, &high, &id).await, "This picker has expired. Run /reasoning again.");
    let key = high.split(':').nth(1).unwrap().to_string();
    assert_eq!(tap(&h, alice(), &format!("rp:{key}:set:extreme"), &id).await, "Invalid reasoning selection.");

    assert_eq!(tap(&h, alice(), &high, &id).await, "Reasoning effort set.");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Reasoning effort for this session: high");
    assert!(done.buttons.unwrap().is_empty());
    assert_eq!(tap(&h, alice(), &high, &id).await, "This picker has expired. Run /reasoning again.");

    let again = open_picker(&h, "/reasoning", "Pick one:").await;
    assert_eq!(again.text, "Reasoning effort: high. Pick one:");
    assert!(labels(&again).contains(&"✓ high".to_string()));
    assert_eq!(tap(&h, alice(), &button(&again, "Cancel"), &again.message_id).await, "");
    assert_eq!(sent(&h, &again.message_id).text, "Reasoning effort unchanged.");
    h.local.inject("alice", "/reasoning low");
    h.local.wait_for("Reasoning effort for this session: low", WAIT).await.expect("typed form still works");
}

#[tokio::test]
async fn diam_and_bicara_silence_initiative_and_the_operator_chat_is_noted() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let state = clite_cron::initiative::InitiativeState::for_home(&h.runner.paths);
    let quiet = || state.read().get("quiet_until").and_then(serde_json::Value::as_f64);
    h.local.inject("alice", "/diam 3h");
    h.local.wait_for("Oke, aku diam sampai", WAIT).await.expect("silenced for a while");
    assert!(quiet().is_some_and(|until| until > clite_cron::now() + 2.0 * 3600.0));
    assert!(state.read().get("last_user_at").is_some(), "a message in the operator chat is noted");
    h.local.inject("alice", "/bicara");
    h.local.wait_for("boleh memulai percakapan lagi", WAIT).await.expect("talking again");
    assert_eq!(quiet(), None);
    h.local.inject("alice", "/diam besok");
    h.local.wait_for("Durasinya tidak terbaca", WAIT).await.expect("bad duration");
    assert_eq!(quiet(), None);
    h.local.inject("alice", "/quiet");
    h.local.wait_for("sampai kamu kirim /bicara", WAIT).await.expect("silenced until /bicara");
    assert!(quiet().is_some());
}

#[tokio::test]
async fn the_operator_answers_a_proposal_from_the_chat() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let new = clite_cron::tasks::NewTask {
        title: "Tidy the downloads folder".into(),
        proposed: true,
        ..clite_cron::tasks::NewTask::new("Tidy it.")
    };
    let task = home.queue.add(new, clite_cron::now()).unwrap().unwrap();
    let id = clite_cron::tasks::id(&task).to_string();
    // Outside the operator chat the same words are an ordinary message.
    h.local.inject("bob", &format!("ya {id}"));
    h.local.wait_for(&format!("You said: ya {id}"), WAIT).await.expect("ordinary message");
    h.local.inject("alice", &format!("ya {id}"));
    h.local.wait_for(&format!("Approved — task {id}"), WAIT).await.expect("approved");
    assert_eq!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "pending");
}

#[tokio::test]
async fn dispatch_hooks_may_drop_or_rewrite_a_message() {
    let h = harness().await;
    let bus = clite_core::hooks::bus_for(&h.runner.paths.home);
    bus.register(
        "pre_gateway_dispatch",
        "filter",
        "filter",
        Arc::new(|args| {
            let event = &args["event"];
            assert_eq!(event["source"]["platform"], "local");
            Ok(match event["text"].as_str().unwrap_or("") {
                "spam" => Some(serde_json::json!({"action": "skip"})),
                "hi" => Some(serde_json::json!({"action": "rewrite", "text": "hello there"})),
                _ => None,
            })
        }),
    )
    .unwrap();
    h.local.inject("alice", "spam");
    h.local.inject("alice", "hi");
    let texts = h.local.wait_for("You said: hello there", WAIT).await.expect("rewritten");
    bus.unregister_plugin("filter");
    assert!(!has(&texts, "spam"), "{texts:?}");
}

#[tokio::test]
async fn a_reaction_in_the_operator_chat_is_feedback_on_a_suggestion() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, clite_cron::now());
    let source = alice();
    home.feedback.link_message(&reference, "local", &source.chat_id, "77");
    let like = vec!["👍".to_string()];
    let bob = LocalAdapter::source("bob", ChatType::Dm, None);
    assert_eq!(h.runner.handle_reaction(&bob, "77", &like), None, "not the operator chat");
    assert_eq!(h.runner.handle_reaction(&source, "78", &like), None, "not a suggestion");
    assert_eq!(h.runner.handle_reaction(&source, "77", &["🤔".to_string()]), None);
    assert_eq!(h.runner.handle_reaction(&source, "77", &like), Some("liked"));
    assert_eq!(home.feedback.stats("proposal:idea", 30.0, clite_cron::now())["liked"], 1.0);
}

/// Wait until `count` button presses were answered; the answers.
async fn wait_answers(local: &LocalAdapter, count: usize) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let answers = local.callback_answers();
        if answers.len() >= count {
            return answers;
        }
        assert!(tokio::time::Instant::now() < deadline, "only {answers:?} answered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn only_the_operator_can_press_the_autonomous_loops_buttons() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let entry =
        home.broker.request("t1", "clean", "run: rm -rf build", "it deletes files", clite_cron::now());
    let request = entry["id"].as_str().unwrap().to_string();
    let buttons = clite_cron::operator::approval_buttons(&request);
    h.runner
        .deliver_job_with_buttons("local:alice", None, "needs approval", "Approval needed", &buttons)
        .await
        .unwrap();
    let message = h.local.outbox().pop().unwrap();
    let keyboard = message.buttons.clone().expect("the buttons reach the chat");
    let yes = keyboard[0][0].data.clone().unwrap();
    assert_eq!(yes, format!("op:{request}:yes"));

    // Another allowed user, in another chat, cannot answer for the operator.
    h.local.press(LocalAdapter::source("bob", ChatType::Dm, None), &yes, &message.message_id);
    assert_eq!(wait_answers(&h.local, 1).await, vec!["You are not the operator of this agent."]);
    assert_eq!(home.broker.get(&request).unwrap()["status"], "pending");
    assert!(h.local.edits().is_empty());

    h.local.press(alice(), &yes, &message.message_id);
    assert_eq!(wait_answers(&h.local, 2).await[1], "Allowed.");
    let answered = home.broker.get(&request).unwrap();
    assert_eq!(answered["status"], "approved");
    assert!(answered["by"].as_str().unwrap().contains("local:alice"), "{answered}");
    let edited = sent(&h, &message.message_id);
    assert!(edited.text.contains("rm -rf build") && edited.text.contains("Allowed"), "{}", edited.text);
    assert_eq!(edited.buttons, Some(Vec::new()), "the buttons are removed");

    // A second press changes nothing; an unknown choice is not an operator answer.
    h.local.press(alice(), &format!("op:{request}:no"), &message.message_id);
    assert_eq!(wait_answers(&h.local, 3).await[2], "Already approved.");
    h.local.press(alice(), &format!("op:{request}:maybe"), &message.message_id);
    assert_eq!(wait_answers(&h.local, 4).await[3], "Unsupported action.");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "approved");
}

#[tokio::test]
async fn proposal_question_and_never_buttons_are_answered_from_the_operator_chat() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let proposal = home
        .queue
        .add(
            clite_cron::tasks::NewTask {
                title: "Tidy the downloads folder".into(),
                proposed: true,
                ..clite_cron::tasks::NewTask::new("Tidy it.")
            },
            now,
        )
        .unwrap()
        .unwrap();
    let id = clite_cron::tasks::id(&proposal).to_string();
    h.local.press(alice(), &format!("pp:{id}:yes"), "");
    assert_eq!(wait_answers(&h.local, 1).await[0], "Approved.");
    assert_eq!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "pending");

    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, now);
    h.local.press(alice(), &format!("fb:{reference}:never"), "");
    let answers = wait_answers(&h.local, 2).await;
    assert!(home.feedback.muted("proposal:idea", "Archive old mail", now).is_some(), "{answers:?}");

    h.local.press(alice(), "oq:no-such-task:cancel", "");
    assert_eq!(wait_answers(&h.local, 3).await[2], "This question is no longer open.");
}

#[tokio::test]
async fn c_lite_opens_the_conversation_and_the_reply_continues_from_it() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let question = "Deploy ke staging kemarin berhenti karena token. Mau dilanjutkan sekarang?";
    assert!(h.runner.post_initiative(question, "").await);
    let message = h.local.outbox().pop().unwrap();
    assert_eq!((message.chat_id.as_str(), message.text.as_str()), ("alice", question));
    assert_eq!(message.buttons, None, "no suggestion, no 'never again'");

    h.local.inject("alice", "ya, lanjut");
    h.local.wait_for("You said: ya, lanjut", WAIT).await.expect("the reply is a turn");
    let session = h.runner.session_for(&alice()).await.unwrap();
    let history: Vec<(clite_core::Role, String)> =
        session.runtime().history().into_iter().map(|m| (m.role, m.text().to_string())).collect();
    let asked = history.iter().position(|m| *m == (clite_core::Role::Assistant, question.to_string()));
    let replied =
        history.iter().position(|(role, text)| *role == clite_core::Role::User && text == "ya, lanjut");
    assert!(asked.is_some() && asked < replied, "{history:?}");
    let state = clite_cron::initiative::InitiativeState::for_home(&h.runner.paths);
    assert!(state.read().get("last_user_at").is_some(), "the user is now counted as active");
}

#[tokio::test]
async fn an_initiative_offers_never_again_and_a_reaction_to_it_is_an_answer() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let reference = home.feedback.remember("initiative:context", "the user's trip to Bali", None, now);
    assert!(h.runner.post_initiative("Jadi berangkat ke Bali minggu depan?", &reference).await);
    let message = h.local.outbox().pop().unwrap();
    let keyboard = message.buttons.clone().expect("never again");
    assert_eq!(keyboard[0][0].data.as_deref(), Some(format!("fb:{reference}:never").as_str()));

    let dislike = vec!["👎".to_string()];
    let bob = LocalAdapter::source("bob", ChatType::Dm, None);
    assert_eq!(h.runner.handle_reaction(&bob, &message.message_id, &dislike), None, "not the operator chat");
    assert_eq!(h.runner.handle_reaction(&alice(), &message.message_id, &dislike), Some("disliked"));
    assert_eq!(home.feedback.stats("initiative:", 30.0, now)["disliked"], 1.0);

    // Pressing "never again" under it mutes the subject.
    h.local.press(alice(), &format!("fb:{reference}:never"), &message.message_id);
    wait_answers(&h.local, 1).await;
    assert!(home.feedback.muted("initiative:context", "the user's trip to Bali", now).is_some());
}

#[tokio::test]
async fn a_suggestion_delivered_by_the_loop_is_linked_for_reactions() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, now);
    let buttons = serde_json::json!([clite_cron::feedback::never_button(&reference)]);
    h.runner
        .deliver_job_with_feedback(
            "local:alice",
            None,
            "C-lite",
            "Archive old mail?",
            Some(&buttons),
            &reference,
        )
        .await
        .unwrap();
    let message = h.local.outbox().pop().unwrap();
    assert!(message.buttons.is_some());
    assert_eq!(h.runner.handle_reaction(&alice(), &message.message_id, &["👍".to_string()]), Some("liked"));
    assert_eq!(home.feedback.stats("proposal:idea", 30.0, now)["liked"], 1.0);
}

#[tokio::test]
async fn no_initiative_without_an_operator_chat_while_a_turn_waits_or_when_it_cannot_be_sent() {
    let h = harness().await;
    assert!(h.runner.operator_source().is_none());
    assert!(!h.runner.post_initiative("Hello?", "").await, "no escalate_to and no home channel");
    assert!(h.local.outbox().is_empty());

    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    h.local.refuse_sends(true);
    assert!(!h.runner.post_initiative("Mau dilanjutkan?", "").await);
    h.local.refuse_sends(false);
    let session = h.runner.session_for(&alice()).await.unwrap();
    assert!(
        !session.runtime().history().iter().any(|m| m.text() == "Mau dilanjutkan?"),
        "a message that never arrived is not kept"
    );

    // A turn waiting for an approval is not interrupted by a question.
    h.local.inject("alice", "!terminal {\"command\": \"rm -rf build\"}");
    h.local.wait_for("Choose an approval option.", WAIT).await.expect("prompt");
    assert!(!h.runner.post_initiative("Mau dilanjutkan?", "").await);
    assert!(!h.local.texts().iter().any(|t| t == "Mau dilanjutkan?"));
}
