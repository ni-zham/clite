//! Tests for the `artex_*` tools. Nothing here reaches a real ARTEX: a fake HTTP server (axum
//! on loopback) answers, and the token is an obvious fake.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use clite_core::async_trait;
use clite_core::{ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, ToolContext};
use serde_json::{Value, json};

use super::config::{self, EndpointPaths};
use super::{ArtexOp, ArtexTool, error_message, plan};

const TOKEN: &str = "fake-artex-token-not-real";
const TOKEN_ENV: &str = "CLITE_TEST_ARTEX_TOKEN";

// ── a fake user for the approval gate ────────────────────────────────────────────────────

struct FakeUser {
    answer: ApprovalChoice,
    requests: Mutex<Vec<ApprovalRequest>>,
}

impl FakeUser {
    fn answering(answer: ApprovalChoice) -> Arc<FakeUser> {
        Arc::new(FakeUser { answer, requests: Mutex::new(Vec::new()) })
    }
    fn asked(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeUser {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        self.answer
    }
}

// ── the fake ARTEX HTTP server ───────────────────────────────────────────────────────────

type Seen = Arc<Mutex<Vec<(String, String, Option<String>, Value)>>>;

fn reply(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

async fn handle(
    State(seen): State<Seen>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
    let body: Value =
        if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap_or(Value::Null) };
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or("").to_string();
    seen.lock().unwrap().push((method.to_string(), path.clone(), auth.clone(), body.clone()));

    // /health needs no token; everything else needs the bearer token.
    let authed = auth.as_deref() == Some(&format!("Bearer {TOKEN}"));
    if path != "/health" && !authed {
        return reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}));
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/health") => reply(StatusCode::OK, json!({"status": "ok"})),
        ("GET", "/api/tasks") => {
            let all = json!([
                {"id": "t1", "status": "running"},
                {"id": "t2", "status": "done"},
            ]);
            let rows: Vec<Value> = all
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| {
                    query.split('&').filter(|p| !p.is_empty()).all(|p| {
                        let (k, v) = p.split_once('=').unwrap_or((p, ""));
                        row[k] == v
                    })
                })
                .cloned()
                .collect();
            reply(StatusCode::OK, Value::Array(rows))
        }
        ("GET", "/api/tasks/t1") => {
            // Echo the auth header back so the redaction path can be checked.
            reply(StatusCode::OK, json!({"id": "t1", "status": "running", "seen_auth": auth}))
        }
        ("GET", p) if p.starts_with("/api/tasks/") => {
            reply(StatusCode::NOT_FOUND, json!({"message": "no such task"}))
        }
        ("POST", "/api/tasks") => {
            let mut created = body.clone();
            if let Value::Object(map) = &mut created {
                map.insert("id".into(), json!("t9"));
            }
            reply(StatusCode::CREATED, created)
        }
        ("POST", "/api/tasks/t1/retest") => reply(StatusCode::OK, json!({"id": "t1", "retest": true})),
        _ => reply(StatusCode::NOT_FOUND, json!({"message": "not found"})),
    }
}

async fn fake_artex() -> (SocketAddr, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().fallback(handle).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, seen)
}

// ── a home with a config and a .env ──────────────────────────────────────────────────────

struct Home {
    dir: tempfile::TempDir,
    paths: Paths,
    config: Config,
}

impl Home {
    fn new(base_url: &str, token: Option<&str>) -> Home {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        if let Some(token) = token {
            std::fs::write(paths.env_file(), format!("{TOKEN_ENV}={token}\n")).unwrap();
        }
        let config = Config::from_yaml(&format!(
            "artex:\n  base_url: {base_url}\n  token_env: {TOKEN_ENV}\n  timeout: 5\napprovals:\n  ask: all\n"
        ))
        .unwrap();
        Home { dir, paths, config }
    }

    fn ctx(&self, mode: PermissionMode, user: &Arc<FakeUser>) -> ToolContext {
        let mut ctx = ToolContext::for_test(self.dir.path().to_path_buf(), self.paths.clone());
        ctx.config = Arc::new(self.config.clone());
        ctx.approver = user.clone() as Arc<dyn Approver>;
        ctx.mode = mode;
        ctx
    }
}

