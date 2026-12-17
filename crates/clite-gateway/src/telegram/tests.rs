//! The adapter against a fake Bot API on a local port. The token is made up.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;

const TOKEN: &str = "123456:fake-test-token-not-real";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
    raw: Mutex<Vec<(String, Vec<u8>)>>,
    updates: Mutex<VecDeque<Value>>,
    replies: Mutex<HashMap<String, VecDeque<Value>>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
}

impl Fake {
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, v)| v.clone()).collect()
    }
    fn queue_reply(&self, method: &str, reply: Value) {
        self.replies.lock().unwrap().entry(method.into()).or_default().push_back(reply);
    }
    async fn wait_call(&self, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(found) = self.calls(method).into_iter().find(|c| matches(c)) {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no {method} call matched; calls: {:?}",
                self.calls.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn handle(
    State(fake): State<Arc<Fake>>,
    UrlPath(path): UrlPath<String>,
    body: Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Some(file) = path.strip_prefix(&format!("file/bot{TOKEN}/")) {
        return match fake.files.lock().unwrap().get(file) {
            Some(data) => data.clone().into_response(),
            None => (axum::http::StatusCode::NOT_FOUND, "missing").into_response(),
        };
    }
    let Some(method) = path.strip_prefix(&format!("bot{TOKEN}/")).map(str::to_string) else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
        )
            .into_response();
    };
    let payload = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push((method.clone(), payload.clone()));
    fake.raw.lock().unwrap().push((method.clone(), body.to_vec()));
    if let Some(reply) = fake.replies.lock().unwrap().get_mut(&method).and_then(VecDeque::pop_front) {
        let status = reply.get("error_code").and_then(Value::as_u64).unwrap_or(200) as u16;
        return (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(reply)).into_response();
    }
    let result = match method.as_str() {
        "getMe" => json!({"id": 777, "is_bot": true, "username": "clite_test_bot"}),
        "getUpdates" => {
            let batch: Vec<Value> = fake.updates.lock().unwrap().drain(..).collect();
            if batch.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Value::Array(batch)
        }
        "sendMessage" | "sendDocument" => {
            let count = fake
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "sendMessage" || m == "sendDocument")
                .count();
            json!({"message_id": 1000 + count})
        }
        "getFile" => {
            json!({"file_id": payload["file_id"], "file_path": format!("docs/{}", payload["file_id"].as_str().unwrap_or(""))})
        }
        _ => json!(true),
    };
    axum::Json(json!({"ok": true, "result": result})).into_response()
}

struct Bot {
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    base_url: String,
}

async fn bot(env: &str) -> Bot {
    let fake = Arc::new(Fake::default());
    let app = Router::new().route("/{*path}", any(handle)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".env"), format!("{TOKEN_ENV}={TOKEN}\n{env}")).unwrap();
    Bot { fake, _dir: dir, home, base_url }
}

