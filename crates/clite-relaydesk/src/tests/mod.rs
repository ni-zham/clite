//! The connector against a stand-in gateway ([`mock`]). A real RelayDesk gateway is not run
//! here: what these tests know of it is what its `tools/list`, replies and error texts look
//! like in `v0.1.0-preview.3`.

mod config_tests;
mod mock;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use clite_core::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, ReviewRequest,
    ReviewVerdict, Tool, ToolContext, async_trait,
};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use crate::gateway;
use crate::tool::{CALL_TOOL, FILE_OVERWRITE_KEY, INPUT_KEY, ROOT_KEY, TAKEOVER_KEY, WINDOWS_EXEC_KEY};

/// The connection is one per process, so the tests that use it take turns.
pub(crate) static SERIAL: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));

// ── an approver that answers from a script ───────────────────────────────────────────────

struct Scripted {
    answers: Mutex<VecDeque<ApprovalChoice>>,
    fallback: ApprovalChoice,
    requests: Mutex<Vec<ApprovalRequest>>,
}

impl Scripted {
    fn new(answers: &[ApprovalChoice], fallback: ApprovalChoice) -> Arc<Scripted> {
        Arc::new(Scripted {
            answers: Mutex::new(answers.iter().copied().collect()),
            fallback,
            requests: Mutex::new(Vec::new()),
        })
    }
    fn yes() -> Arc<Scripted> {
        Scripted::new(&[], ApprovalChoice::Once)
    }
    fn asked(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for Scripted {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        self.answers.lock().unwrap().pop_front().unwrap_or(self.fallback)
    }
}

#[derive(Default)]
struct CountingReviewer {
    seen: Mutex<usize>,
}

#[async_trait]
impl ActionReviewer for CountingReviewer {
    async fn review(&self, _request: ReviewRequest) -> ReviewVerdict {
        *self.seen.lock().unwrap() += 1;
        ReviewVerdict::Allow
    }
}

// ── the fixture ──────────────────────────────────────────────────────────────────────────

struct Fixture {
    _guard: tokio::sync::MutexGuard<'static, ()>,
    _home: tempfile::TempDir,
    workspace: tempfile::TempDir,
    paths: Paths,
    state: mock::Shared,
    base: String,
    tools: Vec<Arc<dyn Tool>>,
}

impl Fixture {
    async fn new() -> Fixture {
        Fixture::with_token(Some(mock::TOKEN)).await
    }

    async fn with_token(token: Option<&str>) -> Fixture {
        let guard = SERIAL.lock().await;
        gateway::release_all().await;
        gateway::forget_everything();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path());
        paths.ensure().unwrap();
        if let Some(token) = token {
            std::fs::write(paths.env_file(), format!("RELAYDESK_AGENT_TOKEN={token}\n")).unwrap();
        }
        let state: mock::Shared = Arc::default();
        let base = mock::start(state.clone()).await;
        let tools = crate::tools(&paths);
        Fixture {
            _guard: guard,
            _home: home,
            workspace: tempfile::tempdir().unwrap(),
            paths,
            state,
            base,
            tools,
        }
    }

    fn config(&self, extra: &str) -> Config {
        let yaml = format!("toolsets: [clite-cli, relaydesk]\nrelaydesk:\n  gateway: {}\n{extra}", self.base);
        Config::from_yaml_asking(&yaml).unwrap()
    }

    fn ctx(&self, approver: Arc<dyn Approver>) -> ToolContext {
        self.ctx_with(approver, PermissionMode::Normal, "cli", "")
    }

    fn ctx_with(
        &self,
        approver: Arc<dyn Approver>,
        mode: PermissionMode,
        platform: &str,
        extra: &str,
    ) -> ToolContext {
        let mut ctx = ToolContext::for_test(self.workspace.path().to_path_buf(), self.paths.clone());
        ctx.config = Arc::new(self.config(extra));
        ctx.approver = approver;
        ctx.mode = mode;
        ctx.platform = platform.into();
        ctx.session_id = format!("s-{}", uuid_ish());
        ctx.tool_call_id = "call-1".into();
        ctx
    }

    fn tool(&self, name: &str) -> &Arc<dyn Tool> {
        self.tools.iter().find(|t| t.name() == name).unwrap_or_else(|| panic!("no tool {name}"))
    }

