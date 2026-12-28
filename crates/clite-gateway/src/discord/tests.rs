//! The adapter against a fake Discord (REST and Gateway) on a local port. The token is made up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, State};
use axum::http::Method;
use axum::routing::{any, get};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::event::Button;

const TOKEN: &str = "fake-discord-test-token-not-real";
const BOT: &str = "999";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Fake {
    /// (method, path, body); a body the fake answered with an id carries it as `_id`.
    calls: Mutex<Vec<(String, String, Value)>>,
    raw: Mutex<Vec<(String, Vec<u8>)>>,
    frames: Mutex<Vec<Value>>,
    events: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// The address READY names to resume at.
    resume_url: Mutex<Option<String>>,
    /// How long a call to this path is held.
    slow: Mutex<HashMap<String, Duration>>,
    rate_limit: Mutex<HashMap<String, u32>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    next_id: Mutex<u64>,
}

impl Fake {
    fn calls(&self, method: &str, path: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p.starts_with(path))
            .map(|(_, _, v)| v.clone())
            .collect()
    }
    async fn wait_call(&self, method: &str, path: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(found) = self.calls(method, path).into_iter().find(|c| matches(c)) {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no {method} {path} matched; calls: {:?}",
                self.calls.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    fn push(&self, kind: &str, data: Value) {
        let sender = self.events.lock().unwrap().clone().expect("the adapter is connected to the gateway");
        sender.send(json!({"op": 0, "t": kind, "s": 2, "d": data})).unwrap();
    }
    async fn wait_connected(&self) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.events.lock().unwrap().is_none() {
            assert!(tokio::time::Instant::now() < deadline, "the adapter never opened the gateway");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn rest(
    State(fake): State<Arc<Fake>>,
    method: Method,
    UrlPath(path): UrlPath<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = format!("/{path}");
    let held = fake.slow.lock().unwrap().get(&path).copied();
    if let Some(held) = held {
        tokio::time::sleep(held).await;
    }
    if let Some(name) = path.strip_prefix("/files/") {
        return match fake.files.lock().unwrap().get(name) {
            Some(data) => data.clone().into_response(),
            None => (axum::http::StatusCode::NOT_FOUND, "missing").into_response(),
        };
    }
    let authorized =
        headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(format!("Bot {TOKEN}").as_str());
    let is_multipart = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.starts_with("multipart/"));
    let mut parsed: Value = if is_multipart {
        fake.raw.lock().unwrap().push((path.clone(), body.to_vec()));
        json!({"multipart": true})
    } else {
        serde_json::from_slice(&body).unwrap_or(json!({}))
    };
    let limited = {
        let mut limits = fake.rate_limit.lock().unwrap();
        match limits.get_mut(&path) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    };
    let response = if !authorized && !path.starts_with("/webhooks/") {
        (axum::http::StatusCode::UNAUTHORIZED, axum::Json(json!({"message": "401: Unauthorized"})))
            .into_response()
    } else if limited {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            axum::Json(json!({"message": "You are being rate limited.", "retry_after": 0.05})),
        )
            .into_response()
    } else if path == "/users/@me" {
        axum::Json(json!({"id": BOT, "username": "clite"})).into_response()
    } else {
        let id = {
            let mut next = fake.next_id.lock().unwrap();
            *next += 1;
            format!("m{next}")
        };
        if let Some(object) = parsed.as_object_mut() {
            object.insert("_id".into(), json!(id));
        }
        axum::Json(json!({"id": id})).into_response()
    };
    fake.calls.lock().unwrap().push((method.to_string(), path, parsed));
    response
}

async fn gateway(State(fake): State<Arc<Fake>>, upgrade: WebSocketUpgrade) -> axum::response::Response {
    upgrade.on_upgrade(move |socket| gateway_session(fake, socket))
}

async fn gateway_session(fake: Arc<Fake>, mut socket: WebSocket) {
    let hello = json!({"op": 10, "d": {"heartbeat_interval": 45000}});
    socket.send(WsMessage::Text(hello.to_string().into())).await.unwrap();
    let Some(Ok(WsMessage::Text(first))) = socket.recv().await else { return };
    let first: Value = serde_json::from_str(first.as_str()).unwrap();
    fake.frames.lock().unwrap().push(first);
    let resume_url = fake.resume_url.lock().unwrap().clone();
    let ready = json!({"op": 0, "t": "READY", "s": 1, "d": {
        "session_id": "s1", "resume_gateway_url": resume_url, "user": {"id": BOT},
    }});
    socket.send(WsMessage::Text(ready.to_string().into())).await.unwrap();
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
                    if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                        fake.frames.lock().unwrap().push(v);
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
        .route("/gateway", get(gateway))
        .route("/api/{*path}", any(rest))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".env"), format!("{TOKEN_ENV}={TOKEN}\n")).unwrap();
    Server { fake, _dir: dir, home, base }
}

