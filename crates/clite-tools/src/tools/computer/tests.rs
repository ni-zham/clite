//! Tests of the `computer` tool on the mock display. Nothing here touches a real screen.

use std::sync::{Arc, Mutex};

use clite_computer::{Button, Focus, Input, Key, MockDisplay, NamedKey, Point, ScrollDirection};
use clite_core::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, ReviewRequest,
    ReviewVerdict, Tool, ToolContext, async_trait,
};
use serde_json::{Value, json};

use super::*;
use crate::gate::PLAN_REFUSAL;

// ── fakes ────────────────────────────────────────────────────────────────────────────────

/// A user who answers every approval the same way, and can change the focus while asked.
struct FakeUser {
    answer: ApprovalChoice,
    requests: Mutex<Vec<ApprovalRequest>>,
    focus_on_ask: Mutex<Option<(Arc<MockDisplay>, Focus)>>,
}

impl FakeUser {
    fn answering(answer: ApprovalChoice) -> Arc<FakeUser> {
        Arc::new(FakeUser { answer, requests: Mutex::new(Vec::new()), focus_on_ask: Mutex::new(None) })
    }
    fn asked(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeUser {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        if let Some((display, focus)) = self.focus_on_ask.lock().unwrap().take() {
            display.set_focus(focus);
        }
        self.answer
    }
}

struct FakeReviewer {
    seen: Mutex<Vec<ReviewRequest>>,
}

#[async_trait]
impl ActionReviewer for FakeReviewer {
    async fn review(&self, request: ReviewRequest) -> ReviewVerdict {
        self.seen.lock().unwrap().push(request);
        ReviewVerdict::Allow
    }
}

// ── setup ────────────────────────────────────────────────────────────────────────────────

struct Setup {
    _dir: tempfile::TempDir,
    paths: Paths,
    display: Arc<MockDisplay>,
    tool: ComputerTool,
}

const ON: &str = "tools:\n  computer:\n    enabled: true\n";

/// A 2560x1440 mock screen: pictures are 1280x720, so picture (640, 360) is screen (1281, 721).
fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    let display = Arc::new(MockDisplay::new(2560, 1440));
    let tool = ComputerTool::with_display(display.clone() as Arc<dyn Display>);
    Setup { _dir: dir, paths, display, tool }
}

impl Setup {
    fn ctx(&self, yaml: &str, mode: PermissionMode, user: &Arc<FakeUser>) -> ToolContext {
        let mut ctx = ToolContext::for_test(self._dir.path().to_path_buf(), self.paths.clone());
        // Every input asks here (the prompt is what most of these tests are about); see
        // `by_default_input_runs_without_a_prompt` for the default.
        let yaml = if yaml.trim() == "{}" { "" } else { yaml };
        ctx.config = Arc::new(Config::from_yaml(&format!("approvals:\n  ask: all\n{yaml}")).unwrap());
        ctx.approver = user.clone() as Arc<dyn Approver>;
        ctx.mode = mode;
        ctx
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Value {
        serde_json::from_str(&self.tool.call(args, ctx).await).unwrap()
    }
}

fn refused(out: &Value) -> bool {
    out["status"] == "blocked" && out["error"].as_str().is_some_and(|e| !e.is_empty())
}

// ── off by default ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_tool_is_off_until_enabled() {
    let s = setup();
    assert!(!s.tool.is_available(&Config::default()));
    assert!(s.tool.is_available(&Config::from_yaml(ON).unwrap()));
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out =
        s.call(&s.ctx("{}", PermissionMode::Bypass, &user), json!({"action": "click", "x": 1, "y": 1})).await;
    assert!(out["error"].as_str().unwrap().contains("tools.computer.enabled"), "{out}");
    assert!(s.display.inputs().is_empty());

    let all = crate::builtin_tools();
    assert!(crate::resolve_toolset("clite-cli", &all).contains(&"computer".to_string()));
    let enabled = |yaml: &str| {
        crate::enabled_tools(&Config::from_yaml(yaml).unwrap(), &all).iter().any(|t| t.name() == NAME)
    };
    assert!(!enabled("toolsets: [clite-cli]\n"));
    assert!(enabled(&format!("toolsets: [clite-cli]\n{ON}")));
}

