use std::time::{Duration, Instant};

use clite_agent::{SlashAction, SlashResult, TurnOutcome};
use clite_core::{AgentEvent, ApprovalChoice, ApprovalRequest, Message, StatusKind, SubagentEvent, Usage};
use serde_json::json;

use super::*;
use crate::input::{Key, KeyCode, Mods};

struct Harness {
    app: App,
    now: Instant,
}

impl Harness {
    fn new() -> Self {
        let now = Instant::now();
        let app = App::new(UiConfig::default(), default_catalog(), InputHistory::new(Vec::new()), now);
        Harness { app, now }
    }
    fn advance(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
    }
    fn send(&mut self, input: AppInput) -> Vec<Effect> {
        self.app.handle(input, self.now)
    }
    fn key(&mut self, key: Key) -> Vec<Effect> {
        self.send(AppInput::Key(key))
    }
    fn code(&mut self, code: KeyCode) -> Vec<Effect> {
        self.key(Key::plain(code))
    }
    fn typ(&mut self, text: &str) -> Vec<Effect> {
        let mut fx = Vec::new();
        for c in text.chars() {
            fx.extend(self.key(Key::ch(c)));
        }
        fx
    }
    fn submit(&mut self, text: &str) -> Vec<Effect> {
        self.typ(text);
        self.code(KeyCode::Enter)
    }
    fn agent(&mut self, event: AgentEvent) {
        let turn_id = self.app.turn_id;
        self.send(AppInput::Agent { turn_id, event });
    }
    fn finish(&mut self, final_text: &str) -> Vec<Effect> {
        let turn_id = self.app.turn_id;
        self.send(AppInput::TurnDone {
            turn_id,
            outcome: Ok(TurnOutcome {
                final_text: final_text.into(),
                interrupted: false,
                error: None,
                usage: Usage::default(),
                iterations: 1,
                unread: vec![],
            }),
        })
    }
    fn slash_done(&mut self, line: &str, result: SlashResult, history: Option<Vec<Message>>) -> Vec<Effect> {
        self.send(AppInput::SlashDone { line: line.into(), result, history })
    }
}

fn submitted(fx: &[Effect]) -> Vec<String> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::SubmitTurn { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn enter_submits_and_shift_enter_adds_a_line() {
    let mut h = Harness::new();
    h.typ("hello");
    h.key(Key::new(KeyCode::Enter, Mods::SHIFT));
    h.typ("world");
    h.key(Key::new(KeyCode::Enter, Mods::ALT));
    h.key(Key::ctrl('j'));
    assert_eq!(h.app.composer.text(), "hello\nworld\n\n");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(submitted(&fx), vec!["hello\nworld\n\n".to_string()]);
    assert!(h.app.composer.is_empty());
    assert!(h.app.busy());
}

#[test]
fn foot_shift_enter_through_the_parser() {
    // foot sends CSI 27;2;13~ for Shift+Enter.
    let mut parser = crate::input::Parser::default();
    let events = parser.feed(b"a\x1b[27;2;13~b");
    let mut h = Harness::new();
    for e in events {
        if let crate::input::InputEvent::Key(k) = e {
            h.key(k);
        }
    }
    assert_eq!(h.app.composer.text(), "a\nb");
    assert!(!h.app.busy());
}

#[test]
fn ctrl_enter_submits_and_backslash_continues() {
    let mut h = Harness::new();
    h.typ("one\\");
    h.code(KeyCode::Enter);
    assert_eq!(h.app.composer.text(), "one\n");
    h.typ("two");
    let fx = h.key(Key::new(KeyCode::Enter, Mods::CTRL));
    assert_eq!(submitted(&fx), vec!["one\ntwo".to_string()]);
}

#[test]
fn blank_drafts_do_nothing() {
    let mut h = Harness::new();
    h.typ("   ");
    assert!(h.code(KeyCode::Enter).is_empty());
    assert!(!h.app.busy());
}

#[test]
fn history_walks_back_and_restores_the_draft() {
    let mut h = Harness::new();
    h.submit("first");
    h.finish("ok");
    h.submit("second");
    h.finish("ok");
    h.typ("draft");
    h.code(KeyCode::Up);
    assert_eq!(h.app.composer.text(), "second");
    h.code(KeyCode::Up);
    assert_eq!(h.app.composer.text(), "first");
    h.code(KeyCode::Down);
    assert_eq!(h.app.composer.text(), "second");
    h.code(KeyCode::Down);
    assert_eq!(h.app.composer.text(), "draft");
}

#[test]
fn history_persists_to_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tui_history");
    {
        let now = Instant::now();
        let mut app = App::new(UiConfig::default(), default_catalog(), InputHistory::load(&path), now);
        for c in "remember me".chars() {
            app.handle(AppInput::Key(Key::ch(c)), now);
        }
        app.handle(AppInput::Key(Key::plain(KeyCode::Enter)), now);
    }
    let again = InputHistory::load(&path);
    assert_eq!(again.entries(), &["remember me".to_string()]);
}

