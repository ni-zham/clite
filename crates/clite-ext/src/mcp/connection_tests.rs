//! What goes wrong with a server while sessions use it: two that begin at once, a crash, a
//! session it forgot, calls nobody waits for. Against the fake stdio server of `tests.rs` and
//! an axum endpoint on 127.0.0.1.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use clite_core::Tool;
use serde_json::{Value, json};

use super::tests::{FAKE_ENV, FAKE_LOG, config_with, ctx, fake_answer, fake_stdio_spec, find, home};
use super::*;

/// The fake stdio server, writing down in `log` what happens to it.
fn spec(log: &Path, extra: Value) -> Value {
    let mut spec = fake_stdio_spec(json!({"env": {FAKE_ENV: "1", FAKE_LOG: log}}));
    spec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    spec
}

/// What followed `what` in the log, one entry per line that begins with it.
fn noted(log: &Path, what: &str) -> Vec<String> {
    let log = std::fs::read_to_string(log).unwrap_or_default();
    log.lines().filter_map(|l| l.strip_prefix(what)).map(|l| l.trim().to_string()).collect()
}

fn alive(pid: &str) -> bool {
    PathBuf::from("/proc").join(pid).exists()
}

async fn wait_until(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < until, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn call(tool: &Arc<dyn Tool>, args: Value, paths: &clite_core::Paths) -> Value {
    serde_json::from_str(&tool.call(args, &ctx(paths)).await).unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn sessions_that_begin_at_once_share_one_server_and_it_ends_with_the_last() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let config = config_with(json!({"fake": spec(&log, json!({}))}));
    let (one, two) = tokio::join!(connect_mcp_servers(&paths, &config), connect_mcp_servers(&paths, &config));
    assert_eq!(one, two);
    assert_eq!(one["fake"].len(), 5);
    let started = noted(&log, "start");
    assert_eq!(started.len(), 1, "one server per session");

    // Configured differently: the next session gets a new one, this one keeps its own.
    let tools = mcp_tools(&paths, &config);
    let other = config_with(json!({"fake": spec(&log, json!({"timeout": 9}))}));
    connect_mcp_servers(&paths, &other).await;
    assert_eq!(noted(&log, "start").len(), 2);
    let new = noted(&log, "start")[1].clone();
    let out = call(find(&tools, "mcp_fake_echo"), json!({"text": "still here"}), &paths).await;
    assert_eq!(out["structured"]["echoed"]["text"], "still here");
    assert!(alive(&started[0]) && noted(&log, "end").is_empty());
    drop(tools);
    wait_until("the replaced server goes on", || !alive(&started[0])).await;
    assert_eq!(noted(&log, "end").len(), 1, "it was not left to end by itself");
    assert!(alive(&new));

    // No longer configured: it ends once no session has its tools.
    let tools = mcp_tools(&paths, &other);
    connect_mcp_servers(&paths, &config_with(json!({}))).await;
    assert!(alive(&new));
    drop(tools);
    connect_mcp_servers(&paths, &config_with(json!({}))).await;
    wait_until("the removed server goes on", || !alive(&new)).await;
    assert!(mcp_servers_snapshot(&paths).is_empty());
}

#[tokio::test]
async fn a_server_that_crashed_is_started_again_by_the_next_call() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let config = config_with(json!({"fake": spec(&log, json!({}))}));
    connect_mcp_servers(&paths, &config).await;
    let tools = mcp_tools(&paths, &config);
    let echo = find(&tools, "mcp_fake_echo");
    let server = server(&paths, "fake").unwrap();
    let crashed = server.call_tool("crash", json!({})).await;
    assert!(crashed.contains("exited (stderr: ") && crashed.contains("crash requested"), "{crashed}");
    let out =
        tokio::join!(call(echo, json!({"text": "a"}), &paths), call(echo, json!({"text": "b"}), &paths));
    assert_eq!(
        (&out.0["structured"]["echoed"]["text"], &out.1["structured"]["echoed"]["text"]),
        (&json!("a"), &json!("b"))
    );
    assert_eq!(noted(&log, "start").len(), 2, "started once more, not once per call");
    // Stopped on purpose, it stays down.
    server.stop();
    let out = call(echo, json!({"text": "c"}), &paths).await;
    assert_eq!(out["error"], "mcp server 'fake' is not connected");
    stop_servers(&paths);
}

#[tokio::test]
async fn a_server_that_does_not_come_back_is_left_alone_for_a_while() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let command = dir.path().join("server");
    let exe = std::env::current_exe().unwrap();
    std::fs::copy(&exe, &command).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let server =
        McpServer::new("fake", spec(&log, json!({"command": command})), &paths, &config_with(json!({})));
    server.start().await.unwrap();
    std::fs::remove_file(&command).unwrap();
    server.call_tool("crash", json!({})).await;
    let failed = server.call_tool("echo", json!({})).await;
    assert!(failed.contains("could not start mcp server 'fake'"), "{failed}");
    let waiting = server.call_tool("echo", json!({})).await;
    assert!(waiting.contains("is down; it is tried again in 5s (could not start"), "{waiting}");
}

#[tokio::test]
async fn a_call_nobody_waits_for_is_taken_back() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let spec = spec(&log, json!({"timeout": 1}));
    let server = McpServer::new("fake", spec, &paths, &config_with(json!({})));
    server.start().await.unwrap();
    // The turn is stopped.
    let stopped =
        tokio::time::timeout(Duration::from_millis(200), server.call_tool("silent", json!({}))).await;
    assert!(stopped.is_err());
    wait_until("the server is not told", || noted(&log, "notifications/cancelled").len() == 1).await;
    // It takes too long.
    let late = server.call_tool("silent", json!({})).await;
    assert!(late.contains("did not answer tools/call within 1s"), "{late}");
    wait_until("the server is not told", || noted(&log, "notifications/cancelled").len() == 2).await;
    assert_eq!(noted(&log, "silent"), noted(&log, "notifications/cancelled"));
    // An answered one is not.
    server.call_tool("echo", json!({})).await;
    server.call_tool("echo", json!({})).await;
    assert_eq!(noted(&log, "notifications/cancelled").len(), 2);
    assert_eq!(noted(&log, "start").len(), 1);
    server.stop();
}

