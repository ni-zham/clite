//! The install against stand-ins: a machine that answers each script by its step
//! ([`FakeMachine`]), release files in memory, and the gateway's admin API ([`admin_gateway`]).
//! No real RelayDesk, Linux desktop or Windows machine is reached here.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use clite_core::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, ReviewRequest,
    ReviewVerdict, ToolContext, async_trait,
};
use serde_json::{Value, json};

use super::release::{Fetch, sha256_hex};
use super::target::{Ran, Target};
use super::*;

const ADMIN_TOKEN: &str = "rd-admin-token-9f8e7d6c5b4a3210";
const PAIR_CODE: &str = "pair-code-31337-abcdef";
const GATEWAY: &str = "http://10.20.0.10:8787";
const BINARY: &[u8] = b"\x7fELF relaydesk linux binary";
const DEB: &[u8] = b"!<arch>\ndebian-binary relaydesk";
const EXE: &[u8] = b"MZ relaydesk windows exe";

const UBUNTU_WAYLAND: &str = "os=Linux\narch=x86_64\nhome=/home/bos\nuser=bos\nhostname=pc-kantor\ndistro=ubuntu\n\
apt=yes\nsystemd_run=yes\nconfig_dir=/home/bos/.config\nsession=wayland,ubuntu:GNOME,yes\ngraphical_target=yes\n";
const WINDOWS_OPEN: &str = "os=windows\narch=AMD64\nhome=C:\\Users\\bos\nlocal_app_data=C:\\Users\\bos\\AppData\\Local\n\
app_data=C:\\Users\\bos\\AppData\\Roaming\nstartup=C:\\Users\\bos\\AppData\\Roaming\\Startup\nuser=WIN-PC\\bos\n\
hostname=WIN-PC\ninstallation=Client\ncaption=Windows 11 Pro\nconsole_user=WIN-PC\\bos\n";

// ── a machine that answers by step ───────────────────────────────────────────────────────

#[derive(Default)]
struct Machine {
    probe: String,
    windows: bool,
    local: bool,
    /// A step's answer when it is not the usual success.
    answers: BTreeMap<String, Ran>,
    /// Every script run: (step, script, input).
    ran: Vec<(String, String, Option<String>)>,
    uploads: Vec<(String, Vec<u8>)>,
}

#[derive(Clone)]
struct FakeMachine(Arc<Mutex<Machine>>);

impl FakeMachine {
    fn new(probe: &str, windows: bool) -> FakeMachine {
        FakeMachine(Arc::new(Mutex::new(Machine { probe: probe.into(), windows, ..Machine::default() })))
    }
    fn answer(&self, step: &str, code: i32, output: &str) {
        self.0.lock().unwrap().answers.insert(step.into(), Ran { code, output: output.into() });
    }
    fn steps(&self) -> Vec<String> {
        self.0.lock().unwrap().ran.iter().map(|(s, _, _)| s.clone()).collect()
    }
    fn script(&self, step: &str) -> (String, Option<String>) {
        let m = self.0.lock().unwrap();
        let (_, script, input) =
            m.ran.iter().find(|(s, _, _)| s == step).unwrap_or_else(|| panic!("no {step}"));
        (script.clone(), input.clone())
    }
    fn uploads(&self) -> Vec<(String, Vec<u8>)> {
        self.0.lock().unwrap().uploads.clone()
    }
}

fn step_of(script: &str) -> String {
    script.lines().next().unwrap_or_default().trim_start_matches("# clite-relaydesk:").trim().to_string()
}

#[async_trait]
impl Target for FakeMachine {
    fn label(&self) -> String {
        if self.0.lock().unwrap().local { "this machine".into() } else { "pc-kantor".into() }
    }
    fn is_local(&self) -> bool {
        self.0.lock().unwrap().local
    }
    fn is_windows(&self) -> bool {
        self.0.lock().unwrap().windows
    }
    async fn run(&self, script: &str, input: Option<&str>, _timeout: u64) -> Ran {
        let step = step_of(script);
        let mut m = self.0.lock().unwrap();
        m.ran.push((step.clone(), script.to_string(), input.map(str::to_string)));
        if let Some(answer) = m.answers.get(&step) {
            return answer.clone();
        }
        let output = match step.as_str() {
            "probe" => m.probe.clone(),
            "verify" => "verified".into(),
            "pair" => "Paired device: dev-new-01\nSaved configuration: x".into(),
            "start" => "started".into(),
            _ => "ok".into(),
        };
        Ran { code: 0, output }
    }
    async fn upload(&self, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.0.lock().unwrap().uploads.push((path.to_string(), bytes));
        Ok(())
    }
}