#[test]
fn messages_sent_during_a_turn_queue_and_run_after() {
    let mut h = Harness::new();
    h.submit("first");
    let fx = h.submit("second");
    assert!(submitted(&fx).is_empty());
    assert_eq!(h.app.queue.len(), 1);
    let fx = h.finish("done");
    assert_eq!(submitted(&fx), vec!["second".to_string()]);
    assert!(h.app.queue.is_empty());
    assert!(h.app.busy());
}

#[test]
fn queue_can_be_trimmed() {
    let mut h = Harness::new();
    h.submit("first");
    h.submit("a");
    h.submit("b");
    h.submit("c");
    h.key(Key::ctrl('x'));
    assert_eq!(h.app.queue.iter().cloned().collect::<Vec<_>>(), vec!["b", "c"]);
    h.key(Key::ctrl('q'));
    assert!(h.app.queue.is_empty());
}

#[test]
fn interrupt_mode_interrupts_then_runs() {
    let mut h = Harness::new();
    h.app.ui.busy_input_mode = BusyInputMode::Interrupt;
    h.submit("first");
    let fx = h.submit("second");
    assert!(fx.contains(&Effect::Interrupt));
    assert_eq!(h.app.queue.len(), 1);
}

#[test]
fn slash_commands_while_busy_go_to_the_runtime_unless_client_side() {
    let mut h = Harness::new();
    h.submit("work");
    // /model with no argument opens a picker when idle; during a turn the runtime refuses it.
    let fx = h.submit("/model");
    assert_eq!(fx, vec![Effect::Slash("/model".into())]);
    let refusal = SlashResult {
        text: "Wait for the current turn to finish.".into(),
        is_error: true,
        ..Default::default()
    };
    h.slash_done("/model", refusal, None);
    let last = h.app.transcript.items().last().unwrap().kind.clone();
    assert!(
        matches!(last, ItemKind::System { level: Level::Error, ref body, .. } if body == "Wait for the current turn to finish.")
    );
    // Busy-allowed commands run.
    let fx = h.submit("/usage");
    assert_eq!(fx, vec![Effect::Slash("/usage".into())]);
    assert!(h.app.queue.is_empty(), "a command is never queued");
}

#[test]
fn idle_model_and_sessions_open_pickers() {
    let mut h = Harness::new();
    assert_eq!(h.submit("/model"), vec![Effect::LoadModels]);
    h.send(AppInput::Models(ModelChoices::single("p", "b", vec!["a".into(), "b".into(), "c".into()])));
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!(picker.selected, 1);
    h.code(KeyCode::Down);
    let fx = h.code(KeyCode::Enter);
    assert_eq!(fx, vec![Effect::Slash("/model c".into())]);
    assert!(h.app.picker.is_none());
    h.slash_done("/model c", SlashResult::default(), None);
    assert_eq!(h.submit("/resume"), vec![Effect::LoadSessions]);
    assert_eq!(h.submit("/sessions"), vec![Effect::LoadSessions]);
}

fn two_providers() -> ModelChoices {
    ModelChoices {
        provider: "deepseek".into(),
        current: "deepseek-chat".into(),
        groups: vec![
            ModelGroup {
                provider: "deepseek".into(),
                label: "DeepSeek".into(),
                models: vec!["deepseek-chat".into(), "deepseek-reasoner".into()],
            },
            ModelGroup {
                provider: "acme".into(),
                label: "Acme".into(),
                models: vec!["large".into(), "small".into()],
            },
            ModelGroup { provider: "empty".into(), label: "Empty".into(), models: vec![] },
        ],
    }
}

#[test]
fn the_model_picker_goes_provider_first_then_model() {
    let mut h = Harness::new();
    h.submit("/model");
    h.send(AppInput::Models(two_providers()));
    // Providers first, the one in use selected; one with no models is left out.
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!(picker.kind, PickerKind::Provider);
    assert_eq!(picker.items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), vec!["DeepSeek", "Acme"]);
    assert_eq!(picker.selected, 0);
    assert_eq!(picker.items[1].detail, "2 models");
    // Down, Enter: Acme's models, under the provider list.
    h.code(KeyCode::Down);
    assert!(h.code(KeyCode::Enter).is_empty());
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!(picker.kind, PickerKind::Model);
    assert_eq!(picker.title, "Switch model › Acme");
    assert!(picker.parent.is_some());
    // ← goes back to the providers as they were left.
    h.code(KeyCode::Left);
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!((picker.kind, picker.selected), (PickerKind::Provider, 1));
    // → opens it again; a model of another provider is sent with its provider.
    h.code(KeyCode::Right);
    h.code(KeyCode::Down);
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::Slash("/model acme:small".into())]);
    assert!(h.app.picker.is_none() && h.app.model_choices.is_none());
}

