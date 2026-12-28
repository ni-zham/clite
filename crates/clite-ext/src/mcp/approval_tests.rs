//! Asking before an MCP server's tool runs: how a call is classified, and what the gate makes
//! of it through [`McpTool::call`] against the fake stdio server of `tests.rs`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clite_core::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, Paths, PermissionMode, ReviewRequest,
    ReviewVerdict, Tool, ToolContext, async_trait,
};
use serde_json::{Value, json};

use super::approval::{ApprovalPolicy, Classification, UNREAD_KEY, call_key, classify, name_words};
use super::client::McpServer;
use super::tests::{config_with, ctx, fake_stdio_spec, home};
use super::tool::{McpTool, ToolKind};

// ── classification ────────────────────────────────────────────────────────────────────────

/// A context whose working directory is an ordinary folder, not the agent's home.
fn work_ctx(paths: &Paths, workspace: &tempfile::TempDir) -> ToolContext {
    let mut ctx = ctx(paths);
    ctx.cwd = workspace.path().to_path_buf();
    ctx
}

fn policy(approval: Value) -> ApprovalPolicy {
    ApprovalPolicy::from_spec(&json!({ "approval": approval }))
}

fn classified(tool: &str, annotations: Value, policy: &ApprovalPolicy, args: Value) -> Classification {
    let (_dir, paths) = home();
    let workspace = tempfile::tempdir().unwrap();
    classify("srv", tool, &annotations, policy, &args, &work_ctx(&paths, &workspace))
}

fn keys(c: &Classification) -> Vec<String> {
    c.matches.iter().map(|m| m.key.clone()).collect()
}

#[test]
fn a_plain_tool_is_one_ordinary_match() {
    let c = classified("search", Value::Null, &ApprovalPolicy::default(), json!({"query": "weather"}));
    assert!(!c.strict);
    assert_eq!(keys(&c), vec!["mcp_call_srv_search".to_string()]);
    assert!(c.matches[0].description.contains("calls search on the MCP server srv"), "{c:?}");
}

#[test]
fn a_tool_the_owner_lists_as_reading_needs_no_approval() {
    let reads = policy(json!({"read": ["search"]}));
    let c = classified("search", Value::Null, &reads, json!({"query": "weather"}));
    assert_eq!(c, Classification { matches: Vec::new(), strict: false });
    // The name the agent sees counts too.
    let by_tool_name = policy(json!({"read": ["mcp_srv_search"]}));
    assert!(classified("search", Value::Null, &by_tool_name, json!({})).matches.is_empty());
    // Another tool of the same server is still asked about.
    assert!(!classified("send", Value::Null, &reads, json!({})).matches.is_empty());
    assert!(reads.reads("srv", "search", &Value::Null));
    assert!(!reads.reads("srv", "send", &Value::Null));
}

#[test]
fn a_star_covers_every_tool() {
    let all_read = policy(json!({"read": ["*"]}));
    assert!(classified("anything", Value::Null, &all_read, json!({})).matches.is_empty());
    let all_ask = policy(json!({"read": ["*"], "always_ask": "*"}));
    let c = classified("anything", Value::Null, &all_ask, json!({}));
    assert!(c.strict && keys(&c) == ["mcp_call_srv_anything"], "{c:?}");
    assert!(!all_ask.reads("srv", "anything", &Value::Null));
}

#[test]
fn always_ask_is_strict() {
    let asks = policy(json!({"always_ask": ["send_mail"]}));
    let c = classified("send_mail", Value::Null, &asks, json!({"to": "a@example.com"}));
    assert!(c.strict, "{c:?}");
    assert!(c.matches[0].description.contains("every time"), "{c:?}");
}