// ── release files in memory ──────────────────────────────────────────────────────────────

struct Files(BTreeMap<String, Vec<u8>>);

impl Files {
    fn release() -> Files {
        let mut files = BTreeMap::new();
        files.insert("relaydesk-linux-amd64".to_string(), BINARY.to_vec());
        files.insert("relaydesk_0.1.0_amd64.deb".to_string(), DEB.to_vec());
        files.insert("relaydesk.exe".to_string(), EXE.to_vec());
        let sums: String = files.iter().map(|(n, b)| format!("{}  {n}\n", sha256_hex(b))).collect();
        files.insert(release::SUMS.to_string(), sums.into_bytes());
        Files(files)
    }
}

#[async_trait]
impl Fetch for Files {
    fn describe(&self) -> String {
        "the test release".into()
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.0.get(name).cloned().ok_or_else(|| format!("{name}: 404"))
    }
}

// ── the gateway's admin API ──────────────────────────────────────────────────────────────

#[derive(Default)]
struct Admin {
    /// Every admin call: (operation, body).
    calls: Vec<(String, Value)>,
    agents: Vec<Value>,
}

type AdminState = Arc<Mutex<Admin>>;

async fn admin_gateway(state: AdminState) -> String {
    let app = Router::new().route(
        "/admin/{op}",
        post(
            move |axum::extract::Path(op): axum::extract::Path<String>, headers: HeaderMap, body: String| {
                let state = state.clone();
                async move { admin_answer(&op, headers, &body, state) }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn admin_answer(op: &str, headers: HeaderMap, body: &str, state: AdminState) -> Response {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    if auth != format!("Bearer {ADMIN_TOKEN}") {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let mut s = state.lock().unwrap();
    s.calls.push((op.to_string(), body.clone()));
    let answer = match op {
        "pair" => json!({"code": PAIR_CODE, "expires_in": 600}),
        "agent" => {
            let id = format!("agent-{}", s.agents.len() + 1);
            s.agents.push(
                json!({"id": id, "name": body["name"], "devices": body["devices"], "tools": body["tools"], "revoked": false}),
            );
            json!({"id": id, "token": format!("rd-agent-token-for-{id}-xyz")})
        }
        "list" => json!({"devices": [], "agents": s.agents, "leases": {}}),
        "revoke" => {
            for a in s.agents.iter_mut() {
                if a["id"] == body["id"] {
                    a["revoked"] = json!(true);
                }
            }
            json!({"ok": true})
        }
        _ => {
            return (StatusCode::NOT_FOUND, axum::Json(json!({"error": "unknown admin operation"})))
                .into_response();
        }
    };
    axum::Json(answer).into_response()
}

// ── approvals ────────────────────────────────────────────────────────────────────────────

struct Scripted {
    answers: Mutex<VecDeque<ApprovalChoice>>,
    asked: Mutex<Vec<ApprovalRequest>>,
}

impl Scripted {
    fn new(answers: &[ApprovalChoice]) -> Arc<Scripted> {
        Arc::new(Scripted { answers: Mutex::new(answers.iter().copied().collect()), asked: Mutex::default() })
    }
    fn yes() -> Arc<Scripted> {
        Scripted::new(&[])
    }
    fn keys(&self) -> Vec<String> {
        self.asked.lock().unwrap().iter().flat_map(|r| r.pattern_keys.clone()).collect()
    }
    fn requests(&self) -> Vec<ApprovalRequest> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for Scripted {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.asked.lock().unwrap().push(request);
        self.answers.lock().unwrap().pop_front().unwrap_or(ApprovalChoice::Once)
    }
}

#[derive(Default)]
struct Reviewer(Mutex<usize>);

#[async_trait]
impl ActionReviewer for Reviewer {
    async fn review(&self, _request: ReviewRequest) -> ReviewVerdict {
        *self.0.lock().unwrap() += 1;
        ReviewVerdict::Allow
    }
}

// ── the fixture ──────────────────────────────────────────────────────────────────────────

struct Fixture {
    _guard: tokio::sync::MutexGuard<'static, ()>,
    _home: tempfile::TempDir,
    paths: Paths,
    admin: AdminState,
    admin_base: String,
    machine: FakeMachine,
}

impl Fixture {
    async fn new(probe: &str, windows: bool) -> Fixture {
        let guard = crate::tests::SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path());
        paths.ensure().unwrap();
        let admin: AdminState = Arc::default();
        let admin_base = admin_gateway(admin.clone()).await;
        Fixture {
            _guard: guard,
            _home: home,
            paths,
            admin,
            admin_base,
            machine: FakeMachine::new(probe, windows),
        }
    }

    fn ctx(&self, approver: Arc<dyn Approver>, extra: &str) -> ToolContext {
        let mut ctx = ToolContext::for_test(self.paths.home.clone(), self.paths.clone());
        let yaml = format!("toolsets: [clite-cli]\nrelaydesk:\n  gateway: {GATEWAY}\n{extra}");
        ctx.config = Arc::new(Config::from_yaml_asking(&yaml).unwrap());
        ctx.approver = approver;
        ctx
    }

    fn deps(&self, files: Files) -> Deps {
        Deps {
            target: Box::new(self.machine.clone()),
            fetch: Box::new(files),
            release: release::DEFAULT_RELEASE.into(),
            admin: AdminClient::new(&self.admin_base, ADMIN_TOKEN).unwrap(),
        }
    }

    async fn run(&self, request: Request, ctx: &ToolContext) -> Outcome {
        let cfg = RelayDeskConfig::from_config(&ctx.config).unwrap();
        run(&request, &cfg, &self.deps(Files::release()), ctx).await
    }

    fn admin_ops(&self) -> Vec<String> {
        self.admin.lock().unwrap().calls.iter().map(|(op, _)| op.clone()).collect()
    }

    fn admin_body(&self, op: &str) -> Value {
        self.admin.lock().unwrap().calls.iter().find(|(o, _)| o == op).map(|(_, b)| b.clone()).unwrap()
    }

    fn env(&self) -> String {
        std::fs::read_to_string(self.paths.env_file()).unwrap_or_default()
    }

    fn settings(&self) -> serde_yaml::Value {
        clite_core::config::read_user_settings(&self.paths.config_file()).unwrap()
    }
}

fn request(host: &str) -> Request {
    Request { host: host.into(), adhoc: None, method: Method::Auto, start: true, register_host: false }
}

fn toolsets(settings: &serde_yaml::Value) -> Vec<String> {
    settings["toolsets"].as_sequence().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
}

fn has(steps: &[String], step: &str) -> bool {
    steps.iter().any(|s| s == step)
}

// ── Linux ────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn linux_without_passwordless_sudo_gets_the_portable_binary_paired_started_and_registered() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let approver = Scripted::yes();
    let ctx = f.ctx(approver.clone(), "");
    let out = f.run(request("pc-kantor"), &ctx).await;
    let text = out.text();
    assert!(out.installed, "{text}");
    assert_eq!(out.device.as_deref(), Some("dev-new-01"));

    // Asked: the plan, then C-lite's own settings. Nothing about root: none was needed.
    assert_eq!(approver.keys(), [INSTALL_KEY, SETTINGS_KEY]);
    assert!(
        approver.requests().iter().all(|r| r.choices == vec![ApprovalChoice::Once, ApprovalChoice::Deny])
    );
    let plan = &approver.requests()[0].command;
    assert!(plan.contains("portable binary at /home/bos/.local/bin/relaydesk"), "{plan}");
    assert!(plan.contains("GNOME on Wayland"), "{plan}");

    // The checked binary is sent, checked there, and moved into place.
    let uploads = f.machine.uploads();
    assert_eq!(uploads[0].0, "/home/bos/.cache/clite-relaydesk/relaydesk-linux-amd64");
    assert_eq!(uploads[0].1, BINARY);
    assert_eq!(f.machine.steps(), ["probe", "verify", "install-portable", "pair", "start"]);
    let (verify, _) = f.machine.script("verify");
    assert!(verify.contains(&sha256_hex(BINARY)));
    let (install, _) = f.machine.script("install-portable");
    assert!(install.contains("/home/bos/.local/bin/relaydesk") && !install.contains("sudo"));

    // The pairing code travels on stdin, never in the script.
    let (pair, input) = f.machine.script("pair");
    assert_eq!(input.as_deref(), Some(PAIR_CODE));
    assert!(!pair.contains(PAIR_CODE));
    assert!(pair.contains("--gateway http://10.20.0.10:8787 --wireguard-http --name pc-kantor"), "{pair}");
    assert_eq!(f.admin_body("pair")["name"], "pc-kantor");

    // Autostart points at the installed binary.
    let (path, entry) = &uploads[1];
    assert_eq!(path, "/home/bos/.config/autostart/relaydesk.desktop");
    let entry = String::from_utf8_lossy(entry);
    assert!(entry.contains("Exec=/home/bos/.local/bin/relaydesk connector --autostart"), "{entry}");

    // A token for this PC, without root, in .env; relaydesk in toolsets, defaults kept.
    let agent = f.admin_body("agent");
    assert_eq!(agent["devices"], json!(["dev-new-01"]));
    let tools: Vec<&str> = agent["tools"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
    assert!(tools.contains(&"desktop_click") && !tools.contains(&"system_exec_root"));
    assert!(f.env().contains("RELAYDESK_AGENT_TOKEN=rd-agent-token-for-agent-1-xyz"));
    let settings = f.settings();
    assert_eq!(toolsets(&settings), ["clite-cli", "relaydesk"]);
    assert_eq!(settings["relaydesk"]["agent_id"].as_str(), Some("agent-1"));
    assert!(!serde_yaml::to_string(&settings).unwrap().contains("rd-agent-token"));

    // The report says what a person at the PC still has to do, and holds no secret.
    assert!(text.contains("presses Resume"), "{text}");
    assert!(text.contains("GNOME on Wayland"), "{text}");
    let shown = clite_tools::gate::redact(&text);
    assert!(!shown.contains(PAIR_CODE) && !shown.contains("rd-agent-token-for"), "{shown}");
}

#[tokio::test]
async fn passwordless_sudo_with_apt_installs_the_package_and_root_is_asked_on_its_own() {
    let f = Fixture::new(&format!("{UBUNTU_WAYLAND}sudo=yes\n"), false).await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(out.installed, "{}", out.text());
    assert_eq!(approver.keys(), [INSTALL_KEY, ROOT_KEY, SETTINGS_KEY]);
    assert!(has(&f.machine.steps(), "install-deb"));
    assert_eq!(f.machine.uploads()[0].1, DEB);
    let (deb, _) = f.machine.script("install-deb");
    assert!(deb.contains("sudo -n") && deb.contains("relaydesk_0.1.0_amd64.deb"));
    let (pair, _) = f.machine.script("pair");
    assert!(pair.contains("/usr/bin/relaydesk pair"), "{pair}");
}

#[tokio::test]
async fn a_denied_root_step_stops_before_the_package_is_installed() {
    let f = Fixture::new(&format!("{UBUNTU_WAYLAND}sudo=yes\n"), false).await;
    let approver = Scripted::new(&[ApprovalChoice::Once, ApprovalChoice::Deny]);
    let out = f.run(request("pc-kantor"), &f.ctx(approver, "")).await;
    assert!(!out.installed);
    assert!(!has(&f.machine.steps(), "install-deb"));
    assert!(!has(&f.admin_ops(), "pair"));
}

#[tokio::test]
async fn method_deb_without_passwordless_sudo_is_refused_with_the_way_out() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let approver = Scripted::yes();
    let mut req = request("pc-kantor");
    req.method = Method::Deb;
    let out = f.run(req, &f.ctx(approver.clone(), "")).await;
    assert!(!out.installed);
    assert!(out.text().contains("does not type sudo passwords"), "{}", out.text());
    assert!(approver.keys().is_empty());
}

#[tokio::test]
async fn a_denied_plan_sends_nothing_and_asks_the_gateway_for_nothing() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::new(&[ApprovalChoice::Deny]), "")).await;
    assert!(!out.installed);
    assert_eq!(f.machine.steps(), ["probe"]);
    assert!(f.machine.uploads().is_empty());
    assert!(f.admin_ops().is_empty());
    assert!(out.text().contains("denied"), "{}", out.text());
}