#[test]
fn a_model_of_the_provider_in_use_is_sent_bare_and_esc_steps_back() {
    let mut h = Harness::new();
    h.submit("/model");
    h.send(AppInput::Models(two_providers()));
    h.code(KeyCode::Enter);
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!(picker.selected, 0, "opens on the model in use");
    assert!(picker.items[0].current);
    // Esc in the model list is a step back; Esc in the provider list closes.
    h.code(KeyCode::Esc);
    assert_eq!(h.app.picker.as_ref().unwrap().kind, PickerKind::Provider);
    h.code(KeyCode::Enter);
    h.code(KeyCode::Down);
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::Slash("/model deepseek-reasoner".into())]);
    h.slash_done("/model deepseek-reasoner", SlashResult::default(), None);
    h.submit("/model");
    h.send(AppInput::Models(two_providers()));
    h.code(KeyCode::Esc);
    assert!(h.app.picker.is_none());
}

#[test]
fn one_ready_provider_opens_its_models_at_once() {
    let mut h = Harness::new();
    h.submit("/model");
    let mut one = two_providers();
    one.groups.truncate(1);
    h.send(AppInput::Models(one));
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!((picker.kind, picker.title.as_str()), (PickerKind::Model, "Switch model"));
    assert!(picker.parent.is_none());
    // With no step to go back to, Esc closes.
    h.code(KeyCode::Esc);
    assert!(h.app.picker.is_none());
}

#[test]
fn new_clears_transcript_and_title_at_once() {
    let mut h = Harness::new();
    h.app.status.title = "Old title".into();
    h.submit("hello");
    h.agent(AgentEvent::Delta { text: "hi".into() });
    h.finish("hi");
    assert!(!h.app.transcript.is_empty());
    let fx = h.submit("/new");
    assert_eq!(fx, vec![Effect::Slash("/new".into())]);
    let result = SlashResult {
        text: "New session started.".into(),
        action: Some(SlashAction::NewSession),
        data: json!({"session_id": "s2"}),
        is_error: false,
    };
    h.slash_done("/new", result, Some(vec![]));
    assert_eq!(h.app.status.title, "");
    assert_eq!(h.app.status.session_id, "s2");
    assert!(
        h.app
            .transcript
            .items()
            .iter()
            .all(|i| !matches!(i.kind, ItemKind::User(_) | ItemKind::Assistant { .. }))
    );
    assert!(h.app.status_state().title.is_empty());
}

#[test]
fn title_events_set_the_status_bar_only() {
    let mut h = Harness::new();
    h.submit("hello");
    let before = h.app.transcript.items().len();
    h.agent(AgentEvent::Status { kind: StatusKind::Title, text: "Greeting".into() });
    assert_eq!(h.app.status.title, "Greeting");
    assert_eq!(h.app.transcript.items().len(), before);
}

#[test]
fn events_of_an_old_turn_are_dropped() {
    let mut h = Harness::new();
    h.submit("one");
    let old = h.app.turn_id;
    h.finish("done");
    h.submit("two");
    let n = h.app.transcript.items().len();
    h.send(AppInput::Agent { turn_id: old, event: AgentEvent::Delta { text: "late".into() } });
    assert_eq!(h.app.transcript.items().len(), n);
}

#[test]
fn background_subagents_keep_their_pane_after_the_turn() {
    let mut h = Harness::new();
    h.submit("one");
    let old = h.app.turn_id;
    let start = json!({"index": 0, "spawn_id": "bg", "goal": "dig", "background": true});
    h.agent(AgentEvent::Subagent { event: SubagentEvent::Start, payload: start });
    h.finish("started it");
    assert_eq!(h.app.agents.running(), 1);
    h.submit("two");
    let n = h.app.transcript.items().len();
    let tool = json!({"spawn_id": "bg", "tool": "read_file", "background": true});
    h.send(AppInput::Agent {
        turn_id: old,
        event: AgentEvent::Subagent { event: SubagentEvent::Tool, payload: tool },
    });
    assert_eq!(h.app.agents.slots[0].tool_count, 1);
    assert_eq!(h.app.transcript.items().len(), n, "an old turn's events stay out of the transcript");
    let done = json!({"spawn_id": "bg", "status": "completed", "background": true});
    h.send(AppInput::Agent {
        turn_id: old,
        event: AgentEvent::Subagent { event: SubagentEvent::Complete, payload: done },
    });
    assert_eq!(h.app.agents.running(), 0);
}