#[tokio::test]
async fn output_that_is_not_text_does_not_end_the_connection() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let server = McpServer::new("fake", spec(&log, json!({})), &paths, &config_with(json!({})));
    server.start().await.unwrap();
    for _ in 0..3 {
        assert_eq!(server.call_tool("noise", json!({})).await, r#"{"result":"done"}"#);
    }
    assert_eq!(noted(&log, "start").len(), 1);
    server.stop();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_server_ends_with_everything_it_started() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let server = McpServer::new("fake", spec(&log, json!({})), &paths, &config_with(json!({})));
    server.start().await.unwrap();
    server.call_tool("helper", json!({})).await;
    let pids = [noted(&log, "start"), noted(&log, "helper")].concat();
    assert!(pids.len() == 2 && pids.iter().all(|p| alive(p)));
    server.shut_down().await;
    assert_eq!(noted(&log, "end").len(), 1, "it had no time to finish");
    wait_until("something of it goes on", || !pids.iter().any(|p| alive(p))).await;
}

// ── Streamable HTTP ──────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Endpoint {
    /// How many sessions were begun, and the one it knows.
    begun: u32,
    session: Option<String>,
    /// The status for a session it does not know.
    unknown: u16,
    calls: Vec<String>,
    /// Sessions the client ended.
    ended: Vec<String>,
}

type Shared = Arc<Mutex<Endpoint>>;

async fn endpoint() -> (Shared, String) {
    let state: Shared = Arc::default();
    let app = Router::new().route("/mcp", any(handle)).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, url)
}

async fn handle(State(state): State<Shared>, method: Method, headers: HeaderMap, body: String) -> Response {
    let mut state = state.lock().unwrap();
    let session = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    if method == Method::DELETE {
        state.ended.extend(session);
        return StatusCode::NO_CONTENT.into_response();
    }
    let message: Value = serde_json::from_str(&body).unwrap();
    if message["method"] == "initialize" {
        state.begun += 1;
        let id = format!("session-{}", state.begun);
        state.session = Some(id.clone());
        let headers = [("content-type", "application/json"), ("mcp-session-id", id.as_str())];
        return (headers, fake_answer(&message).unwrap().to_string()).into_response();
    }
    if session.is_none() || session != state.session {
        let status = StatusCode::from_u16(state.unknown).unwrap();
        return (status, "Bad Request: no valid session").into_response();
    }
    let Some(answer) = fake_answer(&message) else { return StatusCode::ACCEPTED.into_response() };
    if message["method"] != "tools/call" {
        return ([("content-type", "application/json")], answer.to_string()).into_response();
    }
    let tool = message["params"]["name"].as_str().unwrap().to_string();
    state.calls.push(tool.clone());
    let events = match tool.as_str() {
        "nothing" => String::new(),
        _ => format!("data: {answer}\n\n"),
    };
    let first = futures::stream::once(async move { Ok::<_, std::io::Error>(events) });
    let body = match tool.as_str() {
        // The answer, and a stream that stays open.
        "echo" => Body::from_stream(futures::StreamExt::chain(first, futures::stream::pending())),
        _ => Body::from_stream(first),
    };
    ([("content-type", "text/event-stream")], body).into_response()
}

#[tokio::test]
async fn an_answer_over_http_is_there_before_its_stream_ends() {
    let (_dir, paths) = home();
    let (state, url) = endpoint().await;
    let server =
        McpServer::new("remote", json!({"url": url, "timeout": 30}), &paths, &config_with(json!({})));
    server.start().await.unwrap();
    let begun = Instant::now();
    let out = server.call_tool("echo", json!({"text": "hi"})).await;
    assert!(out.contains("hi"), "{out}");
    let nothing = server.call_tool("nothing", json!({})).await;
    assert!(nothing.contains("ended its reply to tools/call without an answer"), "{nothing}");
    assert!(begun.elapsed() < Duration::from_secs(10), "waited {:?}", begun.elapsed());
    assert!(server.is_alive());
    // At the end the server is told that the session is over.
    server.shut_down().await;
    assert_eq!(state.lock().unwrap().ended, ["session-1"]);
}

#[tokio::test]
async fn a_session_the_http_server_forgot_is_begun_again() {
    let (_dir, paths) = home();
    let (state, url) = endpoint().await;
    let config = config_with(json!({"remote": {"url": url, "timeout": 10}}));
    connect_mcp_servers(&paths, &config).await;
    let tools = mcp_tools(&paths, &config);
    let echo = find(&tools, "mcp_remote_echo");
    for (n, status) in [(2, 404), (3, 400)] {
        {
            let mut state = state.lock().unwrap();
            (state.session, state.unknown) = (None, status);
            state.calls.clear();
        }
        let out = tokio::join!(
            call(echo, json!({"text": "a"}), &paths),
            call(echo, json!({"text": "b"}), &paths),
            call(echo, json!({"text": "c"}), &paths)
        );
        for out in [out.0, out.1, out.2] {
            assert!(out["structured"]["echoed"]["text"].is_string(), "{out}");
        }
        let state = state.lock().unwrap();
        assert_eq!((state.begun, state.calls.len()), (n, 3), "one new session, and each call once");
    }
    stop_servers(&paths);
}
