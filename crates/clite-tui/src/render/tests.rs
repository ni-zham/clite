use std::time::{Duration, Instant};

use clite_agent::{SlashAction, SlashResult, TurnOutcome};
use clite_core::{AgentEvent, ApprovalChoice, ApprovalRequest, Message, StatusKind, Usage};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use super::*;
use crate::app::composer::InputHistory;
use crate::app::{AppInput, RuntimeInfo, UiConfig, default_catalog};
use crate::input::{Key, KeyCode};
use crate::text::width;

fn app() -> App {
    let now = Instant::now();
    let mut app = App::new(UiConfig::default(), default_catalog(), InputHistory::new(Vec::new()), now);
    app.handle(
        AppInput::Info(RuntimeInfo {
            model: "claude-sonnet-4".into(),
            provider: "anthropic".into(),
            session_id: "20261213_abcdef12".into(),
            title: "Parser fix".into(),
            cwd: "/home/me/proj".into(),
            home: "/home/me".into(),
            context_used: 30_000,
            context_total: 200_000,
            ..Default::default()
        }),
        now,
    );
    app
}

/// Draw `app` on a `w`×`h` screen; return the rows as text.
fn screen(app: &mut App, w: u16, h: u16) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut renderer = Renderer::new();
    let theme = Theme::plain();
    // Twice: the first frame measures, the second uses the measurement (as the driver does).
    for _ in 0..2 {
        let mut report = DrawReport::default();
        term.draw(|f| report = renderer.draw(f, app, &theme)).unwrap();
        app.note_metrics(report.metrics);
        app.note_clarify_rows(report.clarify_rows);
    }
    let buf = term.backend().buffer().clone();
    (0..h)
        .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
        .collect()
}

fn key(app: &mut App, k: Key) {
    let now = app.now;
    app.handle(AppInput::Key(k), now);
}

fn typ(app: &mut App, s: &str) {
    for c in s.chars() {
        key(app, Key::ch(c));
    }
}

fn send(app: &mut App, input: AppInput) {
    let now = app.now;
    app.handle(input, now);
}

fn finish(app: &mut App, text: &str) {
    let turn_id = app.turn_id;
    send(
        app,
        AppInput::TurnDone {
            turn_id,
            outcome: Ok(TurnOutcome {
                final_text: text.into(),
                interrupted: false,
                error: None,
                usage: Usage::default(),
                iterations: 1,
                unread: vec![],
            }),
        },
    );
}

fn agent(app: &mut App, event: AgentEvent) {
    let turn_id = app.turn_id;
    send(app, AppInput::Agent { turn_id, event });
}

fn joined(rows: &[String]) -> String {
    rows.join("\n")
}

#[test]
fn wide_start_screen() {
    let mut a = app();
    let rows = screen(&mut a, 140, 24);
    let s = joined(&rows);
    assert!(s.contains("C-lite (Rust)"), "{s}");
    assert!(s.contains("claude-sonnet-4 · anthropic"));
    assert!(s.contains("~/proj"));
    assert!(s.contains("❯ Ask anything"));
    assert!(s.contains("? for shortcuts"));
    let last = rows.last().unwrap();
    assert!(
        last.contains("claude-sonnet-4") && last.contains("ctx") && last.contains("Parser fix"),
        "{last}"
    );
    assert!(rows.iter().all(|r| width(r) <= 140));
}

#[test]
fn narrow_screen_keeps_the_prompt_space_and_splits_the_status() {
    for w in [12u16, 20, 30, 44] {
        let mut a = app();
        typ(&mut a, "hello");
        let rows = screen(&mut a, w, 16);
        assert!(rows.iter().any(|r| r.starts_with("❯ hel")), "{w}: {rows:#?}");
        assert!(rows.iter().all(|r| width(r) <= w as usize));
    }
    let mut a = app();
    let rows = screen(&mut a, 40, 16);
    // Two status rows: model above, metrics below.
    assert!(rows[14].contains("claude"), "{rows:#?}");
    assert!(rows[15].contains("ctx"), "{rows:#?}");
}