#[tokio::test]
async fn auto_mode_installs_unasked_and_never_asks_the_reviewer() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let approver = Scripted::yes();
    let reviewer = Arc::new(Reviewer::default());
    let mut ctx = f.ctx(approver.clone(), "");
    ctx.mode = PermissionMode::Auto;
    ctx.reviewer = Some(reviewer.clone());
    let out = f.run(request("pc-kantor"), &ctx).await;
    assert!(out.installed, "{}", out.text());
    // Nothing here destroys anything: the plan and C-lite's settings run unasked in auto mode.
    assert!(approver.keys().is_empty(), "{:?}", approver.keys());
    assert_eq!(*reviewer.0.lock().unwrap(), 0);
}

#[tokio::test]
async fn normal_mode_asks_about_the_plan_and_c_lites_settings() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(out.installed, "{}", out.text());
    assert_eq!(approver.keys(), [INSTALL_KEY, SETTINGS_KEY]);
}

#[tokio::test]
async fn a_file_that_does_not_match_its_checksum_is_never_sent() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let mut files = Files::release();
    files.0.insert("relaydesk-linux-amd64".into(), b"tampered".to_vec());
    let ctx = f.ctx(Scripted::yes(), "");
    let cfg = RelayDeskConfig::from_config(&ctx.config).unwrap();
    let out = run(&request("pc-kantor"), &cfg, &f.deps(files), &ctx).await;
    assert!(!out.installed);
    assert!(out.text().contains("does not match SHA256SUMS"), "{}", out.text());
    assert!(f.machine.uploads().is_empty());
    assert!(f.admin_ops().is_empty());
}