impl Server {
    fn adapter(&self) -> Arc<DiscordAdapter> {
        let section = json!({
            "base_url": format!("http://{}/api", self.base),
            "gateway_url": format!("ws://{}/gateway", self.base),
            "allowed_users": ["42"],
        });
        DiscordAdapter::new(&section, &Config::default(), &Paths::at(&self.home)).unwrap()
    }
}

fn dm(id: &str, user: &str, text: &str) -> Value {
    json!({"id": id, "channel_id": "c1", "content": text, "author": {"id": user, "username": "kim"}})
}

#[test]
fn buttons_become_components_and_copy_buttons_drop() {
    let keyboard = vec![
        vec![Button::callback("Approve once", "ap:k:once"), Button::callback("Deny", "ap:k:deny")],
        vec![Button::copy("Copy", "ls -la")],
        vec![Button::callback("x".repeat(120), "y".repeat(101))],
    ];
    let components = components_json(&keyboard);
    let rows = components.as_array().unwrap();
    assert_eq!(rows.len(), 1, "the copy row and the over-long id are left out");
    assert_eq!(rows[0]["components"][0]["custom_id"], "ap:k:once");
    assert_eq!(rows[0]["components"][1]["style"], 4, "deny is red");
    assert!(fatal_close(4014).unwrap().contains("Message Content"));
    assert!(fatal_close(4000).is_none());
    assert_eq!(INTENTS, 37377, "direct messages are in the intents");
}

#[tokio::test]
async fn server_messages_count_only_when_they_address_the_bot() {
    let s = server().await;
    let adapter = s.adapter();
    *adapter.bot_id.write().unwrap() = BOT.into();
    let event = adapter.message_event(&dm("1", "42", "hi")).unwrap();
    assert_eq!(event.source.chat_type, ChatType::Dm);
    assert_eq!(event.text, "hi");

    let mut plain = dm("2", "42", "chatting with friends");
    plain["guild_id"] = json!("g1");
    assert!(adapter.message_event(&plain).is_none());

    let mut mention = dm("3", "42", "<@!999> what time is it");
    mention["guild_id"] = json!("g1");
    let event = adapter.message_event(&mention).unwrap();
    assert_eq!(event.text, "what time is it");
    assert_eq!(event.source.chat_type, ChatType::Group);

    let mut reply = dm("4", "42", "and tomorrow?");
    reply["guild_id"] = json!("g1");
    reply["referenced_message"] = json!({"author": {"id": BOT}});
    assert!(adapter.message_event(&reply).is_some());

    let mut from_bot = dm("5", "77", "beep");
    from_bot["author"]["bot"] = json!(true);
    assert!(adapter.message_event(&from_bot).is_none());

    let mut with_file = dm("6", "42", "look");
    with_file["attachments"] = json!([{
        "url": "https://cdn.discordapp.com/a/b.png", "filename": "b.png", "content_type": "image/png", "size": 10
    }]);
    let event = adapter.message_event(&with_file).unwrap();
    assert_eq!(event.attachments[0].kind, "image");
}

#[tokio::test]
async fn rate_limits_are_waited_out_and_errors_never_carry_the_token() {
    let s = server().await;
    let adapter = s.adapter();
    s.fake.rate_limit.lock().unwrap().insert("/channels/c1/messages".into(), 2);
    let sent = adapter.send("c1", "hello", SendOptions::default()).await;
    assert!(sent.success, "{sent:?}");
    assert_eq!(s.fake.calls("POST", "/channels/c1/messages").len(), 3);

    let broken = DiscordAdapter::new(
        &json!({"base_url": format!("http://127.0.0.1:1/{TOKEN}")}),
        &Config::default(),
        &Paths::at(&s.home),
    )
    .unwrap();
    let failed = broken.send("c1", "hello", SendOptions::default()).await;
    assert!(!failed.success);
    assert_eq!(failed.retry_after, Some(crate::http::UNREACHABLE_WAIT), "it never got there");
    assert!(!failed.error.unwrap_or_default().contains(TOKEN));
}