async fn call(home: &Home, op: ArtexOp, mode: PermissionMode, user: &Arc<FakeUser>, args: Value) -> Value {
    let tool = ArtexTool { op };
    let raw = clite_core::Tool::call(&tool, args, &home.ctx(mode, user)).await;
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("not JSON ({e}): {raw}"))
}

// ── config ───────────────────────────────────────────────────────────────────────────────

#[test]
fn config_defaults_and_overrides() {
    let home = Home::new("http://artex.internal/", Some(TOKEN));
    let cfg = config::load(&home.config, &home.paths).unwrap();
    // The trailing slash is trimmed.
    assert_eq!(cfg.base_url, "http://artex.internal");
    assert_eq!(cfg.token_env, TOKEN_ENV);
    assert_eq!(cfg.token_header, "Authorization");
    assert_eq!(cfg.token_scheme, "Bearer");
    assert_eq!(cfg.paths, EndpointPaths::default());
    assert_eq!(config::token(&home.paths, &cfg).as_deref(), Some(TOKEN));

    let config = Config::from_yaml(
        "artex:\n  base_url: https://x\n  token_scheme: \"\"\n  paths:\n    health: /ping\n    get_task: /v2/tasks/{id}\n",
    )
    .unwrap();
    let cfg = config::load(&config, &home.paths).unwrap();
    assert_eq!(cfg.token_scheme, "");
    assert_eq!(cfg.paths.health, "/ping");
    assert_eq!(cfg.paths.get_task, "/v2/tasks/{id}");
    // Untouched paths keep their defaults.
    assert_eq!(cfg.paths.list_tasks, EndpointPaths::default().list_tasks);
}

#[test]
fn config_refuses_inline_token_and_needs_base_url() {
    let home = Home::new("http://x", None);
    let with_token = Config::from_yaml("artex:\n  base_url: http://x\n  token: oops\n").unwrap();
    let err = config::load(&with_token, &home.paths).unwrap_err();
    assert!(err.contains("token_env"), "{err}");

    let empty = Config::from_yaml("other: 1\n").unwrap();
    let err = config::load(&empty, &home.paths).unwrap_err();
    assert!(err.contains("base_url") && err.contains("ARTEX_URL"), "{err}");
    assert!(!config::configured(&empty));
}

#[test]
fn plan_builds_paths_and_encodes_id() {
    let home = Home::new("http://x", None);
    let cfg = config::load(&home.config, &home.paths).unwrap();
    let req = plan(&cfg, ArtexOp::ListTasks, None, None, vec![("status".into(), "running".into())]).unwrap();
    assert_eq!(req.path, "/api/tasks");
    assert_eq!(req.query, vec![("status".to_string(), "running".to_string())]);

    let req = plan(&cfg, ArtexOp::GetTask, Some("a b/c"), None, Vec::new()).unwrap();
    assert_eq!(req.path, "/api/tasks/a%20b%2Fc");

    // A missing id for an operation that needs one is an error.
    assert!(plan(&cfg, ArtexOp::Retest, None, None, Vec::new()).is_err());
}

#[test]
fn error_message_reads_common_keys() {
    assert_eq!(error_message(400, &json!({"message": "bad"})), "bad");
    assert_eq!(error_message(500, &json!({"error": "boom"})), "boom");
    assert_eq!(error_message(404, &json!({"detail": "gone"})), "gone");
    assert_eq!(error_message(503, &json!({})), "HTTP 503");
    assert_eq!(error_message(502, &json!("plain")), "plain");
}

// ── end to end against the fake server ───────────────────────────────────────────────────

#[tokio::test]
async fn health_needs_no_token() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), None);
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, ArtexOp::Health, PermissionMode::Plan, &user, json!({})).await;
    assert_eq!(out["status"], 200, "{out}");
    assert_eq!(out["result"]["status"], "ok", "{out}");
}

