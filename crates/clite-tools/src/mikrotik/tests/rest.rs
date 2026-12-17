//! The tool over the REST API against a fake RouterOS v7 REST server (axum on loopback).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use clite_core::{ApprovalChoice, PermissionMode, Tool};
use serde_json::{Value, json};

use super::{FakeUser, Home, PASSWORD, USER, router_yaml};
use crate::mikrotik::MikrotikTool;

type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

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
    let expected =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASSWORD}")));
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
        return reply(StatusCode::UNAUTHORIZED, json!({"error": 401, "message": "Unauthorized"}));
    }
    let body: Value =
        if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap_or(Value::Null) };
    seen.lock().unwrap().push((method.to_string(), uri.path().to_string(), body.clone()));
    let interfaces = json!([
        {".id": "*1", "name": "ether1", "type": "ether", "running": "true"},
        {".id": "*2", "name": "ether2", "type": "ether", "running": "false"},
        {".id": "*3", "name": "bridge1", "type": "bridge", "running": "true"},
    ]);
    match (method.as_str(), uri.path()) {
        ("GET", "/rest/interface") => reply(StatusCode::OK, interfaces),
        ("POST", "/rest/interface/print") => {
            let queries: Vec<String> = body[".query"]
                .as_array()
                .map(|q| q.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let rows: Vec<Value> = interfaces
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| {
                    queries.iter().all(|q| {
                        let (k, v) = q.split_once('=').unwrap();
                        row[k] == v
                    })
                })
                .cloned()
                .collect();
            reply(StatusCode::OK, Value::Array(rows))
        }
        ("PUT", "/rest/ip/address") if body["interface"] == "nope" => reply(
            StatusCode::BAD_REQUEST,
            json!({"error": 400, "message": "Bad Request", "detail": "input does not match any value of interface"}),
        ),
        ("PUT", "/rest/ip/address") => {
            let mut created = body.clone();
            created[".id"] = json!("*9");
            reply(StatusCode::CREATED, created)
        }
        ("PATCH", "/rest/ip/address/*9") => {
            reply(StatusCode::OK, json!({".id": "*9", "comment": body["comment"]}))
        }
        ("DELETE", "/rest/ip/address/*9") => StatusCode::NO_CONTENT.into_response(),
        ("POST", "/rest/ip/address/add") => reply(StatusCode::OK, json!({"ret": "*A"})),
        ("GET", "/rest/system/identity") => reply(StatusCode::OK, json!({"name": "fake-rest-router"})),
        ("GET", "/rest/system/resource") => {
            reply(StatusCode::OK, json!({"version": "7.16 (stable)", "board-name": "FAKE-2", "uptime": "5m"}))
        }
        ("POST", "/rest/system/reboot") => reply(StatusCode::OK, json!([])),
        _ => reply(StatusCode::NOT_FOUND, json!({"error": 404, "message": "Not Found"})),
    }
}

async fn fake_rest() -> (SocketAddr, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().fallback(handle).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, seen)
}

async fn home(password: &str) -> (Home, Seen) {
    let (addr, seen) = fake_rest().await;
    (Home::new(&router_yaml("v7", addr, "rest-http", &[]), password), seen)
}

async fn call(home: &Home, mode: PermissionMode, user: &Arc<FakeUser>, args: Value) -> Value {
    let raw = MikrotikTool.call(args, &home.ctx(mode, user)).await;
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("not JSON ({e}): {raw}"))
}

#[tokio::test]
async fn reads_use_get_and_print() {
    let (home, seen) = home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Plan, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    let out = call(
        &home,
        PermissionMode::Plan,
        &user,
        json!({"command": "/interface/print ?type=ether ?running=true"}),
    )
    .await;
    assert_eq!(out["rows"][0]["name"], "ether1", "{out}");
    assert_eq!(out["count"], 1);
    let seen = seen.lock().unwrap().clone();
    assert_eq!((seen[0].0.as_str(), seen[0].1.as_str()), ("GET", "/rest/interface"));
    assert_eq!((seen[1].0.as_str(), seen[1].1.as_str()), ("POST", "/rest/interface/print"));
    assert_eq!(seen[1].2, json!({".query": ["type=ether", "running=true"]}));
    assert!(user.asked().is_empty());
}