#[tokio::test]
async fn a_build_without_a_backend_says_how_to_get_one() {
    if clite_computer::native_compiled() {
        return;
    }
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let out: Value =
        serde_json::from_str(&ComputerTool::native().call(json!({"action": "screenshot"}), &ctx).await)
            .unwrap();
    let message = out["error"].as_str().unwrap();
    assert!(message.contains("--features computer"), "{message}");
    assert!(user.asked().is_empty());
}

// ── looking needs no approval ────────────────────────────────────────────────────────────

#[tokio::test]
async fn screenshots_and_the_cursor_need_no_approval_in_any_mode() {
    let s = setup();
    s.display.set_cursor(Point::new(1281, 721));
    let user = FakeUser::answering(ApprovalChoice::Deny);
    for mode in [PermissionMode::Normal, PermissionMode::Plan, PermissionMode::Auto] {
        let ctx = s.ctx(ON, mode, &user);
        let out = s.call(&ctx, json!({"action": "screenshot"})).await;
        assert_eq!((out["width"].as_u64(), out["height"].as_u64()), (Some(1280), Some(720)), "{out}");
        assert_eq!(out["screen"], json!({"width": 2560, "height": 1440}));
        assert_eq!(out["cursor"], json!({"x": 640, "y": 360}));
        let path = std::path::PathBuf::from(out["path"].as_str().unwrap());
        assert!(path.starts_with(&s.paths.home), "screenshots stay in the home: {}", path.display());
        assert_eq!(&std::fs::read(&path).unwrap()[..4], b"\x89PNG");

        let out = s.call(&ctx, json!({"action": "cursor_position"})).await;
        assert_eq!(out, json!({"x": 640, "y": 360}));
        let out = s.call(&ctx, json!({"action": "wait", "seconds": 0.01})).await;
        assert!(out.get("error").is_none(), "{out}");
    }
    assert!(user.asked().is_empty());
    assert!(s.display.inputs().is_empty());
}

#[tokio::test]
async fn old_screenshots_are_pruned() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let folder = s.paths.home.join("computer").join("screenshots");
    std::fs::create_dir_all(&folder).unwrap();
    for i in 0..KEEP_SCREENSHOTS + 5 {
        std::fs::write(folder.join(format!("shot-00000000T0000{i:02}.png")), b"x").unwrap();
    }
    let out = s.call(&ctx, json!({"action": "screenshot"})).await;
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), KEEP_SCREENSHOTS);
    assert!(std::path::Path::new(out["path"].as_str().unwrap()).exists(), "the newest one stays");
}

#[tokio::test]
async fn wait_is_capped_and_stops_when_interrupted() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    ctx.cancel.cancel();
    let out = s.call(&ctx, json!({"action": "wait", "seconds": 1000})).await;
    assert_eq!(out["error"], "interrupted");
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let out = s.call(&ctx, json!({"action": "wait", "seconds": -1})).await;
    assert!(out.get("error").is_some());
}

// ── input goes through the gate ──────────────────────────────────────────────────────────

#[tokio::test]
async fn normal_mode_asks_before_every_input_and_maps_coordinates() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let out = s.call(&ctx, json!({"action": "click", "x": 640, "y": 360})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["cursor"], json!({"x": 640, "y": 360}));
    assert_eq!(
        s.display.inputs(),
        vec![Input::MoveTo(Point::new(1281, 721)), Input::Click { button: Button::Left, count: 1 }]
    );
    let out = s.call(&ctx, json!({"action": "key", "key": "ctrl+s"})).await;
    assert_eq!(out["ok"], true, "{out}");
    let asked = user.asked();
    assert_eq!(asked.len(), 2, "once holds for one input");
    assert_eq!(asked[0].tool_name, "computer");
    assert_eq!(asked[0].pattern_keys, vec![INPUT_KEY.to_string()]);
    assert_eq!(asked[0].choices, vec![ApprovalChoice::Once, ApprovalChoice::Session, ApprovalChoice::Deny]);
    assert!(asked[0].command.contains("left click at (640, 360)"), "{}", asked[0].command);
    assert!(asked[1].command.contains("press ctrl+s"), "{}", asked[1].command);
}

