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
    assert!(adapter.handle_update(&dm(5, 42, "once")).await, "there is nothing more to do with it");
    assert!(matches!(rx.try_recv(), Ok(Inbound::Message(_))));
    assert!(rx.try_recv().is_err());
    assert_eq!(adapter.offset.load(Ordering::SeqCst), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_copies_of_an_update_at_once_are_one_message() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.inbox.lock().unwrap() = Some(tx);
    for id in 1..=200 {
        let copies = [0, 1, 2, 3].map(|_| {
            let adapter = adapter.clone();
            tokio::spawn(async move { adapter.handle_update(&dm(id, 42, "pushed twice")).await })
        });
        for copy in copies {
            assert!(copy.await.unwrap());
        }
    }
    let mut seen = 0;
    while rx.try_recv().is_ok() {
        seen += 1;
    }
    assert_eq!(seen, 200);
}

#[test]
fn a_failed_poll_waits_as_long_as_it_was_told() {
    let flood = |wait| CallError::Flood { method: "getUpdates".into(), wait, attempts: 1 };
    assert_eq!(poll_pause(&flood(40.0), 0), 40.0);
    assert_eq!(poll_pause(&flood(1.0), 0), 5.0);
    assert_eq!(poll_pause(&CallError::Conflict("other".into()), 3), 35.0);
    assert_eq!(poll_pause(&CallError::Api("bad gateway".into()), 0), 5.0);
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
    assert_eq!(refused.retry_after, Some(Duration::from_secs(60)), "it can go out later");
    assert!(refused.error.unwrap().contains("rate limited"));
}

#[tokio::test]
async fn only_what_never_got_there_is_sent_again() {
    let b = bot("").await;
    let nobody = b.adapter(json!({"base_url": "http://127.0.0.1:9"}));
    let failed = nobody.send("42", "hello", SendOptions::default()).await;
    assert_eq!(failed.retry_after, Some(crate::http::UNREACHABLE_WAIT), "{failed:?}");
    let adapter = b.adapter(json!({}));
    b.fake.queue_reply(
        "sendMessage",
        json!({"ok": false, "error_code": 403, "description": "Forbidden: bot was blocked by the user"}),
    );
    let failed = adapter.send("42", "hello", SendOptions::default()).await;
    assert!(!failed.success && failed.retry_after.is_none(), "{failed:?}");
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

    // While nobody takes it, Telegram is asked to bring it again, and then it is no redelivery.
    drop(rx);
    let body = serde_json::to_vec(&dm(2, 42, "patience")).unwrap();
    assert_eq!(adapter.handle_webhook(&body, Some("hook-secret-for-tests")).await, (503, false));
    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.inbox.lock().unwrap() = Some(tx);
    assert_eq!(adapter.handle_webhook(&body, Some("hook-secret-for-tests")).await, (200, true));
    assert!(matches!(rx.try_recv(), Ok(Inbound::Message(event)) if event.text == "patience"));
    adapter.disconnect().await;
    assert_eq!(b.fake.calls("deleteWebhook").len(), 1);
}