    async fn call(&self, name: &str, args: Value, ctx: &ToolContext) -> Value {
        let out = self.tool(name).call(args, ctx).await;
        serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"))
    }

    /// Take over `device` with a yes, and forget that it was asked.
    async fn take_over(&self, device: &str, ctx: &ToolContext) {
        let out = self.call("relaydesk_session_acquire", json!({"device_id": device}), ctx).await;
        assert!(out.get("error").is_none(), "{out}");
    }

    fn called(&self, tool: &str) -> Vec<Value> {
        self.state.lock().unwrap().called(tool)
    }
}

fn uuid_ish() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst))
}

fn error(out: &Value) -> &str {
    out.get("error").and_then(Value::as_str).unwrap_or_else(|| panic!("no error in {out}"))
}

fn keys(request: &ApprovalRequest) -> Vec<String> {
    request.pattern_keys.clone()
}

// ── the tools ────────────────────────────────────────────────────────────────────────────

#[test]
fn every_gateway_tool_has_a_tool_and_a_toolset() {
    let dir = tempfile::tempdir().unwrap();
    let tools = crate::tools(&Paths::at(dir.path()));
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    for remote in [
        "devices_list",
        "session_acquire",
        "session_release",
        "system_info",
        "desktop_screenshot",
        "desktop_move",
        "desktop_click",
        "desktop_scroll",
        "desktop_type",
        "desktop_key",
        "browser_open",
        "system_exec",
        "system_exec_root",
        "files_read",
        "files_write",
        "files_list",
    ] {
        assert!(names.contains(&format!("relaydesk_{remote}").as_str()), "{remote}");
    }
    assert!(names.contains(&CALL_TOOL));
    assert!(names.contains(&crate::install::TOOL_NAME));
    assert_eq!(tools.len(), 18);
    assert!(tools.iter().all(|t| t.toolset() == "relaydesk"));
    // Off unless a gateway is set.
    assert!(tools.iter().all(|t| !t.is_available(&Config::default())));
    let on = Config::from_yaml_asking("relaydesk:\n  gateway: http://10.0.0.2:8787\n").unwrap();
    assert!(tools.iter().all(|t| t.is_available(&on)));
}

#[test]
fn the_toolset_is_off_unless_listed() {
    let dir = tempfile::tempdir().unwrap();
    let tools = crate::tools(&Paths::at(dir.path()));
    let config =
        Config::from_yaml_asking("toolsets: [clite-cli]\nrelaydesk:\n  gateway: http://10.0.0.2:8787\n")
            .unwrap();
    assert!(clite_tools::enabled_tools(&config, &tools).is_empty());
    let config = Config::from_yaml_asking(
        "toolsets: [clite-cli, relaydesk]\nrelaydesk:\n  gateway: http://10.0.0.2:8787\n",
    )
    .unwrap();
    assert_eq!(clite_tools::enabled_tools(&config, &tools).len(), 18);
}

#[test]
fn schemas_match_the_gateway_and_reads_are_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let tools = crate::tools(&Paths::at(dir.path()));
    let find = |n: &str| tools.iter().find(|t| t.name() == n).unwrap();
    let click = find("relaydesk_desktop_click").parameters();
    assert_eq!(click["additionalProperties"], json!(false));
    assert_eq!(click["required"], json!(["device_id", "x", "y"]));
    assert!(click["properties"].get("frame_id").is_some());
    assert!(find("relaydesk_desktop_screenshot").parameters()["properties"].get("frame_id").is_none());
    assert!(find("relaydesk_devices_list").parameters()["properties"].get("device_id").is_none());
    for read in [
        "relaydesk_devices_list",
        "relaydesk_system_info",
        "relaydesk_desktop_screenshot",
        "relaydesk_files_read",
        "relaydesk_files_list",
    ] {
        assert!(find(read).read_only(), "{read}");
    }
    for change in [
        "relaydesk_session_acquire",
        "relaydesk_desktop_click",
        "relaydesk_system_exec",
        "relaydesk_system_exec_root",
        "relaydesk_files_write",
        "relaydesk_browser_open",
        CALL_TOOL,
    ] {
        assert!(!find(change).read_only(), "{change}");
    }
}