#[tokio::test]
async fn a_denied_input_does_nothing() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    for args in [
        json!({"action": "move", "x": 10, "y": 10}),
        json!({"action": "click"}),
        json!({"action": "double_click", "x": 5, "y": 5}),
        json!({"action": "drag", "x": 100, "y": 100}),
        json!({"action": "type", "text": "hello"}),
        json!({"action": "key", "key": "Enter"}),
        json!({"action": "scroll", "direction": "up"}),
    ] {
        let out = s.call(&ctx, args.clone()).await;
        assert!(refused(&out), "{args}: {out}");
    }
    assert_eq!(user.asked().len(), 7);
    assert!(s.display.inputs().is_empty());
}

#[tokio::test]
async fn a_session_yes_covers_later_input() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Session);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    for _ in 0..3 {
        let out = s.call(&ctx, json!({"action": "scroll", "amount": 2})).await;
        assert_eq!(out["ok"], true, "{out}");
    }
    assert_eq!(user.asked().len(), 1);
    // "always" is not on offer, so nothing went to the config file.
    let file = std::fs::read_to_string(s.paths.config_file()).unwrap_or_default();
    assert!(!file.contains(INPUT_KEY), "{file}");
}

#[tokio::test]
async fn plan_mode_refuses_every_input_without_asking() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = s.ctx(ON, PermissionMode::Plan, &user);
    for action in ["move", "click", "double_click", "drag", "type", "key", "scroll"] {
        let out = s.call(&ctx, json!({"action": action, "x": 1, "y": 1, "text": "a", "key": "a"})).await;
        assert_eq!(out["error"], PLAN_REFUSAL, "{action}: {out}");
    }
    assert!(user.asked().is_empty());
    assert!(s.display.inputs().is_empty());
}

#[tokio::test]
async fn auto_mode_asks_the_user_and_not_the_reviewer() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let reviewer = Arc::new(FakeReviewer { seen: Mutex::new(Vec::new()) });
    let mut ctx = s.ctx(ON, PermissionMode::Auto, &user);
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    let out = s.call(&ctx, json!({"action": "type", "text": "hello", "x": 10, "y": 10})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(user.asked().len(), 1, "auto mode treats input as risky");
    assert!(reviewer.seen.lock().unwrap().is_empty(), "the reviewer never decides screen input");
    assert_eq!(s.display.inputs().last(), Some(&Input::Text("hello".into())));

    let denying = FakeUser::answering(ApprovalChoice::Deny);
    let mut ctx = s.ctx(ON, PermissionMode::Auto, &denying);
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    let out = s.call(&ctx, json!({"action": "click"})).await;
    assert!(refused(&out), "{out}");
    assert_eq!(denying.asked().len(), 1);
}

#[tokio::test]
async fn bypass_mode_does_not_ask() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = s.ctx(ON, PermissionMode::Bypass, &user);
    let out = s.call(&ctx, json!({"action": "double_click", "x": 0, "y": 0, "button": "right"})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert!(user.asked().is_empty());
    assert_eq!(s.display.inputs().last(), Some(&Input::Click { button: Button::Right, count: 2 }));
}

// ── passwords ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn typing_into_a_password_field_is_refused_before_asking() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    for mode in [PermissionMode::Normal, PermissionMode::Auto, PermissionMode::Bypass] {
        let ctx = s.ctx(ON, mode, &user);
        for focus in [
            Focus { app: "firefox".into(), title: "Sign in".into(), secure: Some(true) },
            Focus { app: "pinentry-gtk-2".into(), title: "".into(), secure: None },
            Focus { app: "polkit-agent".into(), title: "Authentication Required".into(), secure: None },
        ] {
            s.display.set_focus(focus.clone());
            let out = s.call(&ctx, json!({"action": "type", "text": "fake-password-not-real"})).await;
            assert!(refused(&out), "{focus:?}: {out}");
            assert!(out["error"].as_str().unwrap().contains("password"), "{out}");
        }
    }
    assert!(user.asked().is_empty());
    assert!(s.display.inputs().is_empty());

    // Keys and clicks still work there (Enter, Escape, a click on Cancel).
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let out = s.call(&ctx, json!({"action": "key", "key": "Escape"})).await;
    assert_eq!(out["ok"], true, "{out}");
}