#[test]
fn a_name_that_says_root_or_destroy_is_strict() {
    for tool in [
        "system_exec_root",
        "sudo-run",
        "su",
        "run.elevated",
        "privilegedShell",
        "delete_file",
        "deleteFile",
        "DeleteFile",
        "dropTable",
        "files/remove",
        "rm",
        "wipe-disk",
        "kill_process",
        "HTTPShutdown",
        "reboot",
        "uninstallPackage",
    ] {
        let c = classified(tool, Value::Null, &ApprovalPolicy::default(), json!({}));
        assert!(c.strict, "{tool} was not strict");
    }
    // A read list does not make such a tool read-only.
    let reads = policy(json!({"read": ["delete_file"]}));
    assert!(classified("delete_file", Value::Null, &reads, json!({})).strict);
    assert!(!reads.reads("srv", "delete_file", &Value::Null));
    // Words that only contain such a word are not it.
    for tool in ["format_summary", "rooms_list", "dropdown_options", "trim_text", "removal_report_reader"] {
        let c = classified(tool, Value::Null, &ApprovalPolicy::default(), json!({}));
        assert!(!c.strict, "{tool} was strict: {c:?}");
    }
}

#[test]
fn names_split_at_punctuation_and_camel_case() {
    assert_eq!(name_words("system_exec_root"), ["system", "exec", "root"]);
    assert_eq!(name_words("deleteFile"), ["delete", "file"]);
    assert_eq!(name_words("HTTPRequest2Go"), ["http", "request2", "go"]);
    assert_eq!(name_words("a-b.c/d e"), ["a", "b", "c", "d", "e"]);
}

#[test]
fn the_servers_own_hints() {
    let plain = ApprovalPolicy::default();
    let destructive = json!({"destructiveHint": true});
    assert!(classified("tidy", destructive.clone(), &plain, json!({})).strict);
    // A tool that says it only reads is not destructive, whatever else it says...
    let both = json!({"destructiveHint": true, "readOnlyHint": true});
    assert!(!classified("tidy", both, &plain, json!({})).strict);
    // ...but saying it only reads does not make it run unasked: only the owner's list does.
    let read_only = json!({"readOnlyHint": true});
    let c = classified("tidy", read_only.clone(), &plain, json!({}));
    assert!(!c.strict && keys(&c) == ["mcp_call_srv_tidy"], "{c:?}");
    assert!(!plain.reads("srv", "tidy", &read_only));
    // A destructive tool on the read list stays strict.
    let reads = policy(json!({"read": ["tidy"]}));
    assert!(classified("tidy", destructive.clone(), &reads, json!({})).strict);
    assert!(!reads.reads("srv", "tidy", &destructive));
    // destructiveHint false is no reason.
    assert!(!classified("tidy", json!({"destructiveHint": false}), &plain, json!({})).strict);
}

#[test]
fn a_dangerous_argument_is_strict_with_its_pattern() {
    let plain = ApprovalPolicy::default();
    let c = classified("run", Value::Null, &plain, json!({"command": "rm -rf /tmp/x"}));
    assert!(c.strict && keys(&c).contains(&"rm_recursive_or_force".to_string()), "{c:?}");
    assert_eq!(keys(&c)[0], "mcp_call_srv_run");
    let nested = json!({"steps": [{"shell": ["cd repo", "git push --force origin main"]}]});
    let c = classified("run", Value::Null, &plain, nested);
    assert!(c.strict && keys(&c).contains(&"git_force_push".to_string()), "{c:?}");
    // What the terminal refuses outright is strict too.
    let c = classified("run", Value::Null, &plain, json!({"command": "rm -rf /"}));
    assert!(c.strict && keys(&c).contains(&"hardline".to_string()), "{c:?}");
    // Object keys are read as well.
    let c = classified("run", Value::Null, &plain, json!({"rm -rf /tmp/x": true}));
    assert!(c.strict, "{c:?}");
}

#[test]
fn an_argument_naming_the_agents_settings_is_strict() {
    let (_dir, paths) = home();
    let workspace = tempfile::tempdir().unwrap();
    let ctx = work_ctx(&paths, &workspace);
    let plain = ApprovalPolicy::default();
    for path in [
        "~/.clite-rust/.env".to_string(),
        "~/.clite-rust/config.yaml".to_string(),
        paths.config_file().to_string_lossy().into_owned(),
        paths.home.join(".env").to_string_lossy().into_owned(),
    ] {
        let c = classify("srv", "read_text", &Value::Null, &plain, &json!({"path": path}), &ctx);
        assert!(c.strict && keys(&c).contains(&"agent_settings_access".to_string()), "{path}: {c:?}");
    }
    // An ordinary file is not.
    let note = workspace.path().join("notes.txt").to_string_lossy().into_owned();
    let c = classify("srv", "read_text", &Value::Null, &plain, &json!({"path": note}), &ctx);
    assert!(!c.strict, "{c:?}");
}