#[test]
fn input_keys_destroy_nothing_but_a_takeover_does_not_run_unasked() {
    for key in ["relaydesk_input", "relaydesk_browser", "relaydesk_file_write"] {
        assert!(clite_tools::gate::is_optional_key(key), "{key}");
    }
    for key in [TAKEOVER_KEY, ROOT_KEY, FILE_OVERWRITE_KEY, WINDOWS_EXEC_KEY, "relaydesk_unknown_x"] {
        assert!(!clite_tools::gate::is_optional_key(key), "{key}");
    }
}

// ── takeover, input and screenshots ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_takeover_is_asked_once_then_input_runs_and_screenshots_reach_the_model() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    let devices = f.call("relaydesk_devices_list", json!({}), &ctx).await;
    assert!(devices["result"].as_str().unwrap().contains("pc-linux"), "{devices}");
    assert!(approver.asked().is_empty(), "listing asks nothing");

    f.take_over("pc-linux", &ctx).await;
    let asked = approver.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(keys(&asked[0]), vec![TAKEOVER_KEY.to_string()]);
    assert!(asked[0].description.contains("pc-linux"), "{:?}", asked[0]);

    let shot = f.call("relaydesk_desktop_screenshot", json!({"device_id": "pc-linux"}), &ctx).await;
    let text = shot["result"].as_str().unwrap();
    assert!(text.contains("attached"), "{text}");
    assert!(text.contains("frame-1"), "{text}");
    let pictures = ctx.session_state.take_attached_images("call-1");
    assert_eq!(pictures.len(), 1, "the screenshot reaches the model as a picture");
    assert!(pictures[0]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));

    for (tool, args) in [
        ("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 10, "y": 20})),
        ("relaydesk_desktop_type", json!({"device_id": "pc-linux", "text": "halo"})),
        ("relaydesk_desktop_key", json!({"device_id": "pc-linux", "key": "enter"})),
        ("relaydesk_desktop_scroll", json!({"device_id": "pc-linux", "steps": -3})),
        ("relaydesk_desktop_move", json!({"device_id": "pc-linux", "x": 1, "y": 1})),
        ("relaydesk_browser_open", json!({"device_id": "pc-linux", "url": "https://example.com"})),
    ] {
        let out = f.call(tool, args, &ctx).await;
        assert!(out.get("error").is_none(), "{tool}: {out}");
    }
    assert_eq!(approver.asked().len(), 1, "nothing more was asked after the takeover");
    // The screenshot's frame went with the next input, once.
    let clicks = f.called("desktop_click");
    assert_eq!(clicks[0]["frame_id"], json!("frame-1"));
    assert!(f.called("desktop_type")[0].get("frame_id").is_none());
}

#[tokio::test]
async fn auto_mode_takes_over_unasked_and_never_asks_the_reviewer() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let mut ctx = f.ctx_with(approver.clone(), PermissionMode::Auto, "cli", "");
    let reviewer = Arc::new(CountingReviewer::default());
    ctx.reviewer = Some(reviewer.clone());
    f.take_over("pc-linux", &ctx).await;
    assert!(approver.asked().is_empty());
    assert_eq!(*reviewer.seen.lock().unwrap(), 0);
    let out = f.call("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 1, "y": 2}), &ctx).await;
    assert!(out.get("error").is_none(), "{out}");
    assert!(approver.asked().is_empty());
}

#[tokio::test]
async fn a_once_answer_asks_again_after_release_and_a_session_answer_does_not() {
    let f = Fixture::new().await;
    let once = Scripted::new(&[], ApprovalChoice::Once);
    let ctx = f.ctx(once.clone());
    f.take_over("pc-linux", &ctx).await;
    f.call("relaydesk_session_release", json!({"device_id": "pc-linux"}), &ctx).await;
    assert_eq!(f.called("session_release").len(), 1);
    f.take_over("pc-linux", &ctx).await;
    assert_eq!(once.asked().len(), 2);

    let session = Scripted::new(&[ApprovalChoice::Session], ApprovalChoice::Deny);
    let ctx = f.ctx(session.clone());
    f.take_over("pc-linux", &ctx).await;
    f.call("relaydesk_session_release", json!({"device_id": "pc-linux"}), &ctx).await;
    f.take_over("pc-linux", &ctx).await;
    assert_eq!(session.asked().len(), 1);
    assert!(session.asked()[0].choices.contains(&ApprovalChoice::Session));
}