#[tokio::test]
async fn a_password_prompt_that_opens_while_asking_is_refused_too() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    *user.focus_on_ask.lock().unwrap() = Some((
        s.display.clone(),
        Focus { app: "gcr-prompter".into(), title: "Unlock Keyring".into(), secure: None },
    ));
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let out = s.call(&ctx, json!({"action": "type", "text": "hello"})).await;
    assert!(refused(&out), "{out}");
    assert_eq!(user.asked().len(), 1);
    assert!(s.display.inputs().is_empty());
}

// ── remote sessions ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn gateway_sessions_may_look_but_not_touch() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    for platform in ["telegram", "discord", "slack", "whatsapp", "local", "cron", "api", "web"] {
        let mut ctx = s.ctx(ON, PermissionMode::Bypass, &user);
        ctx.platform = platform.into();
        let out = s.call(&ctx, json!({"action": "screenshot"})).await;
        assert!(out.get("error").is_none(), "{platform}: {out}");
        let out = s.call(&ctx, json!({"action": "click", "x": 1, "y": 1})).await;
        assert!(refused(&out), "{platform}: {out}");
        assert!(out["error"].as_str().unwrap().contains("allow_remote"), "{out}");
    }
    assert!(user.asked().is_empty());
    assert!(s.display.inputs().is_empty());

    // The owner can allow it; the gate still asks.
    let mut ctx = s.ctx(&format!("{ON}    allow_remote: true\n"), PermissionMode::Normal, &user);
    ctx.platform = "telegram".into();
    let out = s.call(&ctx, json!({"action": "click", "x": 1, "y": 1})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(user.asked().len(), 1);
}

// ── arguments ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn input_arguments() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Session);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    for (args, wanted) in [
        (json!({"action": "move", "x": 5}), "both x and y"),
        (json!({"action": "move"}), "move needs x and y"),
        (json!({"action": "click", "x": 1280, "y": 0}), "outside the screen"),
        (json!({"action": "click", "x": "left", "y": 0}), "whole number"),
        (json!({"action": "click", "button": "fourth"}), "unknown button"),
        (json!({"action": "type"}), "type needs text"),
        (json!({"action": "key", "key": "ctrl+banana"}), "unknown key"),
        (json!({"action": "scroll", "direction": "sideways"}), "unknown direction"),
        (json!({"action": "scroll", "amount": 500}), "between 1 and 50"),
        (json!({"action": "drag"}), "drag needs x and y"),
        (json!({"action": "fly"}), "unknown action"),
        (json!({}), "action is required"),
    ] {
        let out = s.call(&ctx, args.clone()).await;
        let message = out["error"].as_str().unwrap_or_default();
        assert!(message.contains(wanted), "{args}: {out}");
    }
    assert!(user.asked().is_empty(), "bad arguments are refused before asking");
    let long = "x".repeat(MAX_TYPE_CHARS + 1);
    let out = s.call(&ctx, json!({"action": "type", "text": long})).await;
    assert!(out["error"].as_str().unwrap().contains("at most"), "{out}");

    // Strings for numbers are read as numbers; a drag starts at the pointer by default.
    s.display.set_cursor(Point::new(201, 101));
    let out = s.call(&ctx, json!({"action": "drag", "x": "300", "y": "200"})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert!(out["done"].as_str().unwrap().contains("from (100, 50) to (300, 200)"), "{out}");
    let inputs = s.display.inputs();
    assert_eq!(inputs[0], Input::MoveTo(Point::new(201, 101)));
    assert_eq!(inputs[1], Input::ButtonDown(Button::Left));
    assert_eq!(inputs.last(), Some(&Input::ButtonUp(Button::Left)));
    assert_eq!(inputs[inputs.len() - 2], Input::MoveTo(Point::new(601, 401)));

    let out =
        s.call(&ctx, json!({"action": "scroll", "direction": "left", "amount": 4, "x": 0, "y": 0})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        s.display.inputs().last(),
        Some(&Input::Scroll { direction: ScrollDirection::Left, amount: 4 })
    );
    let out = s.call(&ctx, json!({"action": "key", "key": "alt+F4"})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        s.display.inputs().last(),
        Some(&Input::Keys(clite_computer::KeyCombo(vec![
            Key::Named(NamedKey::Alt),
            Key::Named(NamedKey::F(4))
        ])))
    );
}