impl Bot {
    fn adapter(&self, extra: Value) -> Arc<TelegramAdapter> {
        let mut section = json!({"base_url": self.base_url, "allowed_users": [42]});
        if let (Some(target), Some(extra)) = (section.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        TelegramAdapter::new(&section, &Config::default(), &Paths::at(&self.home)).unwrap()
    }
}

fn dm(update_id: i64, user: i64, text: &str) -> Value {
    json!({"update_id": update_id, "message": {
        "message_id": update_id * 10,
        "chat": {"id": user, "type": "private"},
        "from": {"id": user, "first_name": "Ana", "is_bot": false},
        "text": text,
    }})
}

fn group(text: &str, reply_to_bot: bool) -> Value {
    let mut message = json!({
        "message_id": 5,
        "chat": {"id": -100, "type": "supergroup", "title": "Ops"},
        "from": {"id": 42, "username": "ana"},
        "text": text,
        "message_thread_id": 9,
    });
    if reply_to_bot {
        message["reply_to_message"] = json!({"from": {"username": "clite_test_bot"}});
    }
    json!({"update_id": 1, "message": message})
}

#[test]
fn flood_and_conflict_rules() {
    assert_eq!(flood_retry_after(&json!({"error_code": 429, "parameters": {"retry_after": 3}})), Some(3.0));
    assert_eq!(
        flood_retry_after(&json!({"error_code": 429, "description": "Too Many Requests: retry after 7"})),
        Some(7.0)
    );
    assert_eq!(flood_retry_after(&json!({"error_code": 429})), Some(DEFAULT_RETRY_AFTER_SECONDS));
    assert_eq!(flood_retry_after(&json!({"error_code": 400, "description": "Bad Request"})), None);
    assert!(is_conflict(&json!({"error_code": 409})));
    assert!(is_conflict(&json!({"description": "Conflict: terminated by other getUpdates request"})));
    assert_eq!(conflict_backoff(0), 15.0);
    assert_eq!(conflict_backoff(3), 35.0);
}

#[test]
fn keyboards_and_menu() {
    let keyboard = vec![vec![
        crate::event::Button::callback("x".repeat(80), "ap:k:once"),
        crate::event::Button::copy("Copy code", "ls"),
    ]];
    let json = keyboard_json(&keyboard);
    assert_eq!(json[0][0]["text"].as_str().unwrap().len(), MAX_BUTTON_LABEL_BYTES);
    assert_eq!(json[0][0]["callback_data"], "ap:k:once");
    assert_eq!(json[0][1]["copy_text"]["text"], "ls");
    let menu = command_menu();
    assert!(menu.len() <= MAX_BOT_COMMANDS);
    assert!(menu.iter().any(|c| c["command"] == "approve"));
    assert!(menu.iter().all(|c| c["command"] != "quit"));
}

#[tokio::test]
async fn group_messages_count_only_when_they_address_the_bot() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    *adapter.bot_username.write().unwrap() = "clite_test_bot".into();
    assert!(adapter.to_event(&group("just chatting", false)).is_none());
    let mention = adapter.to_event(&group("@clite_test_bot status please", false)).unwrap();
    assert_eq!(mention.text, "status please");
    assert_eq!(mention.source.chat_type, ChatType::Group);
    assert_eq!(mention.source.thread_id.as_deref(), Some("9"));
    assert_eq!(adapter.to_event(&group("thanks", true)).unwrap().text, "thanks");
    assert!(adapter.to_event(&group("/new@other_bot", false)).is_none());
    assert_eq!(adapter.to_event(&group("/new@clite_test_bot now", false)).unwrap().text, "/new now");
    let from_bot = json!({"update_id": 2, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 1, "is_bot": true}, "text": "hi"}});
    assert!(adapter.to_event(&from_bot).is_none());
    let photo = json!({"update_id": 3, "message": {"message_id": 1, "chat": {"id": 1, "type": "private"}, "from": {"id": 1},
        "caption": "look", "photo": [{"file_id": "small", "file_size": 10}, {"file_id": "big", "file_size": 900}]}});
    let event = adapter.to_event(&photo).unwrap();
    assert_eq!(event.text, "look");
    assert_eq!(event.attachments[0].file_id, "big");
    assert_eq!(event.attachments[0].kind, "image");
}