#[tokio::test]
async fn a_slow_acknowledgement_holds_up_nothing() {
    let s = server().await;
    let adapter = s.adapter();
    let ack = "/interactions/i1/tok/callback";
    s.fake.slow.lock().unwrap().insert(ack.into(), Duration::from_secs(1));
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();
    s.fake.wait_connected().await;
    s.fake.push(
        "INTERACTION_CREATE",
        json!({"type": 3, "id": "i1", "token": "tok", "channel_id": "c1", "user": {"id": "42"},
               "data": {"custom_id": "ap:k:once"}, "message": {"id": "m9"}}),
    );
    s.fake.push("MESSAGE_CREATE", dm("7", "42", "meanwhile"));
    match tokio::time::timeout(WAIT, rx.recv()).await {
        Ok(Some(Inbound::Message(event))) => assert_eq!(event.text, "meanwhile"),
        other => panic!("the message waited for the button: {other:?}"),
    }
    assert!(matches!(tokio::time::timeout(WAIT, rx.recv()).await, Ok(Some(Inbound::Callback(_)))));
    assert_eq!(s.fake.calls("POST", ack).len(), 1, "acknowledged before it is handled");
    adapter.disconnect().await;
}

#[tokio::test]
async fn a_dead_resume_address_is_given_up_but_not_the_session() {
    let s = server().await;
    let adapter = s.adapter();
    *s.fake.resume_url.lock().unwrap() = Some("ws://127.0.0.1:9".into());
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();
    s.fake.wait_connected().await;
    // The connection drops, and nobody is at the address to resume at.
    *s.fake.events.lock().unwrap() = None;
    s.fake.wait_connected().await;
    s.fake.push("MESSAGE_CREATE", dm("8", "42", "back again"));
    assert!(matches!(
        tokio::time::timeout(WAIT, rx.recv()).await,
        Ok(Some(Inbound::Message(event))) if event.text == "back again"
    ));
    let opened: Vec<_> = s.fake.frames.lock().unwrap().iter().map(|f| f["op"].as_u64()).collect();
    assert_eq!(opened, [Some(2), Some(6)], "it went on with the session it had");
    adapter.disconnect().await;
}

#[tokio::test]
async fn long_answers_split_and_mentions_stay_silent() {
    let s = server().await;
    let adapter = s.adapter();
    let text = "word ".repeat(900);
    let options = SendOptions {
        reply_to: Some("m0".into()),
        buttons: Some(vec![vec![Button::callback("Deny", "ap:k:deny")]]),
        ..SendOptions::default()
    };
    assert!(adapter.send("c1", &text, options).await.success);
    let posts = s.fake.calls("POST", "/channels/c1/messages");
    assert_eq!(posts.len(), 3);
    assert!(posts.iter().all(|p| p["content"].as_str().unwrap().chars().count() <= MAX_MESSAGE_LENGTH));
    assert_eq!(posts[0]["message_reference"]["message_id"], "m0");
    assert!(posts[1].get("message_reference").is_none());
    assert!(posts[0].get("components").is_none() && posts[2]["components"].is_array());
    assert_eq!(posts[0]["allowed_mentions"], json!({"parse": []}));
}

#[tokio::test]
async fn files_go_up_as_multipart_and_come_down_only_from_discord() {
    let s = server().await;
    let adapter = s.adapter();
    let file = s.home.join("report.txt");
    std::fs::write(&file, b"quarterly numbers").unwrap();
    let sent = adapter.send_file("c1", file.to_str().unwrap(), "here it is", None).await;
    assert!(sent.success, "{sent:?}");
    let raw = s.fake.raw.lock().unwrap()[0].1.clone();
    let raw = String::from_utf8_lossy(&raw);
    assert!(raw.contains("name=\"files[0]\"; filename=\"report.txt\"") && raw.contains("quarterly numbers"));
    assert!(raw.contains("\"content\":\"here it is\""));

    s.fake.files.lock().unwrap().insert("photo.png".into(), vec![7u8; 64]);
    let link = format!("http://{}/api/files/photo.png", s.base);
    assert_eq!(adapter.fetch_attachment(&link, 100).await.unwrap().len(), 64);
    assert!(adapter.fetch_attachment(&link, 10).await.is_err(), "over the limit");
    assert!(adapter.fetch_attachment("https://example.org/photo.png", 100).await.is_err());
}