#[tokio::test]
async fn a_denied_takeover_reaches_nothing_and_input_without_one_is_refused() {
    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::new(&[], ApprovalChoice::Deny));
    let out = f.call("relaydesk_session_acquire", json!({"device_id": "pc-linux"}), &ctx).await;
    assert!(error(&out).contains("denied"), "{out}");
    assert!(f.called("session_acquire").is_empty());
    let out = f.call("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 1, "y": 1}), &ctx).await;
    assert!(error(&out).contains("session_acquire"), "{out}");
    let out = f.call("relaydesk_desktop_screenshot", json!({"device_id": "pc-linux"}), &ctx).await;
    assert!(error(&out).contains("session_acquire"), "{out}");
    assert!(f.state.lock().unwrap().calls.is_empty(), "nothing reached the gateway");
}

#[tokio::test]
async fn another_sessions_takeover_does_not_count() {
    let f = Fixture::new().await;
    let first = f.ctx(Scripted::yes());
    f.take_over("pc-linux", &first).await;
    let second = f.ctx(Scripted::new(&[], ApprovalChoice::Deny));
    let out = f.call("relaydesk_desktop_type", json!({"device_id": "pc-linux", "text": "x"}), &second).await;
    assert!(error(&out).contains("has not taken over"), "{out}");
    assert!(f.called("desktop_type").is_empty());
}

#[tokio::test]
async fn also_ask_brings_input_back_to_the_user() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx_with(
        approver.clone(),
        PermissionMode::Normal,
        "cli",
        "approvals:\n  also_ask: [relaydesk_input]\n",
    );
    f.take_over("pc-linux", &ctx).await;
    f.call("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 1, "y": 1}), &ctx).await;
    let asked = approver.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(keys(&asked[1]), vec![INPUT_KEY.to_string()]);
}

// ── commands, root and files ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_ordinary_command_runs_and_a_destroying_one_is_asked_every_time_in_auto_too() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let mut ctx = f.ctx_with(approver.clone(), PermissionMode::Auto, "cli", "");
    let reviewer = Arc::new(CountingReviewer::default());
    ctx.reviewer = Some(reviewer.clone());
    f.take_over("pc-linux", &ctx).await;
    let out = f
        .call("relaydesk_system_exec", json!({"device_id": "pc-linux", "command": "ls -la /tmp"}), &ctx)
        .await;
    assert!(out.get("error").is_none(), "{out}");
    assert!(approver.asked().is_empty(), "nothing was asked: the takeover runs unasked in auto mode");

    for _ in 0..2 {
        let out = f
            .call(
                "relaydesk_system_exec",
                json!({"device_id": "pc-linux", "command": "rm -rf /home/kim/data"}),
                &ctx,
            )
            .await;
        assert!(out.get("error").is_none(), "{out}");
    }
    let asked = approver.asked();
    assert_eq!(asked.len(), 2, "asked each time");
    assert_eq!(asked[0].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    assert!(asked[0].pattern_keys.iter().any(|k| k != "relaydesk_system_exec"), "{:?}", asked[0]);
    assert_eq!(*reviewer.seen.lock().unwrap(), 0, "never left to the reviewer");
}

#[tokio::test]
async fn a_denied_command_never_reaches_the_pc() {
    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::new(&[ApprovalChoice::Once], ApprovalChoice::Deny));
    f.take_over("pc-linux", &ctx).await;
    let out = f
        .call("relaydesk_system_exec", json!({"device_id": "pc-linux", "command": "rm -rf ~/projects"}), &ctx)
        .await;
    assert!(error(&out).contains("denied"), "{out}");
    assert!(f.called("system_exec").is_empty());
}

#[tokio::test]
async fn a_command_on_c_lites_own_settings_is_asked_every_time() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    f.take_over("pc-linux", &ctx).await;
    let commands = [
        format!("cat {}", f.paths.config_file().display()),
        "cat ~/.clite-rust/.env".to_string(),
        "sed -i s/a/b/ ~/.clite-rust/config.yaml".to_string(),
    ];
    for (i, command) in commands.iter().enumerate() {
        f.call("relaydesk_system_exec", json!({"device_id": "pc-linux", "command": command}), &ctx).await;
        let asked = approver.asked();
        assert_eq!(asked.len(), i + 2, "{command}: {asked:?}");
        let last = asked.last().unwrap();
        assert!(last.pattern_keys.iter().any(|k| k.starts_with("agent_settings")), "{command}: {last:?}");
        assert_eq!(last.choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    }
}