#[test]
fn streaming_with_a_notice_stays_one_answer() {
    let mut h = Harness::new();
    h.submit("q");
    h.agent(AgentEvent::Delta { text: "Hello ".into() });
    h.agent(AgentEvent::Status { kind: StatusKind::Retry, text: "Retrying in 2s".into() });
    h.agent(AgentEvent::Delta { text: "world".into() });
    h.agent(AgentEvent::Message { message: Message::assistant("Hello world") });
    h.finish("Hello world");
    let answers: Vec<String> = h
        .app
        .transcript
        .items()
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(answers, vec!["Hello world".to_string()]);
}

#[test]
fn ctrl_c_clears_then_warns_then_exits() {
    let mut h = Harness::new();
    h.typ("draft");
    assert!(h.key(Key::ctrl('c')).is_empty());
    assert!(h.app.composer.is_empty());
    assert!(h.key(Key::ctrl('c')).is_empty());
    assert!(h.app.exit_is_armed());
    h.advance(500);
    assert_eq!(h.key(Key::ctrl('c')), vec![Effect::Quit(0)]);
}

#[test]
fn ctrl_c_arm_expires() {
    let mut h = Harness::new();
    h.key(Key::ctrl('c'));
    h.advance(2500);
    h.send(AppInput::Tick);
    assert!(!h.app.exit_is_armed());
    assert!(h.key(Key::ctrl('c')).is_empty());
}

#[test]
fn ctrl_c_during_a_turn_interrupts_first() {
    let mut h = Harness::new();
    h.submit("long job");
    assert_eq!(h.key(Key::ctrl('c')), vec![Effect::Interrupt]);
    assert_eq!(h.key(Key::ctrl('c')), vec![Effect::Quit(0)]);
}

#[test]
fn ctrl_d_exits_only_on_an_empty_draft() {
    let mut h = Harness::new();
    h.typ("ab");
    h.code(KeyCode::Left);
    assert!(h.key(Key::ctrl('d')).is_empty());
    assert_eq!(h.app.composer.text(), "a");
    h.key(Key::ctrl('u'));
    assert_eq!(h.key(Key::ctrl('d')), vec![Effect::Quit(0)]);
}

#[test]
fn esc_interrupts_a_running_turn_once() {
    let mut h = Harness::new();
    h.submit("go");
    assert_eq!(h.code(KeyCode::Esc), vec![Effect::Interrupt]);
    assert!(h.code(KeyCode::Esc).is_empty());
    let turn_id = h.app.turn_id;
    h.send(AppInput::TurnDone {
        turn_id,
        outcome: Ok(TurnOutcome {
            final_text: String::new(),
            interrupted: true,
            error: None,
            usage: Usage::default(),
            iterations: 1,
            unread: vec![],
        }),
    });
    assert!(matches!(h.app.transcript.items().last().unwrap().kind, ItemKind::Interrupted));
}

#[test]
fn tab_completes_slash_commands() {
    let mut h = Harness::new();
    h.typ("/he");
    h.code(KeyCode::Tab);
    assert_eq!(h.app.composer.text(), "/help ");
    assert!(h.app.popup().is_empty(), "a space closes the menu");
    h.key(Key::ctrl('u'));
    h.typ("/q");
    // queue and quit share "qu": Tab first extends to it, then picks.
    h.code(KeyCode::Tab);
    assert_eq!(h.app.composer.text(), "/qu");
    h.code(KeyCode::Down);
    h.code(KeyCode::Tab);
    assert_eq!(h.app.composer.text(), "/quit ");
    h.key(Key::ctrl('u'));
    h.typ("/st");
    h.code(KeyCode::Tab);
    assert_eq!(h.app.composer.text(), "/status ");
}

#[test]
fn slash_popup_filters_and_esc_dismisses() {
    let mut h = Harness::new();
    h.typ("/");
    let all = h.app.popup().len();
    assert!(all > 10);
    h.typ("un");
    let names: Vec<String> = h.app.popup().iter().map(|i| h.app.catalog[*i].name.clone()).collect();
    assert_eq!(names[0], "undo");
    h.code(KeyCode::Esc);
    assert!(h.app.popup().is_empty());
    h.typ("d");
    assert!(!h.app.popup().is_empty(), "typing reopens it");
}

#[test]
fn enter_on_the_popup_runs_the_highlighted_command() {
    let mut h = Harness::new();
    h.typ("/und");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(fx, vec![Effect::Slash("/undo".into())]);
    // A command that needs an argument is completed, not run.
    h.typ("/que");
    assert!(h.code(KeyCode::Enter).is_empty());
    assert_eq!(h.app.composer.text(), "/queue ");
}

#[test]
fn paths_are_messages_not_commands() {
    let mut h = Harness::new();
    let fx = h.submit("/usr/bin/env is where");
    assert_eq!(submitted(&fx), vec!["/usr/bin/env is where".to_string()]);
}