/// The gateway answering one private message with `section` as its Telegram settings; returns
/// the fake Bot API once the answer was sent.
async fn answer_one_private_message(section: Value, text: &str) -> Bot {
    let b = bot("").await;
    std::fs::write(
        b.home.join("config.yaml"),
        "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n",
    )
    .unwrap();
    let paths = Paths::at(&b.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = crate::Runner::new(crate::RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(b.adapter(section) as Arc<dyn Platform>).await.unwrap();
    runner.start();
    b.fake.updates.lock().unwrap().push_back(dm(1, 42, text));
    b.fake.wait_call("sendMessage", |c| c["text"].as_str().unwrap_or("").contains(text)).await;
    runner.stop().await;
    b
}

/// Telegram for Android lays a chat out for streaming once a bot drafts in it: the user's message
/// is pinned to the top of the screen and the space under it is kept empty for the answer, also
/// after a short answer has come. So an answer is only drafted when the settings ask for it.
#[tokio::test]
async fn answers_in_a_private_chat_are_not_drafted_unless_asked_for() {
    let long = "a question long enough to be shown while the answer is written";
    let plain = answer_one_private_message(json!({}), long).await;
    assert!(plain.fake.calls("sendMessageDraft").is_empty());
    assert!(!plain.fake.calls("sendChatAction").is_empty(), "the typing indicator still shows");

    let drafted = answer_one_private_message(json!({"draft_streaming": true}), long).await;
    assert!(!drafted.fake.calls("sendMessageDraft").is_empty());
}

#[tokio::test]
async fn the_gateway_answers_over_long_polling() {
    let b = bot("").await;
    std::fs::write(
        b.home.join("config.yaml"),
        "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n",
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

fn private_source(user: i64) -> SessionSource {
    SessionSource {
        platform: "telegram".into(),
        chat_id: user.to_string(),
        user_id: user.to_string(),
        user_name: "Ana".into(),
        chat_type: ChatType::Dm,
        thread_id: None,
        chat_name: String::new(),
    }
}

#[tokio::test]
async fn reactions_go_to_the_runner_and_a_drafts_stop_button_interrupts_its_turn() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.inbox.lock().unwrap() = Some(tx);
    let reaction = |id: i64, user: Value, emojis: Value| {
        json!({"update_id": id, "message_reaction": {
            "chat": {"id": 42, "type": "private"}, "message_id": 900, "user": user,
            "new_reaction": emojis,
        }})
    };
    let ana = json!({"id": 42, "first_name": "Ana"});
    adapter.handle_update(&reaction(1, ana.clone(), json!([{"type": "emoji", "emoji": "👍"}]))).await;
    match rx.try_recv() {
        Ok(Inbound::Reaction { source, message_id, emojis }) => {
            assert_eq!((source.chat_id.as_str(), source.user_name.as_str()), ("42", "Ana"));
            assert_eq!(message_id, "900");
            assert_eq!(emojis, vec!["👍".to_string()]);
        }
        other => panic!("expected a reaction, got {other:?}"),
    }
    // Taken back, from a bot, or a custom emoji only: nothing to tell.
    adapter.handle_update(&reaction(2, ana.clone(), json!([]))).await;
    adapter
        .handle_update(&reaction(
            3,
            json!({"id": 9, "is_bot": true}),
            json!([{"type": "emoji", "emoji": "👎"}]),
        ))
        .await;
    adapter.handle_update(&reaction(4, ana, json!([{"type": "custom_emoji", "custom_emoji_id": "5"}]))).await;
    assert!(rx.try_recv().is_err());

    // A stop for a draft this adapter is not streaming is ignored.
    let stopped = |id: i64, draft: i64| json!({"update_id": id, "stopped_message_generation": {"chat": {"id": 42, "type": "private"}, "draft_id": draft}});
    adapter.handle_update(&stopped(5, 77)).await;
    assert!(rx.try_recv().is_err());
    assert!(adapter.send_draft(&private_source(42), 77, "Thinking about it").await);
    adapter.handle_update(&stopped(6, 77)).await;
    assert!(matches!(rx.try_recv(), Ok(Inbound::Stop { source }) if source.chat_id == "42"));
    // Each draft stops once.
    adapter.handle_update(&stopped(7, 77)).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn drafts_are_for_private_chats_and_carry_a_stop_button() {
    let b = bot("").await;
    // Off unless asked for (see `answers_in_a_private_chat_are_not_drafted_unless_asked_for`).
    assert!(!b.adapter(json!({})).can_draft("42"));
    assert!(!b.adapter(json!({"draft_streaming": false})).can_draft("42"));
    let adapter = b.adapter(json!({"draft_streaming": true}));
    assert!(adapter.can_draft("42"));
    assert!(!adapter.can_draft("-100123"));

    assert!(adapter.send_draft(&private_source(42), 5, "Half *done").await);
    let call = b.fake.calls("sendMessageDraft").pop().unwrap();
    assert_eq!((call["chat_id"].clone(), call["draft_id"].clone()), (json!(42), json!(5)));
    assert_eq!(call["parse_mode"], "MarkdownV2");
    assert_eq!((call["can_stop"].clone(), call["keep_on_stop"].clone()), (json!(true), json!(true)));

    // A text the parser refuses goes plain; a Bot API without drafts turns them off.
    b.fake.queue_reply(
        "sendMessageDraft",
        json!({"ok": false, "error_code": 400, "description": "Bad Request: can't parse entities"}),
    );
    assert!(adapter.send_draft(&private_source(42), 5, "odd _text").await);
    let plain = b.fake.calls("sendMessageDraft").pop().unwrap();
    assert!(plain.get("parse_mode").is_none());
    assert_eq!(plain["text"], "odd _text");
    b.fake
        .queue_reply("sendMessageDraft", json!({"ok": false, "error_code": 404, "description": "Not Found"}));
    assert!(!adapter.send_draft(&private_source(42), 6, "again").await);
    assert!(!adapter.can_draft("42"));
    assert!(adapter.drafts.lock().unwrap().get(&("42".to_string(), 6)).is_none());
}

#[tokio::test]
async fn a_read_receipt_is_a_reaction_and_a_chat_that_refuses_is_left_alone() {
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    assert!(adapter.react("42", "10", Some("👀")).await);
    assert!(adapter.react("42", "10", None).await);
    let calls = b.fake.calls("setMessageReaction");
    assert_eq!(
        calls[0],
        json!({"chat_id": 42, "message_id": 10, "reaction": [{"type": "emoji", "emoji": "👀"}]})
    );
    assert_eq!(calls[1]["reaction"], json!([]), "no emoji takes the mark off");
    assert!(!adapter.react("42", "not-a-number", Some("👀")).await);

    b.fake.queue_reply(
        "setMessageReaction",
        json!({"ok": false, "error_code": 400, "description": "Bad Request: REACTION_INVALID"}),
    );
    assert!(!adapter.react("-100123", "11", Some("✍")).await);
    assert!(!adapter.react("-100123", "12", Some("✍")).await, "not asked again");
    assert_eq!(b.fake.calls("setMessageReaction").len(), 3);
    assert!(adapter.react("42", "13", Some("👌")).await, "other chats still get them");
}

#[tokio::test]
async fn a_drafted_answer_lands_as_one_message_and_a_refused_draft_falls_back_to_edits() {
    use crate::live::Stream;
    let b = bot("").await;
    let adapter = b.adapter(json!({}));
    let platform: Arc<dyn Platform> = adapter.clone();
    let mut stream = Stream::drafting(platform.clone(), private_source(42), Some("10".into()), 0.0, 5);
    stream.push("The answer is").await;
    stream.push(" still coming").await; // within the draft interval: not shown yet
    assert_eq!(b.fake.calls("sendMessageDraft").len(), 1);
    assert_eq!(adapter.drafts.lock().unwrap().len(), 1);
    let id = stream.finish(Some("The answer is 42.")).await;
    assert_eq!(id.as_deref(), Some("1001"));
    let sent = b.fake.calls("sendMessage");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["reply_parameters"]["message_id"], json!(10));
    assert!(b.fake.calls("editMessageText").is_empty(), "a draft needs no edits");
    assert!(adapter.drafts.lock().unwrap().is_empty(), "the stop button is forgotten");

    // Over the draft rate limit: the answer keeps growing by edits instead.
    b.fake.queue_reply(
        "sendMessageDraft",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 30}}),
    );
    let mut stream = Stream::drafting(platform, private_source(42), None, 0.0, 5);
    stream.push("First part of it").await;
    assert!(!stream.is_drafting());
    stream.push(" and more").await;
    stream.finish(Some("First part of it and more, done.")).await;
    assert_eq!(b.fake.calls("sendMessage").len(), 2);
    let edits = b.fake.calls("editMessageText");
    assert!(edits.last().unwrap()["text"].as_str().unwrap().contains("done"), "{edits:?}");
    assert!(adapter.drafts.lock().unwrap().is_empty());
}