#[test]
fn a_conversation_renders_in_order() {
    let mut a = app();
    typ(&mut a, "list files");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(
        &mut a,
        AgentEvent::ToolStart {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls"}),
        },
    );
    agent(
        &mut a,
        AgentEvent::ToolComplete {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls"}),
            result: json!({"output": "a\nb\nc", "exit_code": 0}).to_string(),
            seconds: 0.2,
        },
    );
    agent(&mut a, AgentEvent::Delta { text: "There are **three** files.".into() });
    let rows = screen(&mut a, 80, 30);
    let s = joined(&rows);
    let user = s.find("❯ list files").expect("user line");
    let tool = s.find("terminal(ls)").expect("tool line");
    let answer = s.find("● There are three files.").expect("answer");
    assert!(user < tool && tool < answer, "{s}");
    assert!(s.contains("esc to interrupt"), "{s}");
    finish(&mut a, "There are **three** files.");
    let s = joined(&screen(&mut a, 80, 30));
    assert_eq!(s.matches("There are three files.").count(), 1, "{s}");
    assert!(!s.contains("esc to interrupt"));
}

#[test]
fn a_notice_mid_stream_does_not_split_the_answer() {
    let mut a = app();
    typ(&mut a, "q");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(&mut a, AgentEvent::Delta { text: "alpha beta".into() });
    agent(&mut a, AgentEvent::Status { kind: StatusKind::Retry, text: "Retrying after a timeout".into() });
    agent(&mut a, AgentEvent::Delta { text: " gamma".into() });
    let rows = screen(&mut a, 80, 30);
    let s = joined(&rows);
    assert!(s.contains("● alpha beta gamma"), "{s}");
    assert!(s.find("Retrying").unwrap() < s.find("alpha").unwrap());
}

#[test]
fn new_clears_the_title_on_screen() {
    let mut a = app();
    typ(&mut a, "hi");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(&mut a, AgentEvent::Delta { text: "hello".into() });
    finish(&mut a, "hello");
    assert!(joined(&screen(&mut a, 140, 20)).contains("Parser fix"));
    send(
        &mut a,
        AppInput::SlashDone {
            line: "/new".into(),
            result: SlashResult {
                text: "Started a new session.".into(),
                action: Some(SlashAction::NewSession),
                data: json!({"session_id": "s2"}),
                is_error: false,
            },
            history: Some(vec![]),
        },
    );
    let s = joined(&screen(&mut a, 140, 20));
    assert!(!s.contains("Parser fix"), "{s}");
    assert!(!s.contains("hello"), "{s}");
    assert!(s.contains("Started a new session."));
}

#[test]
fn slash_menu_shows_matching_commands() {
    let mut a = app();
    typ(&mut a, "/mo");
    let s = joined(&screen(&mut a, 80, 24));
    assert!(s.contains("❯ /mode"), "{s}");
    assert!(s.contains("/model"));
    assert!(s.contains("/mouse"));
    assert!(!s.contains("/undo"));
}

#[test]
fn approval_card_shows_only_offered_choices() {
    let mut a = app();
    let req = ApprovalRequest {
        command: "rm -rf build".into(),
        description: "recursive delete".into(),
        pattern_keys: vec![],
        choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
        tool_name: "terminal".into(),
    };
    send(&mut a, AppInput::Approval { id: 1, request: req.clone() });
    let s = joined(&screen(&mut a, 80, 24));
    assert!(s.contains("$ rm -rf build"), "{s}");
    assert!(s.contains("o once") && s.contains("d deny"));
    assert!(!s.contains("always") && !s.contains("this session"));
    assert!(s.contains("Asked every time: a yes here is not remembered."));
    let mut b = app();
    send(
        &mut b,
        AppInput::Approval {
            id: 2,
            request: ApprovalRequest { choices: ApprovalChoice::ALL.to_vec(), ..req },
        },
    );
    let s = joined(&screen(&mut b, 80, 24));
    assert!(s.contains("s this session") && s.contains("a always"));
    assert!(!s.contains("Asked every time"));
    // Narrow: the answers go one per row, inside the box.
    let rows = screen(&mut b, 24, 24);
    assert!(rows.iter().all(|r| width(r) <= 24));
    assert!(rows.iter().any(|r| r.contains("a always")));
}