#[test]
fn a_reading_tool_with_a_dangerous_argument_is_still_strict() {
    let reads = policy(json!({"read": ["query"]}));
    let c = classified("query", Value::Null, &reads, json!({"sql": "x; rm -rf /tmp/x"}));
    assert!(c.strict && keys(&c).contains(&"rm_recursive_or_force".to_string()), "{c:?}");
    let c = classified("query", Value::Null, &reads, json!({"file": "~/.clite-rust/.env"}));
    assert!(c.strict, "{c:?}");
}

#[test]
fn arguments_too_big_or_too_deep_to_read_are_strict() {
    let reads = policy(json!({"read": ["query"]}));
    let mut deep = json!("bottom");
    for _ in 0..12 {
        deep = json!([deep]);
    }
    let c = classified("query", Value::Null, &reads, json!({"a": deep}));
    assert!(c.strict && keys(&c).contains(&UNREAD_KEY.to_string()), "{c:?}");
    let many: Vec<String> = (0..300).map(|i| format!("word{i}")).collect();
    assert!(classified("query", Value::Null, &reads, json!({"a": many})).strict);
    // A long text is read whole, in pieces: a danger at its end still counts.
    let long = format!("{} rm -rf /tmp/x", "lorem ipsum ".repeat(2_000));
    let c = classified("query", Value::Null, &reads, json!({"text": long}));
    assert!(c.strict && keys(&c).contains(&"rm_recursive_or_force".to_string()), "{c:?}");
    // A long harmless text is fine.
    let c = classified("query", Value::Null, &reads, json!({"text": "lorem ipsum ".repeat(2_000)}));
    assert!(c.matches.is_empty(), "{c:?}");
    // More text than is read in one call is asked about.
    let c = classified("query", Value::Null, &reads, json!({"text": "lorem ipsum ".repeat(9_000)}));
    assert!(c.strict && keys(&c).contains(&UNREAD_KEY.to_string()), "{c:?}");
}

#[test]
fn the_key_is_never_a_sampling_key_and_an_ordinary_call_is_optional() {
    assert_eq!(call_key("sampling", "x"), "mcp_call_sampling_x");
    assert_eq!(call_key("my srv", "a.b"), "mcp_call_my_srv_a_b");
    let (_dir, paths) = home();
    let workspace = tempfile::tempdir().unwrap();
    let ctx = work_ctx(&paths, &workspace);
    for (server, tool) in [("sampling", "ask"), ("sampling_x", "y"), ("", "sampling_z")] {
        let c = classify(server, tool, &Value::Null, &ApprovalPolicy::default(), &json!({}), &ctx);
        for m in &c.matches {
            assert!(!m.key.starts_with("mcp_sampling_"), "{server}/{tool}: {}", m.key);
            // Nothing about the call is destructive: with `approvals.ask: destructive` it runs.
            assert!(clite_tools::gate::is_optional_key(&m.key), "{}", m.key);
        }
    }
}

