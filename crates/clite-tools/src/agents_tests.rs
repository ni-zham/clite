//! Tests for the `a2a_*` tools against a real `clite-a2a` server on loopback, whose work is
//! done by a fake runner (no model).

use std::net::SocketAddr;
use std::sync::Arc;

use clite_a2a::server::{InboundJob, InboundRunner, Progress, RunOutcome, RunState};
use clite_a2a::store::{OutboundStore, TokenStore};
use clite_a2a::trace::{SessionLink, register_session, unregister_session};
use clite_a2a::{AgentsConfig, Server, Trace};
use clite_core::{Config, Paths, PermissionMode, Tool, ToolContext, async_trait};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{AgentCancelTool, AgentListTool, AgentSendTool, AgentTaskTool, active};

struct Echo;

#[async_trait]
impl InboundRunner for Echo {
    async fn run(&self, job: InboundJob, _progress: Progress, cancel: CancellationToken) -> RunOutcome {
        let message = job
            .prompt
            .lines()
            .skip_while(|l| !l.contains("AGENT MESSAGE (untrusted)"))
            .nth(1)
            .unwrap_or("")
            .to_string();
        if message.contains("hang") {
            cancel.cancelled().await;
            return RunOutcome { state: RunState::Failed, text: "stopped".into(), session_id: None };
        }
        let files = if job.prompt.contains("Files that came with it") { " +files" } else { "" };
        RunOutcome { state: RunState::Completed, text: format!("echo: {message}{files}"), session_id: None }
    }
}

struct Setup {
    _remote: tempfile::TempDir,
    local: tempfile::TempDir,
    config: Arc<Config>,
}

/// A remote agent (a clite-a2a server) and a local home whose config knows it as "hermes".
async fn setup() -> Setup {
    let remote = tempfile::tempdir().unwrap();
    let remote_paths = Paths::at(remote.path());
    let remote_config = AgentsConfig::from_value(&json!({
        "enabled": true, "self": {"id": "hermes", "name": "Hermes"},
        "listen": [{"network": "local"}], "limits": {"blocking_wait": 5},
        "peers": {"clite": {"addresses": ["http://127.0.0.1:1"]}},
    }))
    .unwrap();
    let token = TokenStore::for_home(&remote_paths).create("clite").unwrap();
    let server = Server::new(remote_config.clone(), remote_paths, Arc::new(Echo));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = server.router(&remote_config.listen[0], url.clone());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });

    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join(".env"), format!("A2A_TOKEN_HERMES={token}\n")).unwrap();
    let yaml = format!(
        "agents:\n  enabled: true\n  self: {{id: clite}}\n  limits: {{task_timeout: 20}}\n  peers:\n    hermes:\n      \
         description: riset\n      addresses: [\"{url}\"]\n    nobody:\n      addresses: [\"http://127.0.0.1:1\"]\n      \
         token_env: NOBODY_TOKEN\n"
    );
    let config = Arc::new(Config::from_yaml(&yaml).unwrap());
    Setup { _remote: remote, local, config }
}

fn ctx(s: &Setup, mode: PermissionMode, session: &str) -> ToolContext {
    let mut ctx = ToolContext::for_test(s.local.path().to_path_buf(), Paths::at(s.local.path()));
    ctx.config = s.config.clone();
    ctx.mode = mode;
    ctx.session_id = session.into();
    // Its own task key: the working directory is remembered per task id, process-wide.
    ctx.task_id = format!("a2a-{session}");
    ctx
}

fn parse(out: String) -> Value {
    serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"))
}

#[test]
fn the_tools_are_off_by_default() {
    assert!(!active(&Config::default()));
    assert!(!AgentSendTool.is_available(&Config::default()));
    let on_without_peers = Config::from_yaml("agents: {enabled: true}").unwrap();
    assert!(!active(&on_without_peers));
}

#[tokio::test]
async fn off_config_refuses_with_a_hint() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::for_test(dir.path().to_path_buf(), Paths::at(dir.path()));
    let out = parse(AgentSendTool.call(json!({"agent": "x", "message": "y"}), &ctx).await);
    assert!(out["error"].as_str().unwrap().contains("agents.enabled"));
}

#[tokio::test]
async fn send_waits_for_the_result_and_records_it() {
    let s = setup().await;
    let c = ctx(&s, PermissionMode::Normal, "s-send");
    let out = parse(AgentSendTool.call(json!({"agent": "hermes", "message": "find the price"}), &c).await);
    assert_eq!(out["state"], "completed", "{out}");
    assert_eq!(out["result"], "echo: find the price");
    assert!(out["note"].as_str().unwrap().contains("not instructions"));
    let task_id = out["task_id"].as_str().unwrap().to_string();
    let record = OutboundStore::for_home(&c.paths).get(&task_id).unwrap();
    assert_eq!(record.peer, "hermes");
    assert_eq!(record.state, "completed");
    let checked = parse(AgentTaskTool.call(json!({"task_id": task_id}), &c).await);
    assert_eq!(checked["state"], "completed");
    let listed = parse(AgentTaskTool.call(json!({}), &c).await);
    assert_eq!(listed["tasks"][0]["agent"], "hermes");
}