#[test]
fn model_picker_renders_and_filters() {
    let mut a = app();
    send(
        &mut a,
        AppInput::Models(crate::app::ModelChoices::single(
            "openai",
            "gpt-4o",
            vec!["gpt-4o".into(), "gpt-4o-mini".into(), "o3".into()],
        )),
    );
    let s = joined(&screen(&mut a, 80, 24));
    assert!(s.contains("Switch model"));
    assert!(s.contains("❯ gpt-4o"), "{s}");
    typ(&mut a, "mini");
    let s = joined(&screen(&mut a, 80, 24));
    assert!(s.contains("gpt-4o-mini") && !s.contains(" o3"), "{s}");
}

#[test]
fn the_provider_step_shows_counts_and_the_model_step_its_provider() {
    use crate::app::{ModelChoices, ModelGroup};
    let mut a = app();
    send(
        &mut a,
        AppInput::Models(ModelChoices {
            provider: "openai".into(),
            current: "gpt-4o".into(),
            groups: vec![
                ModelGroup {
                    provider: "openai".into(),
                    label: "OpenAI".into(),
                    models: vec!["gpt-4o".into()],
                },
                ModelGroup {
                    provider: "acme".into(),
                    label: "Acme".into(),
                    models: vec!["acme-large".into(), "acme-small".into()],
                },
            ],
        }),
    );
    let s = joined(&screen(&mut a, 90, 24));
    assert!(s.contains("Switch model") && s.contains("❯ OpenAI"), "{s}");
    assert!(s.contains("1 model · gpt-4o in use") && s.contains("2 models"), "{s}");
    assert!(s.contains("enter or → open"), "{s}");
    key(&mut a, Key::plain(KeyCode::Down));
    key(&mut a, Key::plain(KeyCode::Enter));
    let s = joined(&screen(&mut a, 90, 24));
    assert!(s.contains("Switch model › Acme") && s.contains("acme-small"), "{s}");
    assert!(s.contains("← or esc back"), "{s}");
}

#[test]
fn queued_messages_show_above_the_composer() {
    let mut a = app();
    typ(&mut a, "first");
    key(&mut a, Key::plain(KeyCode::Enter));
    typ(&mut a, "second");
    key(&mut a, Key::plain(KeyCode::Enter));
    let s = joined(&screen(&mut a, 80, 24));
    assert!(s.contains("⧗ 1 queued · next: second"), "{s}");
}

#[test]
fn help_overlay() {
    let mut a = app();
    typ(&mut a, "?");
    let s = joined(&screen(&mut a, 90, 50));
    assert!(s.contains("Shortcuts") && s.contains("ctrl+t") && s.contains("/model"), "{s}");
}

#[test]
fn scrolling_shows_the_unseen_count() {
    let mut a = app();
    for i in 0..30 {
        send(&mut a, AppInput::History(vec![]));
        let _ = i;
    }
    let msgs: Vec<Message> = (0..40)
        .flat_map(|i| [Message::user(format!("question {i}")), Message::assistant(format!("answer {i}"))])
        .collect();
    send(&mut a, AppInput::History(msgs));
    let s = joined(&screen(&mut a, 60, 20));
    assert!(s.contains("answer 39"));
    key(&mut a, Key::plain(KeyCode::PageUp));
    let s = joined(&screen(&mut a, 60, 20));
    assert!(!s.contains("answer 39"), "{s}");
    assert!(s.contains("more lines below"), "{s}");
}

#[test]
fn ctrl_c_warning_in_the_footer() {
    let mut a = app();
    key(&mut a, Key::ctrl('c'));
    assert!(joined(&screen(&mut a, 60, 20)).contains("Press Ctrl+C again to exit"));
    a.now += Duration::from_secs(3);
    let now = a.now;
    a.handle(AppInput::Tick, now);
    assert!(!joined(&screen(&mut a, 60, 20)).contains("Press Ctrl+C again"));
}