#[tokio::test]
async fn a_copy_that_arrives_changed_is_removed_there_and_never_run() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    f.machine.answer("verify", 1, "checksum mismatch: 00ff");
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::yes(), "")).await;
    assert!(!out.installed);
    assert_eq!(f.machine.steps(), ["probe", "verify"]);
    let (verify, _) = f.machine.script("verify");
    assert!(verify.contains("rm -f"));
    assert!(out.text().contains("did not match SHA256SUMS and was removed"), "{}", out.text());
}

#[tokio::test]
async fn replacing_an_installed_relaydesk_is_asked() {
    let f = Fixture::new(
        &format!("{UBUNTU_WAYLAND}binary=/home/bos/.local/bin/relaydesk\nbinary_sha256={}\n", "1".repeat(64)),
        false,
    )
    .await;
    let approver = Scripted::yes();
    f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert_eq!(approver.keys(), [INSTALL_KEY, OVERWRITE_KEY, SETTINGS_KEY]);
    assert!(has(&f.machine.steps(), "install-portable"));
}

#[tokio::test]
async fn the_same_relaydesk_already_installed_is_left_alone() {
    let f = Fixture::new(
        &format!(
            "{UBUNTU_WAYLAND}binary=/home/bos/.local/bin/relaydesk\nbinary_sha256={}\n",
            sha256_hex(BINARY)
        ),
        false,
    )
    .await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(out.text().contains("already this RelayDesk"), "{}", out.text());
    assert_eq!(approver.keys(), [INSTALL_KEY, SETTINGS_KEY]);
    assert!(!has(&f.machine.steps(), "install-portable"));
    assert!(!has(&f.machine.steps(), "verify"));
}