#[test]
fn fallback_addresses_are_public_ipv4_only() {
    use network::*;
    assert_eq!(
        parse_fallback_ips(Some(&json!("149.154.167.220, 10.0.0.1,not-an-ip,::1,149.154.167.220"))),
        vec!["149.154.167.220".to_string()]
    );
    assert_eq!(parse_fallback_ips(Some(&json!(["127.0.0.1", "149.154.166.110"]))), vec!["149.154.166.110"]);
    assert!(parse_fallback_ips(None).is_empty());
    let answer = json!({"Answer": [
        {"type": 5, "data": "alias.example"},
        {"type": 1, "data": "149.154.167.99"},
    ]});
    assert_eq!(answer_ips(&answer), vec!["149.154.167.99"]);
    let api = reqwest::Url::parse("https://api.telegram.org").unwrap();
    assert!(Fallback::for_base_url(&api, None).enabled());
    let local = reqwest::Url::parse("http://127.0.0.1:8081").unwrap();
    assert!(!Fallback::for_base_url(&local, None).enabled());
}

#[tokio::test]
async fn a_host_that_cannot_be_dialled_is_reached_through_its_addresses() {
    use network::*;
    let b = bot("").await;
    let port = reqwest::Url::parse(&b.base_url).unwrap().port().unwrap();
    // The host name resolves to a loopback address nothing listens on; the fake Bot API is on
    // 127.0.0.1, which only the fallback list names. Nothing leaves this machine.
    let primary = reqwest::Client::builder()
        .no_proxy()
        .resolve(TELEGRAM_API_HOST, "127.0.0.2:0".parse().unwrap())
        .build()
        .unwrap();
    let fallback = Fallback::new(TELEGRAM_API_HOST, vec!["127.0.0.1".into()], Vec::new()).allowing_internal();
    let url = format!("http://{TELEGRAM_API_HOST}:{port}/bot{TOKEN}/getMe");
    let response = fallback.send(&primary, |c| c.post(&url).json(&json!({}))).await.unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["result"]["username"], "clite_test_bot");
    assert_eq!(fallback.working_address().as_deref(), Some("127.0.0.1"));
    // The address that answered is used first from then on.
    let again = fallback.send(&primary, |c| c.post(&url).json(&json!({}))).await.unwrap();
    assert!(again.status().is_success());
    assert_eq!(b.fake.calls("getMe").len(), 2);

    // With no address that answers, the dial error is reported.
    let dead = Fallback::new(TELEGRAM_API_HOST, vec!["127.0.0.3".into()], Vec::new()).allowing_internal();
    assert!(dead.send(&primary, |c| c.post(&url)).await.unwrap_err().is_connect());
}