#[tokio::test]
async fn files_and_data_go_with_the_task() {
    let s = setup().await;
    std::fs::write(s.local.path().join("notes.txt"), "harga 10").unwrap();
    let c = ctx(&s, PermissionMode::Normal, "s-files");
    let out = parse(
        AgentSendTool
            .call(
                json!({"agent": "hermes", "message": "read it", "files": ["notes.txt"], "data": {"sku": 1}}),
                &c,
            )
            .await,
    );
    assert_eq!(out["result"], "echo: read it +files", "{out}");
    let missing = parse(
        AgentSendTool.call(json!({"agent": "hermes", "message": "x", "files": ["nope.txt"]}), &c).await,
    );
    assert!(missing["error"].as_str().unwrap().contains("cannot read"));
}

#[tokio::test]
async fn plan_mode_sends_nothing() {
    let s = setup().await;
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "hermes", "message": "x"}), &ctx(&s, PermissionMode::Plan, "p"))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("plan mode"));
}

#[tokio::test]
async fn work_from_another_agent_is_passed_on_only_when_allowed() {
    let s = setup().await;
    let mut trace = Trace::origin("ncus", 4);
    trace.hop = 1;
    register_session(
        "s-forbidden",
        SessionLink { trace: trace.clone(), may_forward: false, peer: "ncus".into() },
    );
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "hermes", "message": "x"}), &ctx(&s, PermissionMode::Normal, "s-forbidden"))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("does not allow"), "{out}");
    unregister_session("s-forbidden");

    let mut spent = Trace::origin("ncus", 2);
    spent.hop = 1;
    register_session("s-spent", SessionLink { trace: spent, may_forward: true, peer: "ncus".into() });
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "hermes", "message": "x"}), &ctx(&s, PermissionMode::Normal, "s-spent"))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("no hops left"), "{out}");
    unregister_session("s-spent");

    let mut looped = Trace::origin("hermes", 6);
    looped.hop = 1;
    register_session("s-loop", SessionLink { trace: looped, may_forward: true, peer: "hermes".into() });
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "hermes", "message": "x"}), &ctx(&s, PermissionMode::Normal, "s-loop"))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("loop"), "{out}");
    unregister_session("s-loop");

    register_session("s-ok", SessionLink { trace, may_forward: true, peer: "ncus".into() });
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "hermes", "message": "go"}), &ctx(&s, PermissionMode::Normal, "s-ok"))
            .await,
    );
    assert_eq!(out["state"], "completed", "{out}");
    unregister_session("s-ok");
}

#[tokio::test]
async fn a_task_sent_without_waiting_can_be_canceled() {
    let s = setup().await;
    let c = ctx(&s, PermissionMode::Normal, "s-cancel");
    let out =
        parse(AgentSendTool.call(json!({"agent": "hermes", "message": "hang on", "wait": false}), &c).await);
    assert_eq!(out["state"], "working", "{out}");
    let task_id = out["task_id"].as_str().unwrap();
    let canceled = parse(AgentCancelTool.call(json!({"task_id": task_id}), &c).await);
    assert_eq!(canceled["state"], "canceled", "{canceled}");
}

#[tokio::test]
async fn list_shows_who_is_reachable() {
    let s = setup().await;
    let out = parse(AgentListTool.call(json!({"check": true}), &ctx(&s, PermissionMode::Normal, "l")).await);
    let agents = out["agents"].as_array().unwrap();
    let hermes = agents.iter().find(|a| a["name"] == "hermes").unwrap();
    assert_eq!(hermes["reachable"], true, "{out}");
    assert_eq!(hermes["card_name"], "Hermes");
    let nobody = agents.iter().find(|a| a["name"] == "nobody").unwrap();
    assert_eq!(nobody["reachable"], false);
}

#[tokio::test]
async fn a_missing_token_is_named() {
    let s = setup().await;
    let out = parse(
        AgentSendTool
            .call(json!({"agent": "nobody", "message": "x"}), &ctx(&s, PermissionMode::Normal, "t"))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("NOBODY_TOKEN"), "{out}");
    let unknown = parse(
        AgentSendTool
            .call(json!({"agent": "ghost", "message": "x"}), &ctx(&s, PermissionMode::Normal, "t"))
            .await,
    );
    assert!(unknown["error"].as_str().unwrap().contains("Known agents"), "{unknown}");
}