#[tokio::test]
async fn a_pc_already_paired_keeps_its_pairing_and_an_existing_autostart_is_asked_about() {
    let f =
        Fixture::new(&format!("{UBUNTU_WAYLAND}paired_id=dev-old-07\nautostart=yes\nrunning=yes\n"), false)
            .await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(out.installed, "{}", out.text());
    assert_eq!(out.device.as_deref(), Some("dev-old-07"));
    assert!(!has(&f.admin_ops(), "pair"));
    assert!(!has(&f.machine.steps(), "pair"));
    assert!(!has(&f.machine.steps(), "start"), "already running");
    assert_eq!(approver.keys(), [INSTALL_KEY, OVERWRITE_KEY, SETTINGS_KEY]);
    assert_eq!(f.admin_body("agent")["devices"], json!(["dev-old-07"]));
}

#[tokio::test]
async fn nobody_logged_in_means_no_start_now_only_at_login() {
    let f = Fixture::new(
        "os=Linux\narch=x86_64\nhome=/home/bos\nconfig_dir=/home/bos/.config\ndesktop_program=Xorg\n",
        false,
    )
    .await;
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::yes(), "")).await;
    assert!(out.installed, "{}", out.text());
    assert!(!has(&f.machine.steps(), "start"));
    assert!(out.text().contains("starts at the next login"), "{}", out.text());
}

#[tokio::test]
async fn a_desktop_session_out_of_reach_is_reported_not_failed() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    f.machine.answer("start", 0, "no-display");
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::yes(), "")).await;
    assert!(out.installed);
    assert!(out.text().contains("starts at the next login"), "{}", out.text());
}

#[tokio::test]
async fn a_failed_pairing_says_what_is_installed_and_registers_nothing() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    f.machine.answer("pair", 1, "invalid or expired pairing code");
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::yes(), "")).await;
    assert!(!out.installed);
    assert!(out.text().contains("Installed but not paired"), "{}", out.text());
    assert!(!has(&f.admin_ops(), "agent"));
    assert!(f.env().is_empty());
}