#[tokio::test]
async fn doh_discovery_reads_a_records_and_falls_back_to_the_seeds() {
    use network::*;
    let app = Router::new().route(
        "/resolve",
        axum::routing::get(|| async {
            axum::Json(
                json!({"Answer": [{"type": 1, "data": "149.154.167.99"}, {"type": 1, "data": "10.1.1.1"}]}),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doh = format!("http://{}/resolve", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let providers = vec![DohProvider { url: doh, accept: None }];
    assert_eq!(discover_fallback_ips(&client, &providers).await, vec!["149.154.167.99"]);
    let broken = vec![DohProvider { url: "http://127.0.0.1:9/resolve".into(), accept: None }];
    assert_eq!(discover_fallback_ips(&client, &broken).await, SEED_FALLBACK_IPS.to_vec());
}

#[tokio::test]
async fn an_operator_approval_button_round_trips_through_telegram() {
    use clite_core::messaging::MessageGateway;
    let b = bot("").await;
    std::fs::write(
        b.home.join("config.yaml"),
        "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nautonomy:\n  escalate_to: telegram:42\n",
    )
    .unwrap();
    let paths = Paths::at(&b.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner =
        crate::Runner::new(crate::RunnerOptions { paths: paths.clone(), factory: Arc::new(factory) });
    runner.add_platform(b.adapter(json!({"allowed_users": [42, 43]})) as Arc<dyn Platform>).await.unwrap();
    runner.start();
    let home = clite_cron::Autonomy::for_home(&paths, &Config::default());
    let entry = home
        .broker
        .request("t1", "clean", "run: rm -rf build", "it deletes files", clite_cron::now())
        .unwrap();
    let request = entry["id"].as_str().unwrap().to_string();
    let buttons = clite_cron::operator::approval_buttons(&request);
    runner
        .deliver_job_with_buttons("telegram:42", None, "needs approval", "Approval needed", &buttons)
        .await
        .unwrap();
    let sent = b
        .fake
        .wait_call("sendMessage", |c| c["text"].as_str().unwrap_or("").contains("Approval needed"))
        .await;
    let refuse = sent["reply_markup"]["inline_keyboard"][0][1].clone();
    assert_eq!(refuse["text"], "❌ Tolak");

    let press = |id: i64, user: i64, chat: i64| {
        json!({"update_id": id, "callback_query": {
            "id": format!("cb{id}"), "from": {"id": user, "first_name": "Ana"}, "data": refuse["callback_data"],
            "message": {"message_id": 1001, "chat": {"id": chat, "type": "private"}},
        }})
    };
    // An allowed user in another chat is not the operator.
    b.fake.updates.lock().unwrap().push_back(press(1, 43, 43));
    let refused = b.fake.wait_call("answerCallbackQuery", |c| c["callback_query_id"] == "cb1").await;
    assert_eq!(refused["text"], "You are not the operator of this agent.");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "pending");

    b.fake.updates.lock().unwrap().push_back(press(2, 42, 42));
    let answered = b.fake.wait_call("answerCallbackQuery", |c| c["callback_query_id"] == "cb2").await;
    assert_eq!(answered["text"], "Refused.");
    let edit = b.fake.wait_call("editMessageText", |c| c["message_id"] == 1001).await;
    assert_eq!(edit["reply_markup"], json!({"inline_keyboard": []}));
    assert!(edit["text"].as_str().unwrap().replace('\\', "").contains("rm -rf build"), "{edit}");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "denied");
    runner.stop().await;
}