#[tokio::test]
async fn a_redelivered_update_is_not_answered_twice() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.inbox.lock().unwrap() = Some(tx);
    assert!(adapter.handle_update(&dm(5, 42, "once")).await);
    assert!(!adapter.handle_update(&dm(5, 42, "once")).await);
    assert!(matches!(rx.try_recv(), Ok(Inbound::Message(_))));
    assert!(rx.try_recv().is_err());
    assert_eq!(adapter.offset.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn flood_control_is_waited_out_and_markdown_falls_back_to_plain() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    b.fake.queue_reply("sendMessage", json!({"ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": {"retry_after": 0.2}}));
    let sent = adapter.send("42", "Hello.", SendOptions::default()).await;
    assert!(sent.success, "{sent:?}");
    let calls = b.fake.calls("sendMessage");
    assert_eq!(calls.len(), 2, "the same call is repeated once");
    assert_eq!(calls[1]["text"], "Hello\\.");
    assert_eq!(calls[1]["parse_mode"], "MarkdownV2");

    b.fake.queue_reply("sendMessage", json!({"ok": false, "error_code": 400, "description": "Bad Request: can't parse entities: character '_' is reserved"}));
    assert!(adapter.send("42", "odd *text", SendOptions::default()).await.success);
    let last = b.fake.calls("sendMessage").pop().unwrap();
    assert_eq!(last["text"], "odd *text");
    assert!(last.get("parse_mode").is_none());

    b.fake.queue_reply(
        "sendMessage",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 60}}),
    );
    let refused = adapter.send("42", "later", SendOptions::default()).await;
    assert!(!refused.success);
    assert!(refused.error.unwrap().contains("rate limited"));
}

#[tokio::test]
async fn errors_never_carry_the_token() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    b.fake.queue_reply(
        "sendMessage",
        json!({"ok": false, "error_code": 400, "description": format!("chat not found for bot{TOKEN}")}),
    );
    let failed = adapter.send("1", "x", SendOptions::default()).await;
    assert!(!failed.error.unwrap().contains("fake-test-token"));
    let dead = TelegramAdapter::new(
        &json!({"base_url": "http://127.0.0.1:9"}),
        &Config::default(),
        &Paths::at(&b.home),
    )
    .unwrap();
    let error = dead.send("1", "x", SendOptions::default()).await.error.unwrap();
    assert!(!error.contains("fake-test-token"), "{error}");
}

#[tokio::test]
async fn files_go_up_as_multipart_and_come_down_within_the_limit() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let file = b.home.join("report.txt");
    std::fs::write(&file, "quarterly numbers").unwrap();
    let sent = adapter.send_file("42", &file.display().to_string(), "the report", Some("3")).await;
    assert!(sent.success, "{sent:?}");
    let raw = b.fake.raw.lock().unwrap().iter().find(|(m, _)| m == "sendDocument").unwrap().1.clone();
    let body = String::from_utf8_lossy(&raw);
    assert!(
        body.contains("filename=\"report.txt\"")
            && body.contains("quarterly numbers")
            && body.contains("the report")
    );

    b.fake.files.lock().unwrap().insert("docs/doc1".into(), b"hello file".to_vec());
    assert_eq!(adapter.fetch_attachment("doc1", 100).await.unwrap(), b"hello file");
    assert!(adapter.fetch_attachment("doc1", 4).await.unwrap_err().to_string().contains("byte limit"));
    assert!(adapter.fetch_attachment("", 4).await.is_err());
}

#[tokio::test]
async fn a_webhook_needs_its_secret() {
    let b = bot("").await;
    let adapter = b.adapter(json!({"webhook": {"url": "https://bot.example/api/webhooks/telegram"}}));
    let (tx, _rx) = mpsc::unbounded_channel();
    let error = adapter.clone().connect(tx).await.unwrap_err().to_string();
    assert!(error.contains("GHSA-3vpc-7q5r-276h"), "{error}");
    assert!(b.fake.calls("setWebhook").is_empty());
}