#[tokio::test]
async fn root_is_asked_every_time_and_never_remembered() {
    let f = Fixture::new().await;
    let approver = Scripted::new(&[ApprovalChoice::Session], ApprovalChoice::Session);
    let mut ctx = f.ctx_with(approver.clone(), PermissionMode::Auto, "cli", "");
    ctx.reviewer = Some(Arc::new(CountingReviewer::default()));
    f.take_over("pc-linux", &ctx).await;
    for _ in 0..2 {
        let out = f
            .call(
                "relaydesk_system_exec_root",
                json!({"device_id": "pc-linux", "command": "apt update"}),
                &ctx,
            )
            .await;
        assert!(out.get("error").is_none(), "{out}");
    }
    let asked = approver.asked();
    assert_eq!(asked.len(), 2, "root is asked each time in auto mode; the takeover is not");
    assert!(asked[0].pattern_keys.contains(&ROOT_KEY.to_string()));
    assert_eq!(asked[1].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
}

#[tokio::test]
async fn a_new_file_is_written_and_an_overwrite_is_asked_without_showing_its_content() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    f.take_over("pc-linux", &ctx).await;
    let content = "aGFsbyBkdW5pYQ==";
    let out = f
        .call(
            "relaydesk_files_write",
            json!({"device_id": "pc-linux", "path": "/tmp/new.txt", "base64": content}),
            &ctx,
        )
        .await;
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(approver.asked().len(), 1);
    let args =
        json!({"device_id": "pc-linux", "path": "/home/kim/notes.txt", "base64": content, "overwrite": true});
    f.call("relaydesk_files_write", args, &ctx).await;
    let asked = approver.asked();
    assert_eq!(asked.len(), 2);
    assert!(asked[1].pattern_keys.contains(&FILE_OVERWRITE_KEY.to_string()));
    assert!(!asked[1].command.contains(content), "{}", asked[1].command);
    assert_eq!(f.called("files_write").len(), 2);
}

#[tokio::test]
async fn writing_c_lites_own_settings_on_a_pc_is_asked_every_time() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    f.take_over("pc-linux", &ctx).await;
    let path = f.paths.config_file().display().to_string();
    f.call("relaydesk_files_write", json!({"device_id": "pc-linux", "path": path, "base64": "eA=="}), &ctx)
        .await;
    let asked = approver.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
}

#[tokio::test]
async fn a_command_on_a_windows_pc_is_asked() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    f.call("relaydesk_devices_list", json!({}), &ctx).await;
    f.take_over("pc-win", &ctx).await;
    f.call("relaydesk_system_exec", json!({"device_id": "pc-win", "command": "Get-Process"}), &ctx).await;
    let asked = approver.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(keys(&asked[1]), vec![WINDOWS_EXEC_KEY.to_string()]);
    // The Linux PC's ordinary command is not.
    f.take_over("pc-linux", &ctx).await;
    f.call("relaydesk_system_exec", json!({"device_id": "pc-linux", "command": "uptime"}), &ctx).await;
    assert_eq!(approver.asked().len(), 3);
}

#[tokio::test]
async fn a_long_timeout_is_capped_at_the_gateways_limit() {
    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::yes());
    f.take_over("pc-linux", &ctx).await;
    let args = json!({"device_id": "pc-linux", "command": "sleep 1", "timeout_seconds": 9000});
    f.call("relaydesk_system_exec", args, &ctx).await;
    assert_eq!(f.called("system_exec")[0]["timeout_seconds"], json!(300));
}