#[tokio::test]
async fn list_tasks_sends_token_and_query() {
    let (addr, seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(
        &home,
        ArtexOp::ListTasks,
        PermissionMode::Normal,
        &user,
        json!({"query": {"status": "running"}}),
    )
    .await;
    assert_eq!(out["status"], 200, "{out}");
    let rows = out["result"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "query should filter to one row: {out}");
    assert_eq!(rows[0]["id"], "t1");
    // A read never asks for approval.
    assert!(user.asked().is_empty());
    // The bearer token reached the server.
    let (_, _, auth, _) = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(auth.as_deref(), Some(&format!("Bearer {TOKEN}")[..]));
}

#[tokio::test]
async fn get_task_redacts_the_token() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let tool = ArtexTool { op: ArtexOp::GetTask };
    let raw =
        clite_core::Tool::call(&tool, json!({"id": "t1"}), &home.ctx(PermissionMode::Normal, &user)).await;
    // The server echoed the auth header; the raw token must not appear, redacted instead.
    assert!(!raw.contains(TOKEN), "token leaked: {raw}");
    assert!(raw.contains("[REDACTED]"), "token not redacted: {raw}");
}

#[tokio::test]
async fn get_task_unknown_id_is_an_error() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, ArtexOp::GetTask, PermissionMode::Normal, &user, json!({"id": "nope"})).await;
    assert_eq!(out["status"], 404, "{out}");
    assert!(out["error"].as_str().unwrap().contains("no such task"), "{out}");
}

#[tokio::test]
async fn create_task_is_gated_and_forwards_the_body() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));

    // Plan mode refuses a write.
    let denier = FakeUser::answering(ApprovalChoice::Deny);
    let out =
        call(&home, ArtexOp::CreateTask, PermissionMode::Plan, &denier, json!({"body": {"target": "x"}}))
            .await;
    assert_eq!(out["status"], "blocked", "plan mode should block: {out}");

    // A denial in normal mode blocks too, after asking.
    let out =
        call(&home, ArtexOp::CreateTask, PermissionMode::Normal, &denier, json!({"body": {"target": "x"}}))
            .await;
    assert_eq!(out["status"], "blocked", "{out}");
    assert_eq!(denier.asked().len(), 1, "the user should have been asked once");

    // An approval lets it through and the body is forwarded.
    let yes = FakeUser::answering(ApprovalChoice::Once);
    let out =
        call(&home, ArtexOp::CreateTask, PermissionMode::Normal, &yes, json!({"body": {"target": "x"}}))
            .await;
    assert_eq!(out["status"], 201, "{out}");
    assert_eq!(out["result"]["id"], "t9", "{out}");
    assert_eq!(out["result"]["target"], "x", "the body should be forwarded: {out}");
}

#[tokio::test]
async fn retest_needs_an_id_and_approval() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));

    // No id is a plain error before any request.
    let yes = FakeUser::answering(ApprovalChoice::Once);
    let out = call(&home, ArtexOp::Retest, PermissionMode::Normal, &yes, json!({})).await;
    assert!(out["error"].as_str().unwrap().contains("id is required"), "{out}");

    let out = call(&home, ArtexOp::Retest, PermissionMode::Normal, &yes, json!({"id": "t1"})).await;
    assert_eq!(out["status"], 200, "{out}");
    assert_eq!(out["result"]["retest"], true, "{out}");
    assert_eq!(yes.asked().len(), 1);
}

#[tokio::test]
async fn unattended_write_refuses_with_no_one_to_ask() {
    let (addr, _seen) = fake_artex().await;
    let home = Home::new(&format!("http://{addr}"), Some(TOKEN));
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let mut ctx = home.ctx(PermissionMode::Normal, &user);
    ctx.platform = "cron".into();
    let tool = ArtexTool { op: ArtexOp::CreateTask };
    let raw = clite_core::Tool::call(&tool, json!({"body": {"target": "x"}}), &ctx).await;
    let out: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(out["status"], "blocked", "{out}");
    // An unattended run refuses with no one to ask rather than acting on its own.
    assert!(out["error"].as_str().unwrap().contains("no one to ask"), "{out}");
}