// ── C-lite's token ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_second_pc_gets_a_token_for_both_and_the_old_one_is_revoked() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    f.admin.lock().unwrap().agents.push(json!({
        "id": "agent-0", "devices": ["dev-first"], "tools": ["devices_list", "desktop_click"], "revoked": false
    }));
    std::fs::write(f.paths.env_file(), "OTHER=1\nRELAYDESK_AGENT_TOKEN=old-token-value\n").unwrap();
    let out = f.run(request("pc-kantor"), &f.ctx(Scripted::yes(), "  agent_id: agent-0\n")).await;
    assert!(out.installed, "{}", out.text());
    let agent = f.admin_body("agent");
    assert_eq!(agent["devices"], json!(["dev-first", "dev-new-01"]));
    // The tools the owner gave the old token are kept.
    assert_eq!(agent["tools"], json!(["devices_list", "desktop_click"]));
    assert_eq!(f.admin_body("revoke"), json!({"id": "agent-0", "kind": "agent"}));
    let env = f.env();
    assert!(env.contains("OTHER=1") && !env.contains("old-token-value"), "{env}");
    assert_eq!(env.matches("RELAYDESK_AGENT_TOKEN=").count(), 1);
}

#[tokio::test]
async fn a_token_that_already_reaches_the_pc_is_left_as_it_is() {
    let f = Fixture::new(&format!("{UBUNTU_WAYLAND}paired_id=dev-new-01\n"), false).await;
    f.admin
        .lock()
        .unwrap()
        .agents
        .push(json!({"id": "agent-0", "devices": ["*"], "tools": ["*"], "revoked": false}));
    std::fs::write(f.paths.env_file(), "RELAYDESK_AGENT_TOKEN=kept-token\n").unwrap();
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "  agent_id: agent-0\n")).await;
    assert!(out.installed, "{}", out.text());
    assert!(!has(&f.admin_ops(), "agent"));
    assert!(f.env().contains("kept-token"));
    // relaydesk was not in toolsets: that change alone is asked.
    assert_eq!(approver.keys(), [INSTALL_KEY, SETTINGS_KEY]);
    assert!(toolsets(&f.settings()).contains(&"relaydesk".to_string()));
}

#[tokio::test]
async fn a_denied_settings_change_leaves_the_pc_paired_and_c_lite_unchanged() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let approver = Scripted::new(&[ApprovalChoice::Once, ApprovalChoice::Deny]);
    let out = f.run(request("pc-kantor"), &f.ctx(approver, "")).await;
    assert!(out.installed, "installed and paired; only C-lite's side is missing");
    assert!(out.text().contains("C-lite was not registered"), "{}", out.text());
    assert!(!has(&f.admin_ops(), "agent"), "no token made that nobody stores");
    assert!(f.env().is_empty());
}

// ── Windows ──────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn windows_gets_the_exe_in_local_app_data_a_startup_shortcut_and_the_code_via_data() {
    let f = Fixture::new(WINDOWS_OPEN, true).await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(out.installed, "{}", out.text());
    assert_eq!(approver.keys(), [INSTALL_KEY, SETTINGS_KEY]);
    let uploads = f.machine.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].0, "C:\\Users\\bos\\AppData\\Local\\RelayDesk\\relaydesk.exe.clite-new");
    assert_eq!(uploads[0].1, EXE);
    assert_eq!(f.machine.steps(), ["probe", "verify", "install-portable", "pair", "autostart", "start"]);
    let (verify, _) = f.machine.script("verify");
    assert!(verify.contains("Get-FileHash") && verify.contains(&sha256_hex(EXE)));
    let (pair, input) = f.machine.script("pair");
    assert_eq!(input.as_deref(), Some(PAIR_CODE));
    assert!(pair.contains("$global:CliteData") && !pair.contains(PAIR_CODE));
    assert!(pair.contains("'C:\\Users\\bos\\AppData\\Local\\RelayDesk\\relaydesk.exe' 'pair'"), "{pair}");
    let (autostart, _) = f.machine.script("autostart");
    assert!(autostart.contains("RelayDesk.lnk") && autostart.contains("connector --autostart"));
    let (start, _) = f.machine.script("start");
    assert!(start.contains("-LogonType Interactive") && start.contains("Unregister-ScheduledTask"));
    assert!(out.text().contains("SmartScreen"), "{}", out.text());
}

#[tokio::test]
async fn windows_server_core_is_headless_and_gets_nothing() {
    let f = Fixture::new("os=windows\narch=AMD64\ninstallation=Server Core\nuser=SRV\\deploy\n", true).await;
    let approver = Scripted::yes();
    let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
    assert!(!out.installed);
    assert!(out.text().contains("has no desktop"), "{}", out.text());
    assert!(out.text().contains("host: pc-kantor"), "{}", out.text());
    assert!(approver.keys().is_empty() && f.machine.uploads().is_empty() && f.admin_ops().is_empty());
}