#[tokio::test]
async fn webhook_updates_are_checked_then_delivered() {
    let b = bot("CLITE_TELEGRAM_WEBHOOK_SECRET=hook-secret-for-tests\n").await;
    let adapter = b.adapter(json!({"webhook": {"url": "https://bot.example/api/webhooks/telegram"}}));
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();
    let registered = b.fake.calls("setWebhook").pop().unwrap();
    assert_eq!(registered["secret_token"], "hook-secret-for-tests");
    assert!(b.fake.calls("getUpdates").is_empty(), "no long poll in webhook mode");

    let body = serde_json::to_vec(&dm(1, 42, "pushed")).unwrap();
    assert_eq!(adapter.handle_webhook(&body, Some("wrong")).await, (403, false));
    assert_eq!(adapter.handle_webhook(&body, None).await, (403, false));
    assert_eq!(adapter.handle_webhook(b"{not json", Some("hook-secret-for-tests")).await, (400, false));
    assert_eq!(adapter.handle_webhook(&body, Some("hook-secret-for-tests")).await, (200, true));
    match rx.try_recv() {
        Ok(Inbound::Message(event)) => assert_eq!(event.text, "pushed"),
        other => panic!("expected the message, got {other:?}"),
    }
    adapter.disconnect().await;
    assert_eq!(b.fake.calls("deleteWebhook").len(), 1);
}

#[tokio::test]
async fn the_gateway_answers_over_long_polling() {
    let b = bot("").await;
    std::fs::write(
        b.home.join("config.yaml"),
        "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n",
    )
    .unwrap();
    let paths = Paths::at(&b.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = crate::Runner::new(crate::RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(b.adapter(json!({})) as Arc<dyn Platform>).await.unwrap();
    runner.start();
    assert_eq!(b.fake.calls("getMe").len(), 1);
    assert!(b.fake.calls("setMyCommands")[0]["commands"].as_array().unwrap().len() > 10);

    b.fake.updates.lock().unwrap().push_back(dm(1, 42, "hello from telegram"));
    let answer = b
        .fake
        .wait_call("sendMessage", |c| c["text"].as_str().unwrap_or("").contains("hello from telegram"))
        .await;
    assert_eq!(answer["chat_id"], 42);
    assert_eq!(answer["reply_parameters"]["message_id"], 10);
    assert!(!b.fake.calls("sendChatAction").is_empty());
    let polled = b.fake.calls("getUpdates");
    assert!(polled.iter().any(|p| p["offset"] == 2), "the offset moves past the handled update");

    b.fake.updates.lock().unwrap().push_back(dm(2, 99, "who am i"));
    let pairing = b.fake.wait_call("sendMessage", |c| c["chat_id"] == 99).await;
    assert!(pairing["text"].as_str().unwrap().contains("pair approve telegram"));
    runner.stop().await;
    assert!(receipts::receipt_path(&b.home, "777").exists());
}

#[tokio::test]
async fn spoken_files_go_as_voice_or_audio_and_others_are_refused() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let ogg = b.home.join("reply.ogg");
    std::fs::write(&ogg, crate::voice::tests::tiny_opus(3.0)).unwrap();
    let sent = adapter.send_voice("42", &ogg.display().to_string(), Some("5")).await;
    assert!(sent.success, "{sent:?}");
    let raw = b.fake.raw.lock().unwrap().iter().find(|(m, _)| m == "sendVoice").unwrap().1.clone();
    let body = String::from_utf8_lossy(&raw);
    assert!(body.contains("name=\"voice\"; filename=\"voice.ogg\""), "{body}");
    assert!(body.contains("name=\"duration\"\r\n\r\n3\r\n") && body.contains("name=\"message_thread_id\""));

    // Not Ogg: ffmpeg (when present) cannot make sense of these bytes, so it goes as audio.
    let mp3 = b.home.join("reply.mp3");
    std::fs::write(&mp3, b"ID3 not really audio").unwrap();
    assert!(adapter.send_voice("42", &mp3.display().to_string(), None).await.success);
    assert!(b.fake.calls("sendAudio").len() == 1);

    let text = b.home.join("notes.txt");
    std::fs::write(&text, "words").unwrap();
    let refused = adapter.send_voice("42", &text.display().to_string(), None).await;
    assert!(refused.error.unwrap().contains("cannot play .txt"));
    assert!(!adapter.send_voice("42", "/nonexistent/x.ogg", None).await.success);
    // No temporary transcode is left behind.
    let left: Vec<_> = std::fs::read_dir(&b.home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".voice-"))
        .collect();
    assert!(left.is_empty());
}