#[test]
fn question_mark_on_an_empty_draft_opens_help() {
    let mut h = Harness::new();
    h.typ("?");
    assert!(h.app.show_help);
    assert!(h.app.composer.is_empty());
    h.code(KeyCode::Esc);
    assert!(!h.app.show_help);
    h.typ("why?");
    assert_eq!(h.app.composer.text(), "why?");
}

fn request(choices: Vec<ApprovalChoice>) -> ApprovalRequest {
    ApprovalRequest {
        command: "rm -rf /tmp/x".into(),
        description: "recursive delete".into(),
        pattern_keys: vec![],
        choices,
        tool_name: "terminal".into(),
    }
}

#[test]
fn approval_cards_answer_in_order() {
    let mut h = Harness::new();
    h.submit("go");
    h.typ("half typed");
    h.send(AppInput::Approval { id: 1, request: request(vec![ApprovalChoice::Once, ApprovalChoice::Deny]) });
    h.send(AppInput::Approval { id: 2, request: request(ApprovalChoice::ALL.to_vec()) });
    // Typed right away: held back by the guard.
    assert!(h.typ("o").is_empty());
    assert!(h.code(KeyCode::Enter).is_empty());
    h.advance(600);
    assert!(h.typ("a").is_empty(), "always was not offered on the first card");
    assert_eq!(h.typ("o"), vec![Effect::AnswerApproval { id: 1, choice: ApprovalChoice::Once }]);
    // The second card's guard started when it was shown.
    assert!(h.typ("a").is_empty());
    h.advance(600);
    assert_eq!(h.typ("a"), vec![Effect::AnswerApproval { id: 2, choice: ApprovalChoice::Always }]);
    assert!(h.app.dialogs.is_empty());
    assert_eq!(h.app.composer.text(), "half typed", "the draft is untouched");
}

#[test]
fn shift_tab_on_a_card_switches_the_mode_and_keeps_the_card() {
    let mut h = Harness::new();
    h.submit("go");
    h.send(AppInput::Approval { id: 3, request: request(ApprovalChoice::ALL.to_vec()) });
    h.advance(600);
    assert_eq!(h.code(KeyCode::BackTab), vec![Effect::CycleMode]);
    assert_eq!(h.app.dialogs.len(), 1, "the card still waits for its answer");
    // The selection did not move: Enter still answers with the first choice.
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::AnswerApproval { id: 3, choice: ApprovalChoice::Once }]);
}

#[test]
fn esc_and_ctrl_c_deny_a_card_without_exiting() {
    let mut h = Harness::new();
    h.submit("go");
    h.send(AppInput::Approval { id: 7, request: request(vec![]) });
    assert_eq!(h.code(KeyCode::Esc), vec![Effect::AnswerApproval { id: 7, choice: ApprovalChoice::Deny }]);
    h.send(AppInput::Approval { id: 8, request: request(vec![]) });
    assert_eq!(h.key(Key::ctrl('c')), vec![Effect::AnswerApproval { id: 8, choice: ApprovalChoice::Deny }]);
    assert!(!h.app.exit_is_armed());
}

#[test]
fn clarify_takes_a_choice_or_text() {
    let mut h = Harness::new();
    h.send(AppInput::Clarify {
        id: 3,
        question: "Which?".into(),
        choices: vec!["red".into(), "blue".into()],
    });
    h.advance(600);
    h.code(KeyCode::Down);
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::AnswerClarify { id: 3, answer: Some("blue".into()) }]);
    h.send(AppInput::Clarify { id: 4, question: "Name?".into(), choices: vec![] });
    h.advance(600);
    h.send(AppInput::Paste("Ada".into()));
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::AnswerClarify { id: 4, answer: Some("Ada".into()) }]);
}

#[test]
fn retry_reloads_history_then_submits() {
    let mut h = Harness::new();
    h.submit("question");
    h.finish("answer");
    h.submit("/retry");
    let result = SlashResult {
        text: "question".into(),
        action: Some(SlashAction::Submit("question".into())),
        ..Default::default()
    };
    let fx = h.slash_done("/retry", result, Some(vec![]));
    assert_eq!(submitted(&fx), vec!["question".to_string()]);
    let users = h.app.transcript.items().iter().filter(|i| matches!(i.kind, ItemKind::User(_))).count();
    assert_eq!(users, 1, "the old exchange is gone, the retried one shows once");
}

#[test]
fn undo_reloads_history() {
    let mut h = Harness::new();
    h.submit("a");
    h.finish("b");
    let result = SlashResult { text: "Removed the last exchange.".into(), ..Default::default() };
    h.slash_done("/undo", result, Some(vec![]));
    assert!(h.app.transcript.items().iter().all(|i| !matches!(i.kind, ItemKind::User(_))));
}