// ── what RelayDesk does not run on ───────────────────────────────────────────────────────

#[tokio::test]
async fn macos_arm_and_32_bit_are_refused_with_the_reason_and_nothing_is_asked() {
    for (probe, says) in [
        ("os=Darwin\narch=arm64\n", "macOS"),
        ("os=Linux\narch=aarch64\nsession=x11,,yes\n", "aarch64"),
        ("os=windows\narch=ARM64\ninstallation=Client\n", "ARM64"),
        ("os=Linux\narch=i686\nsession=x11,,yes\n", "amd64"),
        ("os=FreeBSD\narch=amd64\n", "neither Linux nor Windows"),
    ] {
        let f = Fixture::new(probe, probe.contains("windows")).await;
        let approver = Scripted::yes();
        let out = f.run(request("pc-kantor"), &f.ctx(approver.clone(), "")).await;
        assert!(!out.installed);
        assert!(out.text().contains("Nothing was installed") && out.text().contains(says), "{}", out.text());
        assert!(approver.keys().is_empty() && f.machine.uploads().is_empty(), "{probe}");
    }
}

// ── no desktop: shell only ───────────────────────────────────────────────────────────────

fn adhoc_request(register: bool) -> Request {
    Request {
        host: "vps-1".into(),
        adhoc: Some(json!({"address": "10.20.0.30", "user": "deploy", "key": "~/.ssh/id_ed25519"})),
        method: Method::Auto,
        start: true,
        register_host: register,
    }
}

#[tokio::test]
async fn a_server_with_no_desktop_gets_nothing_and_a_hosts_entry_is_offered() {
    let f = Fixture::new("os=Linux\narch=x86_64\nsession=tty,,yes\n", false).await;
    let approver = Scripted::yes();
    let out = f.run(adhoc_request(false), &f.ctx(approver.clone(), "")).await;
    assert!(!out.installed);
    let text = out.text();
    assert!(text.contains("has no desktop") && text.contains("address: 10.20.0.30"), "{text}");
    assert!(approver.keys().is_empty());
    assert!(f.settings().get("hosts").is_none());
}

#[tokio::test]
async fn register_host_adds_the_server_to_hosts_after_asking_and_writes_no_secret() {
    let f = Fixture::new("os=Linux\narch=x86_64\n", false).await;
    let approver = Scripted::yes();
    let out = f.run(adhoc_request(true), &f.ctx(approver.clone(), "")).await;
    assert!(!out.installed);
    assert_eq!(approver.keys(), [SETTINGS_KEY]);
    let settings = f.settings();
    assert_eq!(settings["hosts"]["vps-1"]["address"].as_str(), Some("10.20.0.30"));
    assert_eq!(settings["hosts"]["vps-1"]["key"].as_str(), Some("~/.ssh/id_ed25519"));
    assert!(out.text().contains("Added vps-1 to hosts"), "{}", out.text());
    assert!(f.admin_ops().is_empty() && f.machine.uploads().is_empty());
}

// ── refusals before anything is touched ──────────────────────────────────────────────────

#[tokio::test]
async fn a_loopback_gateway_is_refused_for_another_pc() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let mut ctx = f.ctx(Scripted::yes(), "");
    ctx.config =
        Arc::new(Config::from_yaml_asking("relaydesk:\n  gateway: http://127.0.0.1:8787\n").unwrap());
    let out = f.run(request("pc-kantor"), &ctx).await;
    assert!(out.text().contains("loopback"), "{}", out.text());
    assert!(f.machine.steps().is_empty());
}

#[tokio::test]
async fn plan_mode_unattended_runs_and_chat_apps_are_refused_up_front() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    for (platform, mode, says) in [
        ("cli", PermissionMode::Plan, "plan mode"),
        ("cron", PermissionMode::Normal, "no one at the keyboard"),
        ("telegram", PermissionMode::Normal, "relaydesk.allow_remote"),
    ] {
        let mut ctx = f.ctx(Scripted::yes(), "");
        ctx.platform = platform.into();
        ctx.mode = mode;
        let out = install(request("pc-kantor"), &ctx).await;
        assert!(!out.installed);
        assert!(out.text().contains(says), "{platform}: {}", out.text());
    }
    assert!(f.machine.steps().is_empty());
}

#[tokio::test]
async fn without_the_admin_token_nothing_is_installed_and_the_fix_is_named() {
    let f = Fixture::new(UBUNTU_WAYLAND, false).await;
    let out = install(request("pc-kantor"), &f.ctx(Scripted::yes(), "")).await;
    assert!(out.text().contains("RELAYDESK_ADMIN_TOKEN is not set"), "{}", out.text());
}