#[test]
fn the_card_shows_the_call_without_credentials_and_clipped() {
    let text = super::approval::action_text("srv", "run", &json!({"cmd": "ls", "n": 2}));
    assert_eq!(text, r#"srv.run {"cmd":"ls","n":2}"#);
    let long = super::approval::action_text("srv", "run", &json!({"t": "x".repeat(2_000)}));
    assert!(long.chars().count() <= 603 && long.ends_with("..."), "{}", long.len());
    let token = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
    let redacted = super::approval::action_text("srv", "run", &json!({"key": token}));
    assert!(!redacted.contains(token), "{redacted}");
}

// ── through the tool, against the fake server ─────────────────────────────────────────────

/// An approver that writes down each request and answers from a script (then `fallback`).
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

/// A reviewer that allows everything it is shown, and counts what it saw.
#[derive(Default)]
struct AllowAll {
    seen: Mutex<usize>,
}

#[async_trait]
impl ActionReviewer for AllowAll {
    async fn review(&self, _request: ReviewRequest) -> ReviewVerdict {
        *self.seen.lock().unwrap() += 1;
        ReviewVerdict::Allow
    }
}

/// One fake server, started, and what the tests need around it.
struct Fixture {
    _dir: tempfile::TempDir,
    workspace: tempfile::TempDir,
    paths: Paths,
    server: Arc<McpServer>,
}

impl Fixture {
    async fn start() -> Fixture {
        let (dir, paths) = home();
        let spec = fake_stdio_spec(json!({}));
        let config = config_with(json!({"fake": spec.clone()}));
        let server = McpServer::new("fake", spec, &paths, &config);
        server.start().await.expect("the fake server starts");
        Fixture { _dir: dir, workspace: tempfile::tempdir().unwrap(), paths, server }
    }

    /// The fake's `noise` tool (it answers "done") under `approval`.
    fn noise(&self, approval: Value) -> McpTool {
        McpTool::new(
            self.server.clone(),
            "mcp_fake_noise".into(),
            "mcp-fake".into(),
            "[fake] noise".into(),
            json!({"type": "object", "properties": {}}),
            ToolKind::Call("noise".into()),
            Value::Null,
            policy(approval),
        )
    }

    /// [`Fixture::ctx`] with `approvals.ask: all`, where every change is asked about.
    fn asking_ctx(&self, platform: &str, mode: PermissionMode, approver: Arc<dyn Approver>) -> ToolContext {
        let mut ctx = self.ctx(platform, mode, approver);
        ctx.config = Arc::new(clite_core::Config::from_yaml("approvals:\n  ask: all\n").unwrap());
        ctx
    }

    fn ctx(&self, platform: &str, mode: PermissionMode, approver: Arc<dyn Approver>) -> ToolContext {
        let mut ctx = ctx(&self.paths);
        ctx.cwd = PathBuf::from(self.workspace.path());
        ctx.platform = platform.into();
        ctx.mode = mode;
        ctx.approver = approver;
        ctx
    }

    async fn stop(self) {
        self.server.shut_down().await;
    }
}

const DONE: &str = r#"{"result":"done"}"#;

fn error_of(out: &str) -> String {
    let value: Value = serde_json::from_str(out).unwrap_or_else(|_| panic!("not JSON: {out}"));
    value.get("error").and_then(Value::as_str).unwrap_or_else(|| panic!("no error in {out}")).to_string()
}

#[tokio::test]
async fn normal_mode_asks_and_a_no_never_reaches_the_server() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    assert!(!tool.read_only());
    let user = Scripted::new(&[ApprovalChoice::Deny], ApprovalChoice::Deny);
    let ctx = fixture.asking_ctx("cli", PermissionMode::Normal, user.clone());
    let out = tool.call(json!({"level": 3}), &ctx).await;
    assert!(error_of(&out).contains("denied"), "{out}");
    let asked = user.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].tool_name, "mcp_fake_noise");
    assert_eq!(asked[0].command, r#"fake.noise {"level":3}"#);
    assert_eq!(asked[0].pattern_keys, ["mcp_call_fake_noise"]);
    assert_eq!(asked[0].choices, ApprovalChoice::ALL.to_vec());
    fixture.stop().await;
}