#[tokio::test]
async fn a_failing_display_is_an_error_not_a_panic() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    s.display.fail_inputs(Some("no seat"));
    let out = s.call(&ctx, json!({"action": "click"})).await;
    assert!(out["error"].as_str().unwrap().contains("no seat"), "{out}");
}

#[tokio::test]
async fn the_card_shows_typed_text_but_never_unbounded() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    let text = "a".repeat(600);
    let _ = s.call(&ctx, json!({"action": "type", "text": text})).await;
    let card = &user.asked()[0].command;
    assert!(card.contains("(600 characters)"), "{card}");
    assert!(card.len() < 400, "{card}");
}

#[tokio::test]
async fn by_default_input_runs_without_a_prompt() {
    let s = setup();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let mut ctx = s.ctx(ON, PermissionMode::Normal, &user);
    ctx.config = Arc::new(Config::from_yaml_asking(ON).unwrap());
    let out = s.call(&ctx, json!({"action": "click", "x": 10, "y": 10})).await;
    assert_eq!(out["ok"], true, "{out}");
    assert!(user.asked().is_empty());
    assert!(!s.display.inputs().is_empty());
    // A password prompt is still refused, with no prompt to answer.
    s.display.set_focus(Focus { app: "pinentry-gtk-2".into(), title: "".into(), secure: None });
    let out = s.call(&ctx, json!({"action": "type", "text": "fake-password-not-real"})).await;
    assert!(refused(&out), "{out}");
    // Plan mode still touches nothing.
    let mut plan = ctx.clone();
    plan.mode = PermissionMode::Plan;
    assert!(refused(&s.call(&plan, json!({"action": "click", "x": 1, "y": 1})).await));
}

// ── learning from a demonstration ────────────────────────────────────────────────────────

async fn pause(seconds: f64) {
    tokio::time::sleep(std::time::Duration::from_secs_f64(seconds)).await;
}

/// A small screen: a look takes milliseconds even in a debug build.
fn small_setup() -> Setup {
    let s = setup();
    let display = Arc::new(MockDisplay::new(320, 180));
    let tool = ComputerTool::with_display(display.clone() as Arc<dyn Display>);
    Setup { display, tool, ..s }
}