#[tokio::test]
async fn the_gateway_answers_and_takes_a_button_press() {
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
    let identify = s.fake.frames.lock().unwrap()[0].clone();
    assert_eq!(identify["op"], 2);
    assert_eq!(identify["d"]["intents"], INTENTS);
    assert_eq!(identify["d"]["token"], TOKEN);

    s.fake.push("MESSAGE_CREATE", dm("m100", "42", "hello from discord"));
    let answer = s
        .fake
        .wait_call("POST", "/channels/c1/messages", |c| {
            c["content"].as_str().unwrap_or("").contains("hello from discord")
        })
        .await;
    assert_eq!(answer["message_reference"]["message_id"], "m100");
    assert!(!s.fake.calls("POST", "/channels/c1/typing").is_empty());

    s.fake.push("MESSAGE_CREATE", dm("m101", "42", r#"!terminal {"command":"rm -rf build"}"#));
    let prompt = s.fake.wait_call("POST", "/channels/c1/messages", |c| c["components"].is_array()).await;
    let prompt_id = prompt["_id"].as_str().unwrap().to_string();
    let deny = prompt["components"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .chain(prompt["components"][1]["components"].as_array().into_iter().flatten())
        .find(|b| b["custom_id"].as_str().unwrap().ends_with(":deny"))
        .unwrap()["custom_id"]
        .clone();

    // A press by someone else is turned away.
    s.fake.push(
        "INTERACTION_CREATE",
        json!({
            "id": "i0", "token": "otoken", "type": 3, "application_id": "app1",
            "channel_id": "c1", "user": {"id": "77", "username": "eve"},
            "message": {"id": prompt_id}, "data": {"custom_id": deny},
        }),
    );
    let refused = s.fake.wait_call("POST", "/webhooks/app1/otoken", |_| true).await;
    assert!(refused["content"].as_str().unwrap().contains("not authorized"));

    s.fake.push(
        "INTERACTION_CREATE",
        json!({
            "id": "i1", "token": "itoken", "type": 3, "application_id": "app1",
            "channel_id": "c1", "user": {"id": "42", "username": "kim"},
            "message": {"id": prompt_id}, "data": {"custom_id": deny},
        }),
    );
    let ack = s.fake.wait_call("POST", "/interactions/i1/itoken/callback", |_| true).await;
    assert_eq!(ack["type"], 6);
    let closed = s
        .fake
        .wait_call("PATCH", &format!("/channels/c1/messages/{prompt_id}"), |c| {
            c["content"].as_str().unwrap_or("").contains("deny")
        })
        .await;
    assert_eq!(closed["components"], json!([]));
    let told = s.fake.wait_call("POST", "/webhooks/app1/itoken", |_| true).await;
    assert_eq!(told["flags"], 64);
    runner.stop().await;
}

#[tokio::test]
async fn an_operator_proposal_button_is_answered_through_discord() {
    use clite_core::messaging::MessageGateway;
    let s = server().await;
    std::fs::write(
        s.home.join("config.yaml"),
        "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nautonomy:\n  escalate_to: discord:c1\n",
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
    let new = clite_cron::tasks::NewTask {
        title: "Tidy the downloads folder".into(),
        proposed: true,
        ..clite_cron::tasks::NewTask::new("Tidy it.")
    };
    let task = home.queue.add(new, clite_cron::now()).unwrap().unwrap();
    let id = clite_cron::tasks::id(&task).to_string();
    let buttons = clite_cron::operator::proposal_buttons(&id);
    runner.deliver_job_with_buttons("discord:c1", None, "C-lite", "A suggestion", &buttons).await.unwrap();
    let posted = s.fake.wait_call("POST", "/channels/c1/messages", |c| c["components"].is_array()).await;
    let message_id = posted["_id"].as_str().unwrap().to_string();
    let reject = posted["components"][0]["components"][1]["custom_id"].clone();
    assert_eq!(reject, json!(format!("pp:{id}:no")));

    let press = |interaction: &str, user: &str| {
        json!({
            "id": interaction, "token": format!("{interaction}token"), "type": 3, "application_id": "app1",
            "channel_id": "c1", "user": {"id": user, "username": "someone"},
            "message": {"id": message_id}, "data": {"custom_id": reject},
        })
    };
    s.fake.push("INTERACTION_CREATE", press("i5", "77"));
    let refused = s.fake.wait_call("POST", "/webhooks/app1/i5token", |_| true).await;
    assert_eq!(refused["content"], "You are not the operator of this agent.");
    assert_eq!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "proposed");

    s.fake.push("INTERACTION_CREATE", press("i6", "42"));
    let told = s.fake.wait_call("POST", "/webhooks/app1/i6token", |_| true).await;
    assert_eq!(told["content"], "Rejected.");
    let closed = s
        .fake
        .wait_call("PATCH", &format!("/channels/c1/messages/{message_id}"), |c| {
            c["content"].as_str().unwrap_or("").contains("Rejected by")
        })
        .await;
    assert_eq!(closed["components"], json!([]));
    assert_ne!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "proposed");
    runner.stop().await;
}