#[test]
fn copy_uses_the_last_answer() {
    let mut h = Harness::new();
    h.key(Key::ctrl('y'));
    assert_eq!(h.app.flash_text().unwrap().0, "Nothing to copy yet");
    h.submit("q");
    h.agent(AgentEvent::Delta { text: "the answer".into() });
    h.finish("the answer");
    assert_eq!(h.key(Key::ctrl('y')), vec![Effect::Copy("the answer".into())]);
}

#[test]
fn verbose_changes_tool_progress() {
    let mut h = Harness::new();
    let result = SlashResult {
        text: "Tool progress: off".into(),
        data: json!({"tool_progress": "off"}),
        ..Default::default()
    };
    h.slash_done("/verbose off", result, None);
    assert_eq!(h.app.transcript.tool_progress, ToolProgress::Off);
}

#[test]
fn scrolling_pages_and_follows() {
    let mut h = Harness::new();
    h.app.note_metrics(Metrics { total_lines: 100, viewport: 20 });
    h.code(KeyCode::PageUp);
    assert_eq!(h.app.scroll, Scroll::Top(62));
    assert_eq!(h.app.unseen_lines(), 18);
    h.send(AppInput::Mouse(crate::input::Mouse { kind: crate::input::MouseKind::ScrollDown, x: 0, y: 0 }));
    assert_eq!(h.app.scroll, Scroll::Top(65));
    h.code(KeyCode::PageDown);
    assert_eq!(h.app.scroll, Scroll::Follow);
    h.code(KeyCode::PageUp);
    h.code(KeyCode::Esc);
    assert_eq!(h.app.scroll, Scroll::Follow);
}

#[test]
fn status_reflects_the_running_turn() {
    let mut h = Harness::new();
    h.send(AppInput::Info(RuntimeInfo {
        model: "m".into(),
        provider: "p".into(),
        session_id: "abc".into(),
        title: "T".into(),
        mode: "auto".into(),
        context_used: 10,
        context_total: 100,
        ..Default::default()
    }));
    h.submit("go");
    h.advance(300);
    h.agent(AgentEvent::ToolStart {
        call_id: "1".into(),
        name: "terminal".into(),
        args: json!({"command": "ls"}),
    });
    h.agent(AgentEvent::Usage {
        usage: Usage { input_tokens: 100, output_tokens: 5, cache_read_tokens: 50, ..Default::default() },
        model: "m".into(),
    });
    let s = h.app.status_state();
    assert!(s.busy && s.mode == "auto");
    assert_eq!(s.activity, "running terminal");
    assert_eq!(s.input_tokens, 150);
    assert_eq!(s.ttft, Some(Duration::from_millis(300)));
    h.advance(200);
    h.finish("");
    let s = h.app.status_state();
    assert!(!s.busy);
    assert_eq!(s.latency, Some(Duration::from_millis(500)));
    assert_eq!(s.output_tokens, 5);
}

#[test]
fn ctrl_t_toggles_reasoning() {
    let mut h = Harness::new();
    assert!(!h.app.ui.show_reasoning);
    h.key(Key::ctrl('t'));
    assert!(h.app.ui.show_reasoning);
}

#[test]
fn mouse_command_toggles_capture() {
    let mut h = Harness::new();
    assert_eq!(h.submit("/mouse"), vec![Effect::SetMouse(false)]);
    assert_eq!(h.submit("/mouse"), vec![Effect::SetMouse(true)]);
}

#[test]
fn interrupting_refuses_waiting_cards() {
    let mut h = Harness::new();
    h.submit("go");
    h.send(AppInput::Approval { id: 5, request: request(vec![]) });
    h.send(AppInput::Clarify { id: 6, question: "?".into(), choices: vec![] });
    // /stop from the runtime.
    let fx = h.slash_done(
        "/stop",
        SlashResult { text: "Stopping…".into(), action: Some(SlashAction::Stop), ..Default::default() },
        None,
    );
    assert!(fx.contains(&Effect::Interrupt));
    assert!(fx.contains(&Effect::AnswerApproval { id: 5, choice: ApprovalChoice::Deny }));
    assert!(fx.contains(&Effect::AnswerClarify { id: 6, answer: None }));
    assert!(h.app.dialogs.is_empty());
}

#[test]
fn late_titles_of_an_old_session_are_ignored() {
    let mut h = Harness::new();
    h.submit("one");
    let old = h.app.turn_id;
    h.finish("done");
    // A title made in the background after the turn ended still lands.
    h.send(AppInput::Agent {
        turn_id: old,
        event: AgentEvent::Status { kind: StatusKind::Title, text: "First".into() },
    });
    assert_eq!(h.app.status.title, "First");
    let result = SlashResult { action: Some(SlashAction::NewSession), ..Default::default() };
    h.slash_done("/new", result, None);
    h.send(AppInput::Agent {
        turn_id: old,
        event: AgentEvent::Status { kind: StatusKind::Title, text: "Stale".into() },
    });
    assert_eq!(h.app.status.title, "");
}