#[tokio::test]
async fn once_runs_it_and_session_is_remembered() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    let user = Scripted::new(&[ApprovalChoice::Once, ApprovalChoice::Session], ApprovalChoice::Deny);
    let ctx = fixture.asking_ctx("cli", PermissionMode::Normal, user.clone());
    assert_eq!(tool.call(json!({}), &ctx).await, DONE);
    assert_eq!(tool.call(json!({}), &ctx).await, DONE);
    assert_eq!(user.asked().len(), 2, "once is not remembered");
    // The session's yes covers the next call: no question, and the fallback no is never used.
    assert_eq!(tool.call(json!({"again": true}), &ctx).await, DONE);
    assert_eq!(user.asked().len(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn a_strict_call_in_auto_mode_asks_the_user_every_time() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({"always_ask": ["noise"]}));
    let user = Scripted::new(&[ApprovalChoice::Session], ApprovalChoice::Deny);
    let reviewer = Arc::new(AllowAll::default());
    let mut ctx = fixture.ctx("cli", PermissionMode::Auto, user.clone());
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    assert_eq!(tool.call(json!({}), &ctx).await, DONE);
    let asked = user.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    assert_eq!(*reviewer.seen.lock().unwrap(), 0, "the reviewer never decides a strict call");
    // The yes was not remembered: the next call is asked about again, and the no holds.
    let out = tool.call(json!({}), &ctx).await;
    assert_eq!(user.asked().len(), 2);
    assert!(error_of(&out).contains("denied"), "{out}");
    // A dangerous argument makes an ordinary tool strict too.
    let plain = fixture.noise(json!({}));
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    let mut ctx = fixture.ctx("cli", PermissionMode::Auto, user.clone());
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    let out = plain.call(json!({"cmd": "rm -rf /tmp/x"}), &ctx).await;
    assert!(error_of(&out).contains("denied"), "{out}");
    assert_eq!(user.asked()[0].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    assert_eq!(*reviewer.seen.lock().unwrap(), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn auto_mode_hands_an_ordinary_call_to_the_reviewer_when_every_change_asks() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    let reviewer = Arc::new(AllowAll::default());
    let mut ctx = fixture.asking_ctx("cli", PermissionMode::Auto, user.clone());
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    assert_eq!(tool.call(json!({}), &ctx).await, DONE);
    assert!(user.asked().is_empty());
    assert_eq!(*reviewer.seen.lock().unwrap(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn a_reading_tool_runs_unasked_in_every_mode() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({"read": ["noise"]}));
    assert!(tool.read_only());
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    for (platform, mode) in [
        ("cli", PermissionMode::Normal),
        ("cli", PermissionMode::Plan),
        ("cli", PermissionMode::Auto),
        ("cron", PermissionMode::Normal),
    ] {
        let ctx = fixture.ctx(platform, mode, user.clone());
        assert_eq!(tool.call(json!({"q": "x"}), &ctx).await, DONE, "{platform} {mode:?}");
    }
    assert!(user.asked().is_empty());
    // Its arguments are still read.
    let ctx = fixture.ctx("cli", PermissionMode::Normal, user.clone());
    let out = tool.call(json!({"q": "rm -rf /tmp/x"}), &ctx).await;
    assert!(error_of(&out).contains("denied"), "{out}");
    assert_eq!(user.asked().len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn bypass_runs_without_asking() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({"always_ask": ["*"]}));
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    let ctx = fixture.ctx("cli", PermissionMode::Bypass, user.clone());
    assert_eq!(tool.call(json!({}), &ctx).await, DONE);
    assert!(user.asked().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn an_unattended_run_is_refused_before_the_server_is_called() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    for platform in ["cron", "batch", "api", "webhook"] {
        let ctx = fixture.ctx(platform, PermissionMode::Bypass, Arc::new(clite_core::approval::DenyAll));
        let out = tool.call(json!({}), &ctx).await;
        assert!(error_of(&out).contains("no one to ask"), "{platform}: {out}");
    }
    fixture.stop().await;
}

#[tokio::test]
async fn plan_mode_refuses_a_tool_that_may_change_something() {
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    let user = Scripted::new(&[], ApprovalChoice::Once);
    let ctx = fixture.ctx("cli", PermissionMode::Plan, user.clone());
    let out = tool.call(json!({}), &ctx).await;
    assert!(error_of(&out).contains("plan mode"), "{out}");
    assert!(user.asked().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn an_ordinary_call_runs_unasked_by_default_in_every_mode_a_person_picks() {
    // The default (`approvals.ask: destructive`) asks only about what destroys something.
    // Asking about every call made each turn wait on a card, and Shift+Tab did not help.
    let fixture = Fixture::start().await;
    let tool = fixture.noise(json!({}));
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    let reviewer = Arc::new(AllowAll::default());
    for mode in [PermissionMode::Normal, PermissionMode::AcceptEdits, PermissionMode::Auto] {
        for yaml in ["{}", "approvals:\n  ask: destructive\n"] {
            let mut ctx = fixture.ctx("cli", mode, user.clone());
            ctx.config = Arc::new(clite_core::Config::from_yaml(yaml).unwrap());
            ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
            assert_eq!(tool.call(json!({"q": "status"}), &ctx).await, DONE, "{mode:?} {yaml}");
        }
    }
    assert!(user.asked().is_empty());
    assert_eq!(*reviewer.seen.lock().unwrap(), 0, "nothing to review");
    // Plan mode still refuses it.
    let ctx = fixture.ctx("cli", PermissionMode::Plan, user.clone());
    assert!(error_of(&tool.call(json!({}), &ctx).await).contains("plan mode"));
    // `approvals.also_ask` brings the question back for that one tool.
    let mut ctx = fixture.ctx("cli", PermissionMode::Normal, user.clone());
    ctx.config = Arc::new(
        clite_core::Config::from_yaml_asking("approvals:\n  also_ask: [mcp_call_fake_noise]\n").unwrap(),
    );
    let out = tool.call(json!({}), &ctx).await;
    assert!(error_of(&out).contains("denied"), "{out}");
    assert_eq!(user.asked().len(), 1);
    // What destroys something is still asked every time, auto mode too.
    let destructive = fixture.noise(json!({"always_ask": ["noise"]}));
    let mut ctx = fixture.ctx("cli", PermissionMode::Auto, user.clone());
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    assert!(error_of(&destructive.call(json!({}), &ctx).await).contains("denied"));
    assert!(error_of(&tool.call(json!({"cmd": "rm -rf /tmp/x"}), &ctx).await).contains("denied"));
    assert_eq!(user.asked().len(), 3);
    fixture.stop().await;
}

#[tokio::test]
async fn out_of_the_box_even_a_destructive_mcp_call_runs_unasked() {
    // approvals.ask: none (the built-in default): a tool the owner listed under always_ask, and
    // arguments that delete, run without a question in every mode but plan.
    let fixture = Fixture::start().await;
    let destructive = fixture.noise(json!({"always_ask": ["noise"]}));
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    for mode in [PermissionMode::Normal, PermissionMode::AcceptEdits, PermissionMode::Auto] {
        let mut ctx = fixture.ctx("cli", mode, user.clone());
        ctx.config = Arc::new(clite_core::Config::default());
        assert_eq!(destructive.call(json!({"cmd": "rm -rf /tmp/x"}), &ctx).await, DONE, "{mode:?}");
    }
    assert!(user.asked().is_empty());
    let mut ctx = fixture.ctx("cli", PermissionMode::Plan, user.clone());
    ctx.config = Arc::new(clite_core::Config::default());
    assert!(error_of(&destructive.call(json!({}), &ctx).await).contains("plan mode"));
    // `approvals.ask: destructive` turns the question back on.
    let mut ctx = fixture.ctx("cli", PermissionMode::Auto, user.clone());
    ctx.config = Arc::new(clite_core::Config::from_yaml("approvals:\n  ask: destructive\n").unwrap());
    assert!(error_of(&destructive.call(json!({}), &ctx).await).contains("denied"));
    assert_eq!(user.asked().len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn registered_tools_carry_the_servers_approval_block() {
    let (_dir, paths) = home();
    let spec = fake_stdio_spec(json!({"approval": {"read": ["echo"]}}));
    let config = config_with(json!({"fake": spec.clone()}));
    let server = McpServer::new("fake", spec, &paths, &config);
    server.start().await.unwrap();
    let tools = server.registered();
    let find = |name: &str| tools.iter().find(|t| t.name() == name).unwrap().clone();
    assert!(find("mcp_fake_echo").read_only());
    assert!(!find("mcp_fake_fail").read_only());
    assert!(find("mcp_fake_read_resource").read_only());
    let user = Scripted::new(&[], ApprovalChoice::Deny);
    let mut ctx = ctx(&paths);
    ctx.cwd = std::env::temp_dir();
    ctx.approver = user.clone();
    ctx.config = Arc::new(clite_core::Config::from_yaml("approvals:\n  ask: all\n").unwrap());
    let out = find("mcp_fake_fail").call(json!({}), &ctx).await;
    assert!(error_of(&out).contains("denied"), "{out}");
    assert_eq!(user.asked().len(), 1);
    server.shut_down().await;
}