#[test]
fn links_are_reported_for_osc8() {
    let mut a = app();
    typ(&mut a, "q");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(&mut a, AgentEvent::Delta { text: "See [the docs](https://example.com/docs).".into() });
    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let mut r = Renderer::new();
    let mut report = DrawReport::default();
    term.draw(|f| report = r.draw(f, &a, &Theme::plain())).unwrap();
    let link = report.links.iter().find(|l| &*l.url == "https://example.com/docs").expect("link placed");
    let buf = term.backend().buffer().clone();
    let at: String = (link.x..link.x + link.width).map(|x| buf[(x, link.y)].symbol().to_string()).collect();
    assert_eq!(at, "the docs");
}

#[test]
fn cursor_sits_after_the_draft() {
    let mut a = app();
    typ(&mut a, "abc");
    let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
    let mut r = Renderer::new();
    let mut report = DrawReport::default();
    term.draw(|f| report = r.draw(f, &a, &Theme::plain())).unwrap();
    let (x, y) = report.cursor.unwrap();
    assert_eq!(x, 5);
    let buf = term.backend().buffer().clone();
    assert_eq!(buf[(0, y)].symbol(), "❯");
}

#[test]
#[ignore]
fn dump_screens() {
    let mut a = app();
    typ(&mut a, "list the files and explain");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(&mut a, AgentEvent::Reasoning { text: "Let me look.".into() });
    agent(
        &mut a,
        AgentEvent::ToolStart {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls -la src"}),
        },
    );
    agent(
        &mut a,
        AgentEvent::ToolComplete {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls -la src"}),
            result: json!({"output": "a\nb\nc", "exit_code": 0}).to_string(),
            seconds: 0.21,
        },
    );
    agent(
        &mut a,
        AgentEvent::ToolStart {
            call_id: "2".into(),
            name: "patch".into(),
            args: json!({"path": "src/main.rs"}),
        },
    );
    agent(&mut a, AgentEvent::ToolComplete { call_id: "2".into(), name: "patch".into(), args: json!({"path": "src/main.rs"}), result: json!({"success": true, "diff": "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@\n-old line\n+new line"}).to_string(), seconds: 0.05 });
    agent(&mut a, AgentEvent::Delta { text: "## Summary\n\nThere are **three** files:\n\n- `a` — first\n- `b` — second\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n\nSee [docs](https://example.com).".into() });
    finish(&mut a, "");
    typ(&mut a, "next question");
    for (w, h) in [(90u16, 40u16), (34, 30), (22, 20)] {
        println!("{}", "=".repeat(w as usize));
        for r in screen(&mut a, w, h) {
            println!("{r}");
        }
    }
    send(
        &mut a,
        AppInput::Approval {
            id: 1,
            request: ApprovalRequest {
                command: "rm -rf build && make".into(),
                description: "recursive delete".into(),
                pattern_keys: vec![],
                choices: ApprovalChoice::ALL.to_vec(),
                tool_name: "terminal".into(),
            },
        },
    );
    println!("{}", "=".repeat(90));
    for r in screen(&mut a, 90, 24) {
        println!("{r}");
    }
}

#[test]
fn subagent_panes_show_while_subagents_work() {
    let mut a = app();
    typ(&mut a, "research it");
    key(&mut a, Key::plain(KeyCode::Enter));
    let turn_id = a.turn_id;
    for (i, goal) in ["read the gate", "read the agent"].iter().enumerate() {
        send(
            &mut a,
            AppInput::Agent {
                turn_id,
                event: AgentEvent::Subagent {
                    event: clite_core::SubagentEvent::Start,
                    payload: json!({"index": i, "spawn_id": format!("s{i}"), "goal": goal, "model": "m"}),
                },
            },
        );
    }
    send(
        &mut a,
        AppInput::Agent {
            turn_id,
            event: AgentEvent::Subagent {
                event: clite_core::SubagentEvent::Tool,
                payload: json!({"index": 0, "spawn_id": "s0", "tool": "read_file", "args": "path=gate.rs"}),
            },
        },
    );
    let s = joined(&screen(&mut a, 120, 40));
    assert!(s.contains("╭─ 1 read the gate") && s.contains("╭─ 2 read the agent"), "{s}");
    assert!(s.contains("› read_file path=gate.rs"), "{s}");

    // Ctrl+G hides them, and again shows them.
    key(&mut a, Key::ctrl('g'));
    let s = joined(&screen(&mut a, 120, 40));
    assert!(!s.contains("╭─ 1 read the gate"), "{s}");
    key(&mut a, Key::ctrl('g'));
    assert!(joined(&screen(&mut a, 120, 40)).contains("╭─ 1 read the gate"));

    // A short screen gets a line per agent; the transcript keeps some rows.
    let s = joined(&screen(&mut a, 120, 13));
    assert!(!s.contains("╭─ 1"), "{s}");
    assert!(s.contains("1 read the gate"), "{s}");

    // The turn ends: the panes go.
    finish(&mut a, "done");
    let s = joined(&screen(&mut a, 120, 40));
    assert!(!s.contains("╭─ 1 read the gate"), "{s}");
}