// ── modes and places ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn plan_mode_and_unattended_runs_only_read() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let plan = f.ctx_with(approver.clone(), PermissionMode::Plan, "cli", "");
    let out = f.call("relaydesk_devices_list", json!({}), &plan).await;
    assert!(out.get("error").is_none(), "{out}");
    let out = f.call("relaydesk_session_acquire", json!({"device_id": "pc-linux"}), &plan).await;
    assert!(error(&out).contains("plan mode"), "{out}");
    for platform in ["cron", "batch", "api", "webhook"] {
        let ctx = f.ctx_with(approver.clone(), PermissionMode::Normal, platform, "");
        let out = f.call("relaydesk_session_acquire", json!({"device_id": "pc-linux"}), &ctx).await;
        assert!(error(&out).contains("no one at the keyboard"), "{platform}: {out}");
    }
    assert!(approver.asked().is_empty());
    assert!(f.called("session_acquire").is_empty());
}

#[tokio::test]
async fn a_chat_app_session_needs_allow_remote() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx_with(approver.clone(), PermissionMode::Normal, "telegram", "");
    let out = f.call("relaydesk_session_acquire", json!({"device_id": "pc-linux"}), &ctx).await;
    assert!(error(&out).contains("allow_remote"), "{out}");
    let ctx = f.ctx_with(approver.clone(), PermissionMode::Normal, "telegram", "  allow_remote: true\n");
    f.take_over("pc-linux", &ctx).await;
    assert_eq!(approver.asked().len(), 1);
}

#[tokio::test]
async fn bypass_asks_nothing() {
    let f = Fixture::new().await;
    let approver = Scripted::new(&[], ApprovalChoice::Deny);
    let ctx = f.ctx_with(approver.clone(), PermissionMode::Bypass, "cli", "");
    f.take_over("pc-linux", &ctx).await;
    let out =
        f.call("relaydesk_system_exec_root", json!({"device_id": "pc-linux", "command": "id"}), &ctx).await;
    assert!(out.get("error").is_none(), "{out}");
    assert!(approver.asked().is_empty());
}

#[tokio::test]
async fn only_the_listed_devices_are_used() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx_with(approver.clone(), PermissionMode::Normal, "cli", "  devices: [pc-win]\n");
    let out = f.call("relaydesk_session_acquire", json!({"device_id": "pc-linux"}), &ctx).await;
    assert!(error(&out).contains("relaydesk.devices"), "{out}");
    assert!(approver.asked().is_empty());
    let out = f.call("relaydesk_session_acquire", json!({}), &ctx).await;
    assert!(error(&out).contains("device_id"), "{out}");
}

// ── the PC and the gateway ending a takeover ─────────────────────────────────────────────

#[tokio::test]
async fn a_pause_at_the_pc_ends_the_takeover_and_says_so() {
    let f = Fixture::new().await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone());
    f.take_over("pc-linux", &ctx).await;
    f.state.lock().unwrap().paused.push("pc-linux".into());
    let out = f.call("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 1, "y": 1}), &ctx).await;
    let text = error(&out);
    assert!(
        text.contains("paused") && text.contains("Resume") && text.contains("asks the user again"),
        "{text}"
    );
    assert!(!gateway::holds(&ctx.session_id, "pc-linux"));
    let out = f.call("relaydesk_desktop_click", json!({"device_id": "pc-linux", "x": 1, "y": 1}), &ctx).await;
    assert!(error(&out).contains("has not taken over"), "{out}");
    assert_eq!(f.called("desktop_click").len(), 1, "the second click never left");
}

#[tokio::test]
async fn an_expired_lease_is_explained_and_forgotten() {
    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::yes());
    f.take_over("pc-linux", &ctx).await;
    f.state.lock().unwrap().leases.clear();
    let out = f.call("relaydesk_system_info", json!({"device_id": "pc-linux"}), &ctx).await;
    assert!(error(&out).contains("expired"), "{out}");
    assert!(!gateway::holds(&ctx.session_id, "pc-linux"));
}

#[tokio::test]
async fn the_end_of_a_turn_gives_the_pcs_back() {
    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::yes());
    f.take_over("pc-linux", &ctx).await;
    f.take_over("pc-win", &ctx).await;
    crate::end_of_turn(&ctx.session_id, &ctx.config).await;
    let released: Vec<Value> =
        f.called("session_release").into_iter().map(|a| a["device_id"].clone()).collect();
    assert_eq!(released, vec![json!("pc-linux"), json!("pc-win")]);
    assert!(gateway::held(&ctx.session_id).is_empty());
    assert!(f.state.lock().unwrap().leases.is_empty());

    let keep = f.ctx_with(Scripted::yes(), PermissionMode::Normal, "cli", "  release_on_idle: false\n");
    f.take_over("pc-linux", &keep).await;
    crate::end_of_turn(&keep.session_id, &keep.config).await;
    assert!(gateway::holds(&keep.session_id, "pc-linux"));
    crate::shutdown().await;
    assert!(!gateway::holds(&keep.session_id, "pc-linux"));
    assert_eq!(f.called("session_release").len(), 3, "the exit released it");
}