#[test]
fn a_password_is_never_taken_as_an_argument() {
    for key in ["password", "pass", "secret", "token"] {
        let e = request_from_args(&json!({"host": "pc", key: "x"})).unwrap_err();
        assert!(e.contains("never goes through the chat"), "{e}");
    }
    let r = request_from_args(&json!({"host": "vps", "address": "10.0.0.5", "port": 2222})).unwrap();
    assert_eq!(r.adhoc.unwrap()["port"], json!("2222"));
    assert!(request_from_args(&json!({"host": "local"})).unwrap().is_local());
    assert!(request_from_args(&json!({})).is_err());
    assert!(request_from_args(&json!({"host": "pc", "method": "snap"})).is_err());
}

#[test]
fn an_adhoc_machine_with_a_password_key_is_refused_by_the_inventory_rules() {
    let req = Request {
        host: "win-1".into(),
        adhoc: Some(json!({"address": "10.0.0.9", "transport": "winrm", "user": "bos", "password": "x"})),
        method: Method::Auto,
        start: true,
        register_host: false,
    };
    let e = host_of(&req, &Config::default()).unwrap_err();
    assert!(e.contains("never goes into the config"), "{e}");
}

// ── pieces ───────────────────────────────────────────────────────────────────────────────

#[test]
fn the_device_id_is_read_from_relaydesk_pair() {
    assert_eq!(paired_device("Paired device: 4f2a9c\nSaved configuration: /x").as_deref(), Some("4f2a9c"));
    assert_eq!(paired_device("error: invalid or expired pairing code"), None);
    assert_eq!(paired_device("Paired device: ;rm"), None);
}

#[test]
fn sums_are_read_in_both_formats_and_junk_is_skipped() {
    let h = "a".repeat(64);
    let sums = release::parse_sums(&format!("{h}  relaydesk.exe\n{h} *relaydesk-linux-amd64\nnot a line\n"));
    assert_eq!(sums.len(), 2);
    assert_eq!(sums[1].1, "relaydesk-linux-amd64");
}

#[test]
fn the_release_comes_over_https_or_from_a_folder_only() {
    assert!(release::HttpFetch::new("http://example.com/releases", "v1").is_err());
    let config = Config::from_yaml_asking("relaydesk:\n  install:\n    release: \"v1; rm -rf /\"\n").unwrap();
    assert!(release::from_config(&config).is_err());
    let config =
        Config::from_yaml_asking("relaydesk:\n  install:\n    source: /srv/relaydesk-release\n").unwrap();
    let (release, fetch) = release::from_config(&config).unwrap();
    assert_eq!(release, release::DEFAULT_RELEASE);
    assert_eq!(fetch.describe(), "/srv/relaydesk-release");
}

#[tokio::test]
async fn a_release_folder_works_offline_and_refuses_names_with_paths() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("relaydesk.exe"), EXE).unwrap();
    std::fs::write(dir.path().join("SHA256SUMS"), format!("{}  relaydesk.exe\n", sha256_hex(EXE))).unwrap();
    let fetch = release::DirFetch(dir.path().to_path_buf());
    let checked = release::fetch_checked(&fetch, release::Asset::WindowsExe).await.unwrap();
    assert_eq!(checked.bytes, EXE);
    assert!(fetch.get("../SHA256SUMS").await.is_err());
}

#[test]
fn the_tools_preset_leaves_root_out_and_rejects_unknown_names() {
    let tools = agent_tools(&Config::default()).unwrap();
    assert!(
        tools.contains(&"session_acquire".to_string()) && !tools.contains(&"system_exec_root".to_string())
    );
    let config =
        Config::from_yaml_asking("relaydesk:\n  install:\n    tools: [devices_list, rm_rf]\n").unwrap();
    assert!(agent_tools(&config).is_err());
}

#[test]
fn shell_words_in_paths_and_names_are_quoted() {
    let pair = posix_pair("/home/bo s/.local/bin/relaydesk", "https://gw.example", "pc;reboot", false);
    assert!(
        pair.contains(
            "'/home/bo s/.local/bin/relaydesk' pair --gateway https://gw.example --name 'pc;reboot'"
        ),
        "{pair}"
    );
    let win = win_pair("C:\\a'b\\relaydesk.exe", "https://gw", "x", false);
    assert!(win.contains("'C:\\a''b\\relaydesk.exe'"), "{win}");
    assert!(desktop_entry("/home/a b/relaydesk").contains("Exec=\"/home/a b/relaydesk\" connector"));
}