/// A short exchange: one user message, then a tool call and an answer.
fn exchange(a: &mut App) {
    typ(a, "list files");
    key(a, Key::plain(KeyCode::Enter));
    agent(
        a,
        AgentEvent::ToolStart {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls"}),
        },
    );
    agent(
        a,
        AgentEvent::ToolComplete {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls"}),
            result: json!({"output": "a\nb", "exit_code": 0}).to_string(),
            seconds: 0.1,
        },
    );
    agent(
        a,
        AgentEvent::Delta {
            text: "There are two files, and the second one is the longer of the pair.".into(),
        },
    );
    finish(a, "There are two files, and the second one is the longer of the pair.");
}

#[test]
fn each_message_opens_with_a_light_rule() {
    let mut a = app();
    exchange(&mut a);
    let w = 60u16;
    let rows = screen(&mut a, w, 40);
    let s = joined(&rows);
    let you = rows.iter().position(|r| r.starts_with("    ╭─ you ")).expect("user rule");
    let agent = rows.iter().position(|r| r.starts_with("clite ─")).expect("agent rule");
    // Tight: text right under the rule, the next speaker's rule right under the text.
    assert!(rows[you + 1].starts_with("    ❯ list files"), "{s}");
    assert_eq!(agent, you + 2, "{s}");
    // The user's rule reaches the right edge; the agent's stops short of it with its tail.
    assert_eq!(width(&rows[you]), w as usize, "{s}");
    assert_eq!(width(&rows[agent]), w as usize - 4, "{s}");
    assert!(rows[agent].ends_with('╮'), "{s}");
    // The tool call and the answer share the agent's one rule.
    assert_eq!(s.matches("clite ─").count(), 1, "{s}");
    let after = joined(&rows[agent..]);
    assert!(after.contains("terminal(ls)") && after.contains("● There are two files"), "{s}");
    // The answer wraps inside the agent's column.
    for r in &rows[agent + 1..] {
        if r.starts_with('─') {
            break;
        }
        assert!(width(r) <= w as usize - 4, "{r:?}");
    }
}

#[test]
fn a_second_message_opens_a_new_rule() {
    let mut a = app();
    exchange(&mut a);
    typ(&mut a, "and the third?");
    key(&mut a, Key::plain(KeyCode::Enter));
    agent(&mut a, AgentEvent::Delta { text: "There is none.".into() });
    let s = joined(&screen(&mut a, 60, 60));
    assert_eq!(s.matches("╭─ you").count(), 2, "{s}");
    assert_eq!(s.matches("clite ─").count(), 2, "{s}");
    assert!(s.find("and the third?").unwrap() < s.rfind("clite ─").unwrap(), "{s}");
}

#[test]
fn frames_follow_a_resize_and_drop_when_too_narrow() {
    let mut a = app();
    exchange(&mut a);
    for w in [80u16, 40, 24] {
        let rows = screen(&mut a, w, 40);
        let top = rows.iter().find(|r| r.starts_with("clite ─")).unwrap_or_else(|| panic!("{w}: {rows:#?}"));
        assert_eq!(width(top), w as usize - 4, "{w}");
        assert!(rows.iter().all(|r| width(r) <= w as usize), "{w}: {rows:#?}");
    }
    let rows = screen(&mut a, 20, 40);
    let s = joined(&rows);
    assert!(!s.contains("╭─ you") && !s.contains("clite ─"), "{s}");
    assert!(rows.iter().any(|r| r.starts_with("❯ list files")), "{s}");
}