#[test]
fn session_picker_resumes_the_pick() {
    let mut h = Harness::new();
    h.app.status.session_id = "s1".into();
    let session = |id: &str, title: &str| clite_state::SessionInfo {
        id: id.into(),
        title: title.into(),
        source: "tui".into(),
        model: "m".into(),
        parent_id: None,
        created_at: 0.0,
        updated_at: 0.0,
        message_count: 4,
        usage: Usage::default(),
        pinned: false,
        archived: false,
    };
    h.send(AppInput::Sessions(vec![
        session("s1", "Current"),
        session("s2", ""),
        session("s3", "Parser work"),
    ]));
    let picker = h.app.picker.as_ref().unwrap();
    assert_eq!(picker.selected, 0, "opens on the current session");
    assert_eq!(picker.items[1].label, "(untitled)");
    h.typ("parser");
    assert_eq!(h.code(KeyCode::Enter), vec![Effect::Slash("/resume s3".into())]);
    // The resume lands: the transcript is the other session's, the old title is gone.
    h.app.status.title = "Current".into();
    let result = SlashResult {
        text: "Resumed Parser work.".into(),
        action: Some(SlashAction::Resumed),
        data: json!({"session_id": "s3"}),
        is_error: false,
    };
    h.slash_done(
        "/resume s3",
        result,
        Some(vec![Message::user("old question"), Message::assistant("old answer")]),
    );
    assert_eq!(h.app.status.session_id, "s3");
    assert_eq!(h.app.status.title, "");
    assert!(matches!(&h.app.transcript.items()[0].kind, ItemKind::User(t) if t == "old question"));
}

#[test]
fn no_sessions_says_so() {
    let mut h = Harness::new();
    h.send(AppInput::Sessions(vec![]));
    assert!(h.app.picker.is_none());
    assert!(
        matches!(&h.app.transcript.items()[0].kind, ItemKind::System { body, .. } if body == "No saved sessions yet.")
    );
}

#[test]
fn dragging_selects_and_letting_go_copies() {
    use crate::input::{Mouse, MouseKind};
    use crate::selection::Selection;
    let mut h = Harness::new();
    let m = |kind, x, y| AppInput::Mouse(Mouse { kind, x, y });
    h.send(m(MouseKind::Press, 2, 1));
    h.send(m(MouseKind::Drag, 8, 3));
    assert_eq!(h.app.selection, Some(Selection { anchor: (2, 1), head: (8, 3) }));
    let fx = h.app.handle(m(MouseKind::Release, 9, 3), std::time::Instant::now());
    assert_eq!(fx, vec![Effect::CopySelection(Selection { anchor: (2, 1), head: (9, 3) })]);
    assert_eq!(h.app.selection, None);
    h.app.note_copied(12);
    assert_eq!(h.app.flash_text().unwrap().0, "Copied 12 characters");
}

#[test]
fn a_click_copies_nothing() {
    use crate::input::{Mouse, MouseKind};
    let mut h = Harness::new();
    h.send(AppInput::Mouse(Mouse { kind: MouseKind::Press, x: 4, y: 4 }));
    let fx = h
        .app
        .handle(AppInput::Mouse(Mouse { kind: MouseKind::Release, x: 4, y: 4 }), std::time::Instant::now());
    assert!(fx.is_empty());
    assert_eq!(h.app.selection, None);
}

#[test]
fn a_message_queued_during_a_turn_is_answered_at_once() {
    use crate::app::transcript::ItemKind;
    let mut h = Harness::new();
    h.submit("cek stok resin PLA di gudang");
    h.submit("bikin laporan penjualan");
    let notices: Vec<String> = h
        .app
        .transcript
        .items()
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("Bos"), "{notices:?}");
    assert!(notices[0].contains("“cek stok resin PLA di gudang”"), "{notices:?}");
    assert!(notices[0].contains("“bikin laporan penjualan”"), "{notices:?}");
}

/// End the running turn, in which the user added `unread` too late to be read.
fn finish_with_unread(h: &mut Harness, unread: &[&str]) -> Vec<Effect> {
    let turn_id = h.app.turn_id;
    h.send(AppInput::TurnDone {
        turn_id,
        outcome: Ok(TurnOutcome {
            final_text: "done".into(),
            interrupted: false,
            error: None,
            usage: Usage::default(),
            iterations: 1,
            unread: unread.iter().map(|t| t.to_string()).collect(),
        }),
    })
}