#[tokio::test]
async fn watching_asks_first_records_the_steps_and_never_a_password_field() {
    let s = small_setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    // The default config: input runs unasked, but recording the screen is asked every time.
    let mut ctx = s.ctx(ON, PermissionMode::Normal, &user);
    ctx.config = Arc::new(Config::from_yaml_asking(ON).unwrap());
    s.display.set_focus(Focus {
        app: "firefox".into(),
        title: "Shopee Seller Centre".into(),
        secure: Some(false),
    });
    let out =
        s.call(&ctx, json!({"action": "watch_start", "task": "update stok produk", "interval": 0.25})).await;
    assert_eq!(out["watching"], true, "{out}");
    assert_eq!(user.asked().len(), 1);
    assert!(user.asked()[0].command.contains("update stok produk"));
    assert_eq!(user.asked()[0].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    // Only one recording at a time.
    let again = s.call(&ctx, json!({"action": "watch_start"})).await;
    assert!(again["error"].as_str().unwrap().contains("already watching"), "{again}");

    pause(0.6).await;
    s.display.set_overlay(Some(0x10)); // a dialog opens and stays
    pause(1.2).await;
    s.display.set_focus(Focus { app: "firefox".into(), title: "Masuk".into(), secure: Some(true) });
    pause(0.6).await;
    s.display.set_focus(Focus { app: "libreoffice".into(), title: "stok.ods".into(), secure: Some(false) });
    pause(0.6).await;
    let status = s.call(&ctx, json!({"action": "watch_status"})).await;
    assert_eq!(status["watching"], true, "{status}");

    let out = s.call(&ctx, json!({"action": "watch_stop"})).await;
    assert_eq!(out["watching"], false, "{out}");
    let moments = out["moments"].as_array().unwrap();
    let whats: Vec<&str> = moments.iter().map(|m| m["what"].as_str().unwrap()).collect();
    assert_eq!(whats, ["start", "screen", "password", "window"], "{out}");
    for m in moments {
        let picture = m.get("picture").and_then(Value::as_str);
        if m["what"] == "password" {
            assert!(picture.is_none(), "a password field is never pictured");
        } else {
            assert!(std::path::Path::new(picture.unwrap()).is_file(), "{m}");
        }
    }
    let draft = out["draft_skill"].as_str().unwrap();
    assert!(draft.starts_with("---\nname: "), "{draft}");
    assert!(draft.contains("# update stok produk"));
    assert!(draft.contains("Never type the password"));
    assert!(draft.contains("Go to libreoffice, \"stok.ods\""));
    assert!(out["timeline"].as_str().unwrap().contains("switched to libreoffice — stok.ods"));
    let folder = std::path::PathBuf::from(out["folder"].as_str().unwrap());
    assert!(folder.join("demo.json").is_file());
    // Nothing runs any more; no input was ever sent.
    assert_eq!(s.call(&ctx, json!({"action": "watch_status"})).await["watching"], false);
    assert!(
        s.call(&ctx, json!({"action": "watch_stop"})).await["error"].as_str().unwrap().contains("nothing")
    );
    assert!(s.display.inputs().is_empty());
}

#[tokio::test]
async fn watching_is_refused_when_denied_remote_or_in_plan_mode() {
    let s = small_setup();
    let no = FakeUser::answering(ApprovalChoice::Deny);
    let out = s.call(&s.ctx(ON, PermissionMode::Normal, &no), json!({"action": "watch_start"})).await;
    assert!(refused(&out), "{out}");
    assert_eq!(
        s.call(&s.ctx(ON, PermissionMode::Normal, &no), json!({"action": "watch_status"})).await["watching"],
        false
    );

    let yes = FakeUser::answering(ApprovalChoice::Once);
    let mut remote = s.ctx(&format!("{ON}    allow_remote: true\n"), PermissionMode::Normal, &yes);
    remote.platform = "telegram".into();
    let out = s.call(&remote, json!({"action": "watch_start"})).await;
    assert!(refused(&out) && out["error"].as_str().unwrap().contains("telegram"), "{out}");
    let mut cron = s.ctx(ON, PermissionMode::Normal, &yes);
    cron.platform = "cron".into();
    assert!(refused(&s.call(&cron, json!({"action": "watch_start"})).await));
    assert!(refused(&s.call(&s.ctx(ON, PermissionMode::Plan, &yes), json!({"action": "watch_start"})).await));
    assert!(yes.asked().is_empty(), "nothing was put to the user");
    let bad = s
        .call(&s.ctx(ON, PermissionMode::Normal, &yes), json!({"action": "watch_start", "max_minutes": -1}))
        .await;
    assert!(bad["error"].as_str().unwrap().contains("positive"), "{bad}");
}

#[tokio::test]
async fn a_screen_where_nothing_happened_says_so_instead_of_drafting() {
    let s = small_setup();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = s.ctx(ON, PermissionMode::Normal, &user);
    s.display.set_cursor(Point::new(160, 90));
    s.call(&ctx, json!({"action": "watch_start", "interval": 0.25})).await;
    pause(0.4).await;
    s.display.set_cursor(Point::new(160, 90));
    let out = s.call(&ctx, json!({"action": "watch_stop"})).await;
    assert!(out.get("draft_skill").is_none(), "{out}");
    assert!(out["note"].as_str().unwrap().contains("Almost nothing changed"));
    // The kept picture is the screen with a ring where the pointer was, not the bare screen.
    let kept = std::fs::read(out["moments"][0]["picture"].as_str().unwrap()).unwrap();
    let bare = clite_computer::picture_of(s.display.capture().unwrap(), clite_computer::Size::new(1280, 800))
        .unwrap();
    assert!(kept.starts_with(b"\x89PNG"));
    assert_ne!(kept, bare);
}
