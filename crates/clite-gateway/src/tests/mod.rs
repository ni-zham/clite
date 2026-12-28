//! Gateway behaviour, end to end through the local adapter and the mock provider.

use std::sync::Arc;
use std::time::Duration;

use clite_core::messaging::MessageGateway;
use clite_rpc::hub::DefaultFactory;

use crate::event::{Attachment, ChatType, MessageEvent};
use crate::local::LocalAdapter;
use crate::platform::Platform;
use crate::questions::parse_approval;
use crate::runner::{Runner, RunnerOptions, daily_reset_due};
use clite_core::ApprovalChoice;

mod operator;
mod pickers;
mod races;
mod runner;

const WAIT: Duration = Duration::from_secs(15);

struct Harness {
    dir: tempfile::TempDir,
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
    std::fs::write(home.join("config.yaml"), clite_core::config::with_questions_on(&config)).unwrap();
    start_at(dir, local).await
}

/// A gateway on the home in `dir`.
async fn start_at(dir: tempfile::TempDir, local: Arc<LocalAdapter>) -> Harness {
    let paths = clite_core::Paths::at(dir.path().join("home"));
    let mut factory = DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = Runner::new(RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(local.clone() as Arc<dyn Platform>).await.unwrap();
    runner.start();
    let work = dir.path().join("work");
    Harness { dir, runner, local, work }
}

async fn harness() -> Harness {
    harness_with("", LocalAdapter::new(&["alice"])).await
}

fn has(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|t| t.contains(needle))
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