#[test]
fn user_and_agent_rules_differ_in_colour() {
    let mut a = app();
    exchange(&mut a);
    let theme = Theme::default_dark();
    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    let mut renderer = Renderer::new();
    for _ in 0..2 {
        let mut report = DrawReport::default();
        term.draw(|f| report = renderer.draw(f, &a, &theme)).unwrap();
        a.note_metrics(report.metrics);
    }
    let buf = term.backend().buffer().clone();
    let row = |prefix: &str| {
        (0..40u16)
            .find(|&y| {
                (0..60u16).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().starts_with(prefix)
            })
            .unwrap()
    };
    let you = buf[(4, row("    ╭─ you"))].fg;
    let clite = buf[(0, row("clite ─"))].fg;
    assert_eq!(you, theme.frame_user.fg.unwrap());
    assert_eq!(clite, theme.frame_agent.fg.unwrap());
    assert_ne!(you, clite);
}

#[test]
fn scrolling_up_keeps_rows_in_bounds() {
    let mut a = app();
    for _ in 0..4 {
        exchange(&mut a);
    }
    let rows = screen(&mut a, 50, 20);
    assert!(rows.iter().all(|r| width(r) <= 50));
    a.scroll_up(7);
    let rows = screen(&mut a, 50, 20);
    let s = joined(&rows);
    assert!(s.contains("clite ─") || s.contains("╭─ you"), "{s}");
    assert!(rows.iter().all(|r| width(r) <= 50), "{s}");
}

#[test]
fn slash_output_is_not_framed_as_anyone() {
    use crate::app::transcript::ItemKind;
    let system =
        ItemKind::System { title: "t".into(), body: "b".into(), level: crate::app::transcript::Level::Info };
    assert_eq!(speaker(&system), None);
    assert_eq!(speaker(&ItemKind::User("hi".into())), Some(Speaker::User));
    assert_eq!(speaker(&ItemKind::Error("boom".into())), Some(Speaker::Agent));
}

#[test]
fn the_clarify_box_lists_choices_and_a_row_for_ones_own_answer() {
    use crate::app::Effect;
    use crate::input::{Mouse, MouseKind};
    use clite_core::ClarifyChoice;
    let mut app = app();
    let t0 = app.now;
    let choices =
        vec![ClarifyChoice::with_description("main", "the stable branch"), ClarifyChoice::new("dev")];
    app.handle(AppInput::Clarify { id: 9, question: "Which branch?".into(), choices }, t0);
    let rows = screen(&mut app, 70, 24);
    let find = |needle: &str| {
        rows.iter().position(|r| r.contains(needle)).unwrap_or_else(|| panic!("{needle}: {rows:#?}"))
    };
    let main = find("❯ 1. main");
    assert_eq!(find("the stable branch"), main + 1, "the description sits under its choice");
    let dev = find("2. dev");
    let own = find("3. Type your own answer");
    assert!(find("1-3 pick") > own);
    // A click on a row picks it once the guard is over.
    let later = t0 + Duration::from_secs(1);
    let fx = app.handle(AppInput::Mouse(Mouse { kind: MouseKind::Press, x: 10, y: dev as u16 }), later);
    assert_eq!(fx, vec![Effect::AnswerClarify { id: 9, answer: Some("dev".into()) }]);
    assert!(app.dialogs.is_empty());
}

#[test]
fn the_own_answer_row_takes_typing_in_place() {
    use clite_core::ClarifyChoice;
    let mut app = app();
    let t0 = app.now;
    app.handle(
        AppInput::Clarify {
            id: 9,
            question: "Which branch?".into(),
            choices: vec![ClarifyChoice::new("main")],
        },
        t0,
    );
    typ(&mut app, "staging");
    let rows = screen(&mut app, 70, 24);
    assert!(rows.iter().any(|r| r.contains("❯ 2. staging")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.contains("  1. main")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.contains("enter send")), "{rows:#?}");
}