#[tokio::test]
async fn changes_use_put_patch_delete_after_approval() {
    let (home, seen) = home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/add", "params": {"address": "10.0.0.1/24", "interface": "ether1"}}),
    )
    .await;
    assert_eq!(out["rows"][0][".id"], "*9", "{out}");
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/set .id=*9 comment=uplink"}),
    )
    .await;
    assert_eq!(out["rows"][0]["comment"], "uplink", "{out}");
    let out =
        call(&home, PermissionMode::Normal, &user, json!({"command": "/ip/address/remove .id=*9"})).await;
    assert_eq!(out["count"], 0, "{out}");
    assert!(out.get("error").is_none(), "{out}");
    let methods: Vec<String> = seen.lock().unwrap().iter().map(|(m, p, _)| format!("{m} {p}")).collect();
    assert_eq!(
        methods,
        vec!["PUT /rest/ip/address", "PATCH /rest/ip/address/*9", "DELETE /rest/ip/address/*9"]
    );
    assert_eq!(user.asked().len(), 3);
}

#[tokio::test]
async fn plan_mode_sends_no_rest_change() {
    let (home, seen) = home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(&home, PermissionMode::Plan, &user, json!({"command": "/system/reboot"})).await;
    assert_eq!(out["status"], "blocked");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rest_errors_are_the_routers_error() {
    let (home, _seen) = home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/add address=10.9.9.1/24 interface=nope"}),
    )
    .await;
    let error = out["error"].as_str().unwrap();
    assert!(error.contains("input does not match any value of interface"), "{error}");
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/no/such/thing/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("Not Found"), "{out}");
}

#[tokio::test]
async fn a_wrong_rest_password_is_a_login_failure() {
    let wrong = "fake-wrong-rest-password";
    let (home, seen) = home(wrong).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let raw = MikrotikTool
        .call(json!({"command": "/interface/print"}), &home.ctx(PermissionMode::Normal, &user))
        .await;
    assert!(raw.contains("login failed"), "{raw}");
    assert!(!raw.contains(wrong));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_router_over_rest() {
    let (home, _seen) = home(PASSWORD).await;
    let report = crate::mikrotik::test_router(&home.paths, &home.config, None).await.unwrap();
    assert!(report.contains("identity: fake-rest-router"), "{report}");
    assert!(report.contains("board: FAKE-2"), "{report}");
}

// ── REST over HTTPS ──────────────────────────────────────────────────────────────────────

/// A listener that does the TLS handshake before handing the stream to axum.
struct TlsListener {
    tcp: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok((tcp, addr)) = self.tcp.accept().await else { continue };
            // A client that refuses the certificate ends here; wait for the next one.
            if let Ok(stream) = self.acceptor.accept(tcp).await {
                return (stream, addr);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

async fn fake_rest_tls(config: Arc<tokio_rustls::rustls::ServerConfig>) -> (SocketAddr, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().fallback(handle).with_state(seen.clone());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = TlsListener { tcp, acceptor: tokio_rustls::TlsAcceptor::from(config) };
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, seen)
}

#[tokio::test]
async fn rest_over_https_checks_the_pinned_ca() {
    let (ca_pem, server) = super::test_pki();
    let (addr, seen) = fake_rest_tls(server).await;
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("router-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let ca_path = ca_file.display().to_string();
    let user = FakeUser::answering(ApprovalChoice::Deny);

    let home = Home::new(&router_yaml("v7", addr, "rest", &[("tls_ca_file", &ca_path)]), PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");

    // The certificate's other name, reached at the configured address.
    let home = Home::new(
        &router_yaml("v7", addr, "rest", &[("tls_ca_file", &ca_path), ("tls_server_name", "localhost")]),
        PASSWORD,
    );
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");

    let home = Home::new(&router_yaml("v7", addr, "rest", &[]), PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out.get("error").is_some(), "an unknown CA is refused: {out}");

    let home = Home::new(&router_yaml("v7", addr, "rest", &[("tls_insecure_skip_verify", "true")]), PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    assert!(out["warning"].as_str().unwrap().contains("tls_insecure_skip_verify"), "{out}");
    assert_eq!(seen.lock().unwrap().len(), 3);
}
