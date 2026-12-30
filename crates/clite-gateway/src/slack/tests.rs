//! The adapter against a fake Slack (Web API and Socket Mode) on a local port. Tokens are made up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, State};
use axum::routing::{any, get};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::event::Button;

const APP: &str = "xapp-fake-test-token-not-real";
const BOT_TOKEN: &str = "xoxb-fake-test-token-not-real";
const BOT: &str = "UBOT";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Fake {
    base: Mutex<String>,
    /// (method, body); a body the fake answered with a ts carries it as `_ts`.
    calls: Mutex<Vec<(String, Value)>>,
    acks: Mutex<Vec<String>>,
    uploads: Mutex<Vec<Vec<u8>>>,
    events: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// The next connection goes silent after its hello, as over a network that went away.
    goes_silent: Mutex<bool>,
    rate_limit: Mutex<HashMap<String, u32>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    next: Mutex<u64>,
}

impl Fake {
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, v)| v.clone()).collect()
    }
    async fn wait_call(&self, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(found) = self.calls(method).into_iter().find(|c| matches(c)) {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no {method} matched; calls: {:?}",
                self.calls.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    fn push(&self, envelope: Value) {
        self.events.lock().unwrap().clone().expect("Socket Mode is connected").send(envelope).unwrap();
    }
    async fn wait_connected(&self) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.events.lock().unwrap().is_none() {
            assert!(tokio::time::Instant::now() < deadline, "the adapter never opened Socket Mode");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn web(
    State(fake): State<Arc<Fake>>,
    UrlPath(method): UrlPath<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Some(name) = method.strip_prefix("files/") {
        let authorized = headers.get("authorization").and_then(|v| v.to_str().ok())
            == Some(format!("Bearer {BOT_TOKEN}").as_str());
        return match (authorized, fake.files.lock().unwrap().get(name)) {
            (true, Some(data)) => data.clone().into_response(),
            (false, _) => ([("content-type", "text/html")], "<html>sign in</html>").into_response(),
            (true, None) => (axum::http::StatusCode::NOT_FOUND, "missing").into_response(),
        };
    }
    if method == "upload" {
        fake.uploads.lock().unwrap().push(body.to_vec());
        return "OK".into_response();
    }
    let token = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let mut parsed: Value =
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({"form": String::from_utf8_lossy(&body)}));
    let limited = {
        let mut limits = fake.rate_limit.lock().unwrap();
        match limits.get_mut(&method) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    };
    let expected = if method == "apps.connections.open" { APP } else { BOT_TOKEN };
    let reply = if limited {
        fake.calls.lock().unwrap().push((method, parsed));
        return (axum::http::StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")], "").into_response();
    } else if token != format!("Bearer {expected}") {
        json!({"ok": false, "error": "invalid_auth"})
    } else {
        match method.as_str() {
            "auth.test" => json!({"ok": true, "user_id": BOT}),
            "apps.connections.open" => {
                json!({"ok": true, "url": format!("ws://{}/socket", fake.base.lock().unwrap())})
            }
            "files.getUploadURLExternal" => json!({
                "ok": true, "file_id": "F1",
                "upload_url": format!("http://{}/api/upload", fake.base.lock().unwrap()),
            }),
            _ => {
                let ts = {
                    let mut next = fake.next.lock().unwrap();
                    *next += 1;
                    format!("1700000000.{:06}", *next)
                };
                if let Some(object) = parsed.as_object_mut() {
                    object.insert("_ts".into(), json!(ts));
                }
                json!({"ok": true, "ts": ts})
            }
        }
    };
    fake.calls.lock().unwrap().push((method, parsed));
    axum::Json(reply).into_response()
}

async fn socket(State(fake): State<Arc<Fake>>, upgrade: WebSocketUpgrade) -> axum::response::Response {
    upgrade.on_upgrade(move |socket| socket_session(fake, socket))
}

async fn socket_session(fake: Arc<Fake>, mut socket: WebSocket) {
    let hello = json!({"type": "hello", "num_connections": 1});
    socket.send(WsMessage::Text(hello.to_string().into())).await.unwrap();
    if std::mem::take(&mut *fake.goes_silent.lock().unwrap()) {
        std::future::pending::<()>().await;
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    *fake.events.lock().unwrap() = Some(tx);
    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => {
                    if socket.send(WsMessage::Text(event.to_string().into())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            frame = socket.recv() => match frame {
                Some(Ok(WsMessage::Text(text))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(text.as_str())
                        && let Some(id) = v.get("envelope_id").and_then(Value::as_str)
                    {
                        fake.acks.lock().unwrap().push(id.to_string());
                    }
                }
                Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

struct Server {
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    base: String,
}

async fn server() -> Server {
    let fake = Arc::new(Fake::default());
    let app = Router::new()
        .route("/socket", get(socket))
        .route("/api/{*method}", any(web))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    *fake.base.lock().unwrap() = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".env"), format!("{APP_TOKEN_ENV}={APP}\n{BOT_TOKEN_ENV}={BOT_TOKEN}\n"))
        .unwrap();
    Server { fake, _dir: dir, home, base }
}

impl Server {
    fn adapter(&self) -> Arc<SlackAdapter> {
        let section = json!({"base_url": format!("http://{}/api", self.base), "allowed_users": ["U42"]});
        SlackAdapter::new(&section, &Config::default(), &Paths::at(&self.home)).unwrap()
    }
}

fn im(ts: &str, text: &str) -> Value {
    json!({"type": "message", "channel": "D1", "channel_type": "im", "user": "U42", "text": text, "ts": ts})
}

fn events_api(id: &str, event: Value) -> Value {
    json!({"envelope_id": id, "type": "events_api", "payload": {"event_id": format!("Ev{id}"), "event": event}})
}

#[test]
fn markdown_becomes_mrkdwn_and_code_is_left_alone() {
    assert_eq!(
        to_mrkdwn("**bold** and [docs](https://example.org/a)"),
        "*bold* and <https://example.org/a|docs>"
    );
    assert_eq!(to_mrkdwn("## Plan"), "*Plan*");
    assert_eq!(to_mrkdwn("a < b & `x**y**`"), "a &lt; b &amp; `x**y**`");
    assert_eq!(to_mrkdwn("```\n**raw** <tag>\n```"), "```\n**raw** &lt;tag&gt;\n```");
    let keyboard = vec![
        vec![Button::callback("Approve once", "ap:k:once"), Button::callback("Deny", "ap:k:deny")],
        vec![Button::copy("Copy", "ls")],
    ];
    let blocks = blocks_json(&"x".repeat(3500), &keyboard);
    let blocks = blocks.as_array().unwrap();
    assert_eq!(blocks.len(), 3, "two sections for the text, one row of buttons, no copy row");
    assert_eq!(blocks[2]["elements"][1]["style"], "danger");
    assert_eq!(blocks[2]["elements"][0]["value"], "ap:k:once");
}

#[tokio::test]
async fn channel_messages_need_a_mention_and_count_once() {
    let s = server().await;
    let adapter = s.adapter();
    *adapter.bot_user_id.write().unwrap() = BOT.into();
    let direct = adapter.message_event(&im("1.1", "hi &lt;there&gt;")).unwrap();
    assert_eq!(direct.source.chat_type, ChatType::Dm);
    assert_eq!(direct.source.thread_id, None, "a direct message is not split into threads");
    assert_eq!(direct.text, "hi <there>");

    let plain = json!({"type": "message", "channel": "C1", "channel_type": "channel", "user": "U42", "text": "lunch?", "ts": "2.1"});
    assert!(adapter.message_event(&plain).is_none());

    let mention = json!({"type": "message", "channel": "C1", "channel_type": "channel", "user": "U42", "text": "<@UBOT> status", "ts": "3.1"});
    let event = adapter.message_event(&mention).unwrap();
    assert_eq!(event.text, "status");
    assert_eq!(event.source.thread_id.as_deref(), Some("3.1"), "the answer goes in a thread under it");
    let mut app_mention = mention.clone();
    app_mention["type"] = json!("app_mention");
    assert!(adapter.message_event(&app_mention).is_none(), "Slack's second copy of the mention");

    let mut from_bot = im("4.1", "beep");
    from_bot["bot_id"] = json!("B1");
    assert!(adapter.message_event(&from_bot).is_none());
    let mut edited = im("5.1", "x");
    edited["subtype"] = json!("message_changed");
    assert!(adapter.message_event(&edited).is_none());
}

#[tokio::test]
async fn rate_limits_are_waited_out_and_errors_never_carry_a_token() {
    let s = server().await;
    let adapter = s.adapter();
    s.fake.rate_limit.lock().unwrap().insert("chat.postMessage".into(), 2);
    let sent = adapter.send("D1", "hello", SendOptions::default()).await;
    assert!(sent.success, "{sent:?}");
    assert_eq!(s.fake.calls("chat.postMessage").len(), 3);

    std::fs::write(s.home.join(".env"), format!("{APP_TOKEN_ENV}={APP}\n{BOT_TOKEN_ENV}=xoxb-wrong-token\n"))
        .unwrap();
    let wrong = s.adapter();
    let failed = wrong.send("D1", "hello", SendOptions::default()).await;
    assert_eq!(failed.error.as_deref(), Some("Slack chat.postMessage failed: invalid_auth"));
    let broken = SlackAdapter::new(
        &json!({"base_url": format!("http://127.0.0.1:1/{BOT_TOKEN}")}),
        &Config::default(),
        &Paths::at(&s.home),
    )
    .unwrap();
    let failed = broken.send("D1", "hello", SendOptions::default()).await;
    assert!(!failed.error.unwrap_or_default().contains(BOT_TOKEN));
}

#[tokio::test]
async fn a_connection_that_went_silent_is_replaced() {
    let s = server().await;
    let mut adapter = s.adapter();
    Arc::get_mut(&mut adapter).unwrap().ping_every = Duration::from_millis(100);
    *s.fake.goes_silent.lock().unwrap() = true;
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    while s.fake.events.lock().unwrap().is_none() {
        assert!(tokio::time::Instant::now() < deadline, "it still listens to the dead connection");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The new one answers the pings, so it stays although nobody says anything.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(s.fake.calls("apps.connections.open").len(), 2);
    let sender = s.fake.events.lock().unwrap().clone().unwrap();
    sender.send(events_api("e1", im("1.1", "back again"))).unwrap();
    assert!(matches!(
        tokio::time::timeout(WAIT, rx.recv()).await,
        Ok(Some(Inbound::Message(event))) if event.text == "back again"
    ));
    adapter.disconnect().await;
}

#[tokio::test]
async fn files_go_up_in_three_steps_and_come_down_only_from_slack() {
    let s = server().await;
    let adapter = s.adapter();
    let file = s.home.join("report.txt");
    std::fs::write(&file, b"quarterly numbers").unwrap();
    let sent = adapter.send_file("C1", file.to_str().unwrap(), "here it is", Some("3.1")).await;
    assert!(sent.success, "{sent:?}");
    assert!(s.fake.calls("files.getUploadURLExternal")[0]["form"].as_str().unwrap().contains("length=17"));
    assert_eq!(s.fake.uploads.lock().unwrap()[0], b"quarterly numbers");
    let shared = &s.fake.calls("files.completeUploadExternal")[0];
    assert_eq!(shared["files"][0]["id"], "F1");
    assert_eq!(shared["thread_ts"], "3.1");
    assert_eq!(shared["initial_comment"], "here it is");

    s.fake.files.lock().unwrap().insert("photo.png".into(), vec![7u8; 64]);
    let link = format!("http://{}/api/files/photo.png", s.base);
    assert_eq!(adapter.fetch_attachment(&link, 100).await.unwrap().len(), 64);
    assert!(adapter.fetch_attachment(&link, 10).await.is_err(), "over the limit");
    assert!(adapter.fetch_attachment("https://example.org/photo.png", 100).await.is_err());
}

#[tokio::test]
async fn the_gateway_answers_over_socket_mode_and_takes_a_button_press() {
    let s = server().await;
    let work = s.home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        s.home.join("config.yaml"),
        format!(
            "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nterminal:\n  cwd: {}\n",
            work.display()
        ),
    )
    .unwrap();
    let paths = Paths::at(&s.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = crate::Runner::new(crate::RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(s.adapter() as Arc<dyn Platform>).await.unwrap();
    runner.start();
    s.fake.wait_connected().await;

    s.fake.push(events_api("e1", im("10.1", "hello from **slack**")));
    let answer = s
        .fake
        .wait_call("chat.postMessage", |c| c["text"].as_str().unwrap_or("").contains("hello from"))
        .await;
    assert_eq!(answer["channel"], "D1");
    assert!(answer.get("thread_ts").is_none());
    assert!(s.fake.acks.lock().unwrap().contains(&"e1".to_string()), "the envelope was acknowledged");

    s.fake.push(events_api("e2", im("11.1", r#"!terminal {"command":"rm -rf build"}"#)));
    let prompt = s.fake.wait_call("chat.postMessage", |c| c["blocks"].is_array()).await;
    let ts = prompt["_ts"].as_str().unwrap().to_string();
    let deny = prompt["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "actions")
        .flat_map(|b| b["elements"].as_array().unwrap().clone())
        .find(|e| e["value"].as_str().unwrap().ends_with(":deny"))
        .unwrap()["value"]
        .clone();
    let press = |user: &str, id: &str| {
        json!({"envelope_id": id, "type": "interactive", "payload": {
            "type": "block_actions", "user": {"id": user, "username": "kim"},
            "channel": {"id": "D1"}, "container": {"message_ts": ts, "channel_id": "D1"},
            "actions": [{"action_id": "clite_0_1", "value": deny}],
        }})
    };
    s.fake.push(press("U77", "e3"));
    let refused = s.fake.wait_call("chat.postEphemeral", |_| true).await;
    assert_eq!(refused["user"], "U77");
    assert!(refused["text"].as_str().unwrap().contains("not authorized"));

    s.fake.push(press("U42", "e4"));
    let closed = s
        .fake
        .wait_call("chat.update", |c| {
            c["ts"] == ts.as_str() && c["text"].as_str().unwrap_or("").contains("deny")
        })
        .await;
    assert!(closed["blocks"].as_array().unwrap().iter().all(|b| b["type"] != "actions"), "buttons removed");
    s.fake.wait_call("chat.postEphemeral", |c| c["user"] == "U42").await;
    runner.stop().await;
}

#[tokio::test]
async fn an_operator_approval_button_is_answered_through_slack() {
    use clite_core::messaging::MessageGateway;
    let s = server().await;
    std::fs::write(
        s.home.join("config.yaml"),
        "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nautonomy:\n  escalate_to: slack:D1\n",
    )
    .unwrap();
    let paths = Paths::at(&s.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner =
        crate::Runner::new(crate::RunnerOptions { paths: paths.clone(), factory: Arc::new(factory) });
    runner.add_platform(s.adapter() as Arc<dyn Platform>).await.unwrap();
    runner.start();
    s.fake.wait_connected().await;
    let home = clite_cron::Autonomy::for_home(&paths, &Config::default());
    let entry = home
        .broker
        .request("t1", "clean", "run: rm -rf build", "it deletes files", clite_cron::now())
        .unwrap();
    let request = entry["id"].as_str().unwrap().to_string();
    let buttons = clite_cron::operator::approval_buttons(&request);
    runner
        .deliver_job_with_buttons("slack:D1", None, "needs approval", "Approval needed", &buttons)
        .await
        .unwrap();
    let posted = s.fake.wait_call("chat.postMessage", |c| c["blocks"].is_array()).await;
    let ts = posted["_ts"].as_str().unwrap().to_string();
    let allow = format!("op:{request}:yes");
    let press = |user: &str, id: &str| {
        json!({"envelope_id": id, "type": "interactive", "payload": {
            "type": "block_actions", "user": {"id": user, "username": "kim"},
            "channel": {"id": "D1"}, "container": {"message_ts": ts, "channel_id": "D1"},
            "actions": [{"action_id": "clite_0_0", "value": allow}],
        }})
    };
    s.fake.push(press("U77", "e8"));
    let refused = s.fake.wait_call("chat.postEphemeral", |c| c["user"] == "U77").await;
    assert_eq!(refused["text"], "You are not the operator of this agent.");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "pending");

    s.fake.push(press("U42", "e9"));
    let closed = s
        .fake
        .wait_call("chat.update", |c| {
            c["ts"] == ts.as_str() && c["text"].as_str().unwrap_or("").contains("Allowed")
        })
        .await;
    assert!(closed["blocks"].as_array().is_none_or(|b| b.iter().all(|b| b["type"] != "actions")), "{closed}");
    let told = s.fake.wait_call("chat.postEphemeral", |c| c["user"] == "U42").await;
    assert_eq!(told["text"], "Allowed.");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "approved");
    runner.stop().await;
}