// ── tools C-lite does not know ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_newer_gateway_tool_is_always_asked() {
    let f = Fixture::new().await;
    f.state.lock().unwrap().extra_tool = Some("clipboard_read".into());
    let approver = Scripted::new(&[ApprovalChoice::Deny], ApprovalChoice::Once);
    let mut ctx = f.ctx_with(approver.clone(), PermissionMode::Auto, "cli", "");
    let reviewer = Arc::new(CountingReviewer::default());
    ctx.reviewer = Some(reviewer.clone());
    let args = json!({"tool": "clipboard_read", "arguments": {"device_id": "pc-linux"}});
    let out = f.call(CALL_TOOL, args.clone(), &ctx).await;
    assert!(error(&out).contains("denied"), "{out}");
    assert!(f.called("clipboard_read").is_empty());
    f.call(CALL_TOOL, args, &ctx).await;
    assert_eq!(f.called("clipboard_read").len(), 1);
    assert_eq!(approver.asked().len(), 2);
    assert!(approver.asked()[0].pattern_keys[0].starts_with("relaydesk_unknown"));
    assert_eq!(*reviewer.seen.lock().unwrap(), 0);

    let out = f.call(CALL_TOOL, json!({"tool": "desktop_click", "arguments": {}}), &ctx).await;
    assert!(error(&out).contains("relaydesk_desktop_click"), "{out}");
    let out = f.call(CALL_TOOL, json!({"tool": "format_disk", "arguments": {}}), &ctx).await;
    assert!(error(&out).contains("offers no tool"), "{out}");
}

// ── the connection ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_missing_token_is_named_and_a_real_one_never_shows() {
    let f = Fixture::with_token(None).await;
    let ctx = f.ctx(Scripted::yes());
    let out = f.call("relaydesk_devices_list", json!({}), &ctx).await;
    let text = error(&out);
    assert!(text.contains("RELAYDESK_AGENT_TOKEN"), "{text}");
    drop(f);

    let f = Fixture::new().await;
    let ctx = f.ctx(Scripted::yes());
    let out = f.call("relaydesk_devices_list", json!({}), &ctx).await;
    assert!(out.get("error").is_none(), "{out}");
    assert!(!out.to_string().contains(mock::TOKEN));
    let methods = f.state.lock().unwrap().methods.clone();
    assert_eq!(&methods[..3], ["initialize", "notifications/initialized", "tools/list"]);
}

#[tokio::test]
async fn a_wrong_token_says_the_gateway_refused_it() {
    let f = Fixture::with_token(Some("not-the-token")).await;
    let ctx = f.ctx(Scripted::yes());
    let out = f.call("relaydesk_devices_list", json!({}), &ctx).await;
    let text = error(&out);
    assert!(text.contains("refused the agent token") && !text.contains("not-the-token"), "{text}");
}

#[tokio::test]
async fn doctor_checks_the_gateway_and_names_new_tools() {
    let f = Fixture::new().await;
    f.state.lock().unwrap().extra_tool = Some("clipboard_read".into());
    let (ok, report) = crate::doctor(&f.paths, &f.config("")).await;
    assert!(ok, "{report}");
    assert!(report.contains("relaydesk 0.1.0-preview.3"), "{report}");
    assert!(report.contains("17 offered"), "{report}");
    assert!(report.contains("clipboard_read"), "{report}");
    assert!(report.contains("pc-linux") && report.contains("windows"), "{report}");
    assert!(f.called("session_acquire").is_empty(), "the doctor takes nothing over");
    let devices = crate::devices(&f.paths, &f.config("  devices: [pc-win]\n")).await.unwrap();
    assert!(devices.contains("pc-win") && !devices.contains("pc-linux"), "{devices}");
}