#[test]
fn what_a_turn_did_not_read_is_said_next() {
    let mut h = Harness::new();
    h.submit("go");
    h.submit("later");
    assert_eq!(submitted(&finish_with_unread(&mut h, &["one more", "and this"])), vec!["one more"]);
    assert_eq!(submitted(&h.finish("ok")), vec!["and this"]);
    assert_eq!(submitted(&h.finish("ok")), vec!["later"]);
}

fn slash_result(action: Option<SlashAction>) -> SlashResult {
    SlashResult { text: "Done.".into(), action, ..SlashResult::default() }
}

#[test]
fn what_is_typed_behind_a_command_waits_for_it() {
    let mut h = Harness::new();
    assert_eq!(h.submit("/compress"), vec![Effect::Slash("/compress".into())]);
    // Neither a message nor a command that changes the conversation gets in between...
    assert!(submitted(&h.submit("first")).is_empty());
    assert!(h.submit("/undo").is_empty());
    assert!(submitted(&h.submit("second")).is_empty());
    assert_eq!(h.app.waiting().collect::<Vec<_>>(), ["first", "/undo", "second"]);
    // ... but one that only looks does.
    assert_eq!(h.submit("/usage"), vec![Effect::Slash("/usage".into())]);
    h.slash_done("/usage", slash_result(None), None);
    assert_eq!(h.app.waiting().count(), 3, "its end is not the end of the other");

    let fx = h.slash_done("/compress", slash_result(None), Some(vec![Message::user("the summary")]));
    assert_eq!(submitted(&fx), ["first"]);
    assert!(fx.contains(&Effect::Slash("/undo".into())), "{fx:?}");
    assert!(
        matches!(&h.app.transcript.items().last().unwrap().kind, ItemKind::User(t) if t == "first"),
        "the reloaded history does not swallow it"
    );
    assert_eq!(h.app.waiting().collect::<Vec<_>>(), ["second"]);
    // `/undo` is refused during the turn; what was typed behind it follows the turn.
    h.slash_done("/undo", SlashResult { is_error: true, ..slash_result(None) }, None);
    assert_eq!(submitted(&h.finish("ok")), ["second"]);
}

#[test]
fn a_message_behind_new_belongs_to_the_new_session() {
    let mut h = Harness::new();
    h.submit("/new");
    assert!(submitted(&h.submit("hello")).is_empty());
    let fx = h.slash_done("/new", slash_result(Some(SlashAction::NewSession)), Some(vec![]));
    assert_eq!(submitted(&fx), ["hello"]);
    assert_eq!(h.app.transcript.items().iter().filter(|i| matches!(i.kind, ItemKind::User(_))).count(), 1);
}

#[test]
fn a_turn_that_ends_during_a_command_starts_no_other() {
    let mut h = Harness::new();
    h.submit("go");
    h.submit("next");
    h.submit("/undo");
    // The runtime took `/undo` just as the turn ended.
    assert!(submitted(&h.finish("ok")).is_empty());
    let fx = h.slash_done("/undo", slash_result(None), Some(vec![]));
    assert_eq!(submitted(&fx), ["next"]);
}

#[test]
fn held_lines_can_be_dropped() {
    let mut h = Harness::new();
    h.submit("/compress");
    h.submit("one");
    h.submit("two");
    h.submit("three");
    h.key(Key::ctrl('x'));
    assert_eq!(h.app.waiting().collect::<Vec<_>>(), ["two", "three"]);
    h.key(Key::ctrl('q'));
    assert_eq!(h.app.waiting().count(), 0);
}

#[test]
fn a_withdrawn_question_leaves_the_screen() {
    let mut h = Harness::new();
    h.submit("go");
    for id in [1, 2, 3] {
        h.send(AppInput::Clarify { id, question: format!("question {id}"), choices: vec![] });
    }
    h.send(AppInput::Withdrawn { id: 2 });
    h.send(AppInput::Withdrawn { id: 1 });
    assert_eq!(h.app.dialogs.iter().map(Dialog::id).collect::<Vec<_>>(), [3]);
    assert!(h.app.flash_text().unwrap().0.contains("unanswered"));
    // The one below it was not on screen until now, so it is guarded like a new one.
    assert!(h.key(Key::ctrl('c')).contains(&Effect::AnswerClarify { id: 3, answer: None }));
    h.send(AppInput::Withdrawn { id: 3 });
    assert!(h.app.dialogs.is_empty());
}

#[test]
fn a_runtime_notice_is_shown_as_a_warning() {
    let mut h = Harness::new();
    h.send(AppInput::Notice { title: "auto".into(), text: "config.yaml sets approvals.ask to all".into() });
    let shown = format!("{:?}", h.app.transcript);
    assert!(shown.contains("approvals.ask to all"), "{shown}");
}
