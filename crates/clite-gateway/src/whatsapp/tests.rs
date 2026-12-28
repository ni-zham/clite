//! The adapter against a fake Graph API on a local port, and end to end through the runner.
//! Every token and secret here is made up.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::any;
use clite_core::messaging::MessageGateway;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;

const ACCESS: &str = "fake-whatsapp-token-not-real";
const APP_SECRET: &str = "fake-whatsapp-app-secret-not-real";
const VERIFY: &str = "fake-whatsapp-verify-not-real";
const PHONE: &str = "1098765";
const USER: &str = "15550001111";
const WAIT: Duration = Duration::from_secs(15);

/// `(method, path, JSON body or Null, raw body)` of one authorized call.
type Call = (String, String, Value, Vec<u8>);

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<Call>>,
    unauthorized: Mutex<usize>,
    base: Mutex<String>,
    fail_next_send: Mutex<Option<Value>>,
}

impl Fake {
    fn sent(&self) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _, _)| m == "POST" && p.ends_with("/messages"))
            .map(|(_, _, v, _)| v.clone())
            .collect()
    }
    async fn wait_sent(&self, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(found) = self.sent().into_iter().find(|c| matches(c)) {
                return found;
            }
            assert!(tokio::time::Instant::now() < deadline, "no message matched; sent: {:#?}", self.sent());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn handle(
    State(fake): State<Arc<Fake>>,
    method: Method,
    UrlPath(path): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {ACCESS}")) {
        *fake.unauthorized.lock().unwrap() += 1;
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "Invalid OAuth access token", "code": 190}})),
        )
            .into_response();
    }
    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push((method.to_string(), path.clone(), parsed.clone(), body.to_vec()));
    if let Some(file) = path.strip_prefix("files/") {
        return match file {
            "m-77" => b"jpeg bytes here".to_vec().into_response(),
            _ => (StatusCode::NOT_FOUND, "missing").into_response(),
        };
    }
    let Some(rest) = path.strip_prefix(&format!("{API_VERSION}/")) else {
        return (StatusCode::NOT_FOUND, "no such version").into_response();
    };
    if rest == format!("{PHONE}/messages") {
        if let Some(error) = fake.fail_next_send.lock().unwrap().take() {
            return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
        }
        let count = fake.sent().len() - 1;
        return axum::Json(json!({
            "messaging_product": "whatsapp",
            "contacts": [{"input": parsed["to"], "wa_id": parsed["to"]}],
            "messages": [{"id": format!("wamid.OUT{count}")}],
        }))
        .into_response();
    }
    if rest == format!("{PHONE}/media") {
        return axum::Json(json!({"id": "up-1"})).into_response();
    }
    let base = fake.base.lock().unwrap().clone();
    match rest {
        "m-77" => axum::Json(json!({"url": format!("{base}/files/m-77"), "mime_type": "image/jpeg", "file_size": 15, "id": "m-77"}))
            .into_response(),
        "m-big" => axum::Json(json!({"url": format!("{base}/files/m-77"), "file_size": 5_000_000, "id": "m-big"})).into_response(),
        "m-evil" => axum::Json(json!({"url": "https://169.254.169.254/latest/meta-data", "id": "m-evil"})).into_response(),
        _ => (StatusCode::NOT_FOUND, axum::Json(json!({"error": {"message": "Unsupported get request"}}))).into_response(),
    }
}

struct Bench {
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    work: std::path::PathBuf,
    base_url: String,
}

async fn bench() -> Bench {
    let fake = Arc::new(Fake::default());
    let app = Router::new().route("/{*path}", any(handle)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    *fake.base.lock().unwrap() = base_url.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        home.join(".env"),
        format!("{ACCESS_TOKEN_ENV}={ACCESS}\n{APP_SECRET_ENV}={APP_SECRET}\n{VERIFY_TOKEN_ENV}={VERIFY}\n"),
    )
    .unwrap();
    Bench { fake, _dir: dir, home, work, base_url }
}

impl Bench {
    fn adapter(&self) -> Arc<WhatsAppAdapter> {
        let section = json!({"base_url": self.base_url, "phone_number_id": PHONE, "allowed_users": [USER]});
        WhatsAppAdapter::new(&section, &Config::default(), &Paths::at(&self.home)).unwrap()
    }
}

/// A webhook body carrying `messages` to the configured number.
fn delivery(messages: Vec<Value>) -> Vec<u8> {
    delivery_to(PHONE, messages)
}

fn delivery_to(phone: &str, messages: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "object": "whatsapp_business_account",
        "entry": [{"id": "WABA", "changes": [{"field": "messages", "value": {
            "messaging_product": "whatsapp",
            "metadata": {"display_phone_number": "15550009999", "phone_number_id": phone},
            "contacts": [{"profile": {"name": "Ana"}, "wa_id": USER}],
            "messages": messages,
            "statuses": [{"id": "wamid.S", "status": "delivered"}],
        }}]}],
    }))
    .unwrap()
}

fn text(id: &str, from: &str, body: &str) -> Value {
    json!({"from": from, "id": id, "timestamp": "1700000000", "type": "text", "text": {"body": body}})
}

fn press(id: &str, data: &str, context: &str, list: bool) -> Value {
    let reply = if list {
        json!({"type": "list_reply", "list_reply": {"id": data, "title": "Deny"}})
    } else {
        json!({"type": "button_reply", "button_reply": {"id": data, "title": "Deny"}})
    };
    json!({"from": USER, "id": id, "type": "interactive", "interactive": reply, "context": {"from": "15550009999", "id": context}})
}

fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn signatures_bodies_and_buttons() {
    // The HMAC-SHA256 test vector of RFC 4231, case 2.
    assert_eq!(
        signature("Jefe", b"what do ya want for nothing?"),
        "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(mime_for("a.PNG", b""), "image/png");
    assert_eq!(mime_for("notes.md", b"# hi"), "text/plain");
    assert_eq!(mime_for("blob", &[0xff, 0xfe, 0x00]), "application/octet-stream");
    assert_eq!(message_type("image/png"), "image");
    assert_eq!(message_type("text/plain"), "document");
    assert_eq!(default_name("voice", "audio/ogg; codecs=opus"), "voice.ogg");

    let two = vec![("ap:k:once".to_string(), "Yes".to_string()), ("ap:k:deny".to_string(), "No".to_string())];
    let buttons = interactive("Go?", &two).unwrap();
    assert_eq!(buttons["type"], "button");
    assert_eq!(buttons["action"]["buttons"][1]["reply"]["id"], "ap:k:deny");

    let keyboard = crate::controls::approval_keyboard("k", &[]);
    let four = callback_buttons(&keyboard);
    assert_eq!(four.len(), 4);
    let list = interactive("Choose an approval option.", &four).unwrap();
    assert_eq!(list["type"], "list");
    let rows = list["action"]["sections"][0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r["title"].as_str().unwrap().chars().count() <= MAX_LIST_ROW_TITLE));

    let long = vec![("rp:k:set:x".to_string(), "a label far longer than any list row title".to_string())];
    let clipped = interactive("Pick", &long).unwrap();
    assert_eq!(clipped["type"], "list", "a long label cannot be a reply button");
    let row = &clipped["action"]["sections"][0]["rows"][0];
    assert_eq!(row["title"].as_str().unwrap().chars().count(), MAX_LIST_ROW_TITLE);
    assert!(row["description"].as_str().unwrap().starts_with("a label far longer"));

    let eleven: Vec<(String, String)> =
        (0..11).map(|n| (format!("mp:k:select:{n}"), format!("m{n}"))).collect();
    assert!(interactive("Pick", &eleven).is_none(), "more than ten choices are not shown as buttons");
    let copy_only = vec![vec![crate::event::Button::copy("Copy code", "ls")]];
    assert!(callback_buttons(&copy_only).is_empty());

    let (before, body) = interactive_body(&format!("{}\n\nChoose an approval option.", "x".repeat(2000)));
    assert_eq!(before.unwrap().len(), 2000);
    assert_eq!(body, "Choose an approval option.");
    let (before, body) = interactive_body(&"y".repeat(1500));
    assert_eq!(before.unwrap().len(), 1500);
    assert_eq!(body, "Choose an option.");
    assert_eq!(interactive_body("short"), (None, "short".to_string()));
}

#[tokio::test]
async fn the_subscription_check_needs_the_verify_token() {
    let b = bench().await;
    let adapter = b.adapter();
    let good =
        query(&[("hub.mode", "subscribe"), ("hub.verify_token", VERIFY), ("hub.challenge", "1158201444")]);
    assert_eq!(adapter.verify_webhook(&good), (200, "1158201444".to_string()));
    let wrong = query(&[("hub.mode", "subscribe"), ("hub.verify_token", "guess"), ("hub.challenge", "1")]);
    assert_eq!(adapter.verify_webhook(&wrong).0, 403);
    let unicode =
        query(&[("hub.mode", "subscribe"), ("hub.verify_token", "ünïcode"), ("hub.challenge", "1")]);
    assert_eq!(adapter.verify_webhook(&unicode).0, 403);
    let mode = query(&[("hub.mode", "unsubscribe"), ("hub.verify_token", VERIFY), ("hub.challenge", "1")]);
    assert_eq!(adapter.verify_webhook(&mode).0, 403);
    assert_eq!(adapter.verify_webhook(&HashMap::new()).0, 403);

    // Without a verify token nothing is ever confirmed, not even an empty one.
    let dir = tempfile::tempdir().unwrap();
    let bare = WhatsAppAdapter::new(&json!({}), &Config::default(), &Paths::at(dir.path())).unwrap();
    let empty = query(&[("hub.mode", "subscribe"), ("hub.verify_token", ""), ("hub.challenge", "1")]);
    assert_eq!(bare.verify_webhook(&empty).0, 403);
    let (tx, _rx) = mpsc::unbounded_channel();
    let error = bare.connect(tx).await.unwrap_err().to_string();
    assert!(error.contains(ACCESS_TOKEN_ENV), "{error}");
}

#[tokio::test]
async fn deliveries_are_signed_and_only_messages_reach_the_runner() {
    let b = bench().await;
    let adapter = b.adapter();
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();

    let body = delivery(vec![text("wamid.1", USER, "  hello  ")]);
    assert_eq!(adapter.handle_webhook(&body, None).await, (401, false));
    assert_eq!(adapter.handle_webhook(&body, Some("sha256=00")).await, (401, false));
    let forged = signature("another-secret", &body);
    assert_eq!(adapter.handle_webhook(&body, Some(&forged)).await, (401, false));
    let mut tampered = body.clone();
    tampered[10] ^= 1;
    assert_eq!(adapter.handle_webhook(&tampered, Some(&signature(APP_SECRET, &body))).await, (401, false));
    assert!(rx.try_recv().is_err(), "nothing unsigned gets through");

    let junk = b"{not json";
    assert_eq!(adapter.handle_webhook(junk, Some(&signature(APP_SECRET, junk))).await, (400, false));
    let other = br#"{"object": "page"}"#;
    assert_eq!(adapter.handle_webhook(other, Some(&signature(APP_SECRET, other))).await, (400, false));

    assert_eq!(adapter.handle_webhook(&body, Some(&signature(APP_SECRET, &body))).await, (200, true));
    match rx.try_recv() {
        Ok(Inbound::Message(event)) => {
            assert_eq!(event.text, "hello");
            assert_eq!(event.message_id, "wamid.1");
            assert_eq!(event.source.platform, "whatsapp");
            assert_eq!(event.source.chat_id, USER);
            assert_eq!(event.source.user_id, USER);
            assert_eq!(event.source.user_name, "Ana");
            assert_eq!(event.source.chat_type, ChatType::Dm);
        }
        other => panic!("expected the message, got {other:?}"),
    }
    // Meta redelivers what it thinks was missed: answered once.
    assert_eq!(adapter.handle_webhook(&body, Some(&signature(APP_SECRET, &body))).await, (200, true));
    assert!(rx.try_recv().is_err());

    // Another number of the same app, reactions and locations stay out.
    let elsewhere = delivery_to("5555", vec![text("wamid.2", USER, "not ours")]);
    assert_eq!(
        adapter.handle_webhook(&elsewhere, Some(&signature(APP_SECRET, &elsewhere))).await,
        (200, true)
    );
    let noise = delivery(vec![
        json!({"from": USER, "id": "wamid.3", "type": "reaction", "reaction": {"message_id": "wamid.1", "emoji": "👍"}}),
        json!({"from": USER, "id": "wamid.4", "type": "location", "location": {"latitude": 1.0, "longitude": 2.0}}),
        text("wamid.5", USER, "   "),
    ]);
    assert_eq!(adapter.handle_webhook(&noise, Some(&signature(APP_SECRET, &noise))).await, (200, true));
    assert!(rx.try_recv().is_err());

    // A stranger's message still reaches the runner, which handles pairing.
    let stranger = delivery(vec![text("wamid.6", "15559990000", "hi")]);
    adapter.handle_webhook(&stranger, Some(&signature(APP_SECRET, &stranger))).await;
    assert!(matches!(rx.try_recv(), Ok(Inbound::Message(e)) if e.source.user_id == "15559990000"));

    // While nobody takes it, Meta is asked to bring it again, and then it is no redelivery.
    adapter.disconnect().await;
    let early = delivery(vec![text("wamid.7", USER, "patience")]);
    let signed = signature(APP_SECRET, &early);
    assert_eq!(adapter.handle_webhook(&early, Some(&signed)).await, (503, false));
    let (tx, mut rx) = mpsc::unbounded_channel();
    adapter.clone().connect(tx).await.unwrap();
    assert_eq!(adapter.handle_webhook(&early, Some(&signed)).await, (200, true));
    assert!(matches!(rx.try_recv(), Ok(Inbound::Message(e)) if e.text == "patience"));
}

#[tokio::test]
async fn media_and_presses_become_attachments_and_callbacks() {
    let b = bench().await;
    let adapter = b.adapter();
    let names = HashMap::from([(USER.to_string(), "Ana".to_string())]);
    let image = json!({"from": USER, "id": "wamid.10", "type": "image",
        "image": {"id": "m-77", "mime_type": "image/jpeg", "sha256": "x", "caption": "look at this"}});
    let Some(Inbound::Message(event)) = adapter.to_inbound(PHONE, &names, &image) else { panic!("image") };
    assert_eq!(event.text, "look at this");
    assert_eq!(event.attachments[0].kind, "image");
    assert_eq!(event.attachments[0].file_id, "m-77");
    assert_eq!(event.attachments[0].file_name, "image.jpg");

    let document = json!({"from": USER, "id": "wamid.11", "type": "document",
        "document": {"id": "m-78", "mime_type": "application/pdf", "filename": "q3.pdf"}});
    let Some(Inbound::Message(event)) = adapter.to_inbound(PHONE, &names, &document) else {
        panic!("document")
    };
    assert_eq!(event.text, "");
    assert_eq!(event.attachments[0].file_name, "q3.pdf");
    assert_eq!(event.attachments[0].kind, "document");

    let voice = json!({"from": USER, "id": "wamid.12", "type": "audio",
        "audio": {"id": "m-79", "mime_type": "audio/ogg; codecs=opus", "voice": true}});
    let Some(Inbound::Message(event)) = adapter.to_inbound(PHONE, &names, &voice) else { panic!("voice") };
    assert_eq!(event.attachments[0].kind, "voice");
    assert_eq!(event.attachments[0].file_name, "voice.ogg");

    let odd_id = json!({"from": USER, "id": "wamid.13", "type": "image", "image": {"id": "../../me"}});
    assert!(adapter.to_inbound(PHONE, &names, &odd_id).is_none());

    let button = press("wamid.14", "ap:k1:deny", "wamid.OUT0", false);
    let Some(Inbound::Callback(callback)) = adapter.to_inbound(PHONE, &names, &button) else {
        panic!("press")
    };
    assert_eq!(callback.data, "ap:k1:deny");
    assert_eq!(callback.message_id, "wamid.OUT0");
    assert_eq!(callback.callback_id, format!("{USER}|wamid.14"));
    assert!(adapter.to_inbound(PHONE, &names, &button).is_none(), "a redelivered press counts once");
    let row = press("wamid.15", "rp:k2:set:high", "wamid.OUT1", true);
    assert!(
        matches!(adapter.to_inbound(PHONE, &names, &row), Some(Inbound::Callback(c)) if c.data == "rp:k2:set:high")
    );
    // The autonomous loop's operator buttons go to the runner too.
    for (id, data) in [("wamid.17", "op:a1b2c3:yes"), ("wamid.18", "pp:t9:no"), ("wamid.19", "fb:r1:never")] {
        let operator = press(id, data, "wamid.OUT3", false);
        assert!(
            matches!(adapter.to_inbound(PHONE, &names, &operator), Some(Inbound::Callback(c)) if c.data == data),
            "{data}"
        );
    }
    // A reply to some other interactive message is just its title.
    let foreign = press("wamid.16", "menu-item-3", "wamid.OUT2", true);
    assert!(
        matches!(adapter.to_inbound(PHONE, &names, &foreign), Some(Inbound::Message(m)) if m.text == "Deny")
    );

    assert_eq!(adapter.fetch_attachment("m-77", 100).await.unwrap(), b"jpeg bytes here");
    assert!(adapter.fetch_attachment("m-77", 4).await.unwrap_err().to_string().contains("byte limit"));
    assert!(adapter.fetch_attachment("m-big", 100).await.unwrap_err().to_string().contains("byte limit"));
    let refused = adapter.fetch_attachment("m-evil", 100).await.unwrap_err().to_string();
    assert!(refused.contains("outside its file host"), "{refused}");
    assert!(adapter.fetch_attachment("../m-77", 100).await.is_err());
    assert_eq!(*b.fake.unauthorized.lock().unwrap(), 0, "every call carried the token");
}

#[tokio::test]
async fn sends_texts_buttons_and_files() {
    let b = bench().await;
    let adapter = b.adapter();
    let sent = adapter
        .send(USER, "Hello.", SendOptions { reply_to: Some("wamid.1".into()), ..SendOptions::default() })
        .await;
    assert_eq!(sent, SendResult::ok("wamid.OUT0"));
    let first = b.fake.sent().pop().unwrap();
    assert_eq!(first["to"], USER);
    assert_eq!(first["messaging_product"], "whatsapp");
    assert_eq!(first["type"], "text");
    assert_eq!(first["text"]["body"], "Hello.");
    assert_eq!(first["context"]["message_id"], "wamid.1");

    let keyboard = crate::controls::approval_keyboard("k", &[]);
    let long = format!("{}\n\nChoose an approval option.", "c".repeat(1500));
    let options =
        SendOptions { buttons: Some(keyboard), reply_to: Some("wamid.2".into()), ..SendOptions::default() };
    let prompt = adapter.send(USER, &long, options).await;
    assert_eq!(prompt.message_id.as_deref(), Some("wamid.OUT2"), "the id is the buttons' message");
    let sent = b.fake.sent();
    assert_eq!(sent[1]["type"], "text");
    assert_eq!(sent[1]["context"]["message_id"], "wamid.2");
    assert_eq!(sent[2]["type"], "interactive");
    assert_eq!(sent[2]["interactive"]["type"], "list");
    assert_eq!(sent[2]["interactive"]["body"]["text"], "Choose an approval option.");
    assert!(sent[2].get("context").is_none());

    let copy = vec![vec![crate::event::Button::copy("Copy code", "ls")]];
    adapter.send(USER, "```\nls\n```", SendOptions { buttons: Some(copy), ..SendOptions::default() }).await;
    assert_eq!(b.fake.sent().pop().unwrap()["type"], "text", "copy buttons have no WhatsApp form");

    adapter.answer_callback(&format!("{USER}|wamid.9"), "Approval recorded.").await;
    let answer = b.fake.sent().pop().unwrap();
    assert_eq!(answer["text"]["body"], "Approval recorded.");
    assert_eq!(answer["context"]["message_id"], "wamid.9");
    let before = b.fake.sent().len();
    adapter.answer_callback(&format!("{USER}|wamid.9"), "").await;
    adapter.answer_callback("no-separator", "x").await;
    assert_eq!(b.fake.sent().len(), before, "nothing to say, nothing sent");

    let file = b.home.join("report.txt");
    std::fs::write(&file, "quarterly numbers").unwrap();
    let sent = adapter.send_file(USER, &file.display().to_string(), "the report", None).await;
    assert!(sent.success, "{sent:?}");
    let upload =
        b.fake.calls.lock().unwrap().iter().find(|(_, p, _, _)| p.ends_with("/media")).unwrap().3.clone();
    let upload = String::from_utf8_lossy(&upload);
    assert!(upload.contains("filename=\"report.txt\"") && upload.contains("Content-Type: text/plain"));
    assert!(upload.contains("quarterly numbers") && upload.contains("name=\"messaging_product\""));
    let document = b.fake.sent().pop().unwrap();
    assert_eq!(document["type"], "document");
    assert_eq!(document["document"]["id"], "up-1");
    assert_eq!(document["document"]["filename"], "report.txt");
    assert_eq!(document["document"]["caption"], "the report");
    assert!(!adapter.send_file(USER, "/no/such/file", "", None).await.success);

    // Graph API errors come back without any secret in them.
    *b.fake.fail_next_send.lock().unwrap() =
        Some(json!({"error": {"message": format!("bad token {ACCESS} for {APP_SECRET}"), "code": 100}}));
    let failed = adapter.send(USER, "x", SendOptions::default()).await;
    assert!(failed.retry_after.is_none(), "it was refused, so sending it again changes nothing");
    let error = failed.error.unwrap();
    assert!(error.contains("WhatsApp send failed") && !error.contains("fake-whatsapp"), "{error}");

    let dir = tempfile::tempdir().unwrap();
    let no_number =
        WhatsAppAdapter::new(&json!({"base_url": b.base_url}), &Config::default(), &Paths::at(dir.path()))
            .unwrap();
    assert_eq!(
        no_number.send(USER, "x", SendOptions::default()).await.error.as_deref(),
        Some("whatsapp requires phone_number_id")
    );
    assert!(
        WhatsAppAdapter::new(
            &json!({"phone_number_id": "1/../x"}),
            &Config::default(),
            &Paths::at(dir.path())
        )
        .is_err()
    );
    assert!(
        WhatsAppAdapter::new(&json!({"base_url": "ftp://x"}), &Config::default(), &Paths::at(dir.path()))
            .is_err()
    );
}

/// The whole path: signed deliveries through the runner, answers through the fake Graph API,
/// pairing for strangers, an approval answered with a list press, and `/model` in text.
#[tokio::test]
async fn the_gateway_answers_over_whatsapp() {
    let b = bench().await;
    std::fs::write(
        b.home.join("config.yaml"),
        format!(
            "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nterminal:\n  cwd: {}\n",
            b.work.display()
        ),
    )
    .unwrap();
    let paths = Paths::at(&b.home);
    let mut factory = clite_rpc::hub::DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = crate::Runner::new(crate::RunnerOptions { paths, factory: Arc::new(factory) });
    runner.add_platform(b.adapter() as Arc<dyn Platform>).await.unwrap();
    runner.start();
    let deliver = |messages: Vec<Value>| {
        let runner = runner.clone();
        async move {
            let body = delivery(messages);
            runner.webhook("whatsapp", &body, Some(&signature(APP_SECRET, &body))).await
        }
    };

    let verify = query(&[("hub.mode", "subscribe"), ("hub.verify_token", VERIFY), ("hub.challenge", "42")]);
    assert_eq!(runner.webhook_verify("whatsapp", &verify).await, (200, "42".to_string()));
    assert_eq!(runner.webhook_verify("nowhere", &verify).await.0, 404);
    let body = delivery(vec![text("wamid.1", USER, "unsigned")]);
    assert_eq!(runner.webhook("whatsapp", &body, Some("sha256=bad")).await, (401, false));

    assert_eq!(deliver(vec![text("wamid.1", USER, "hello from whatsapp")]).await, (200, true));
    let answer = b
        .fake
        .wait_sent(|m| m["text"]["body"].as_str().unwrap_or("").contains("You said: hello from whatsapp"))
        .await;
    assert_eq!(answer["to"], USER);
    assert_eq!(answer["context"]["message_id"], "wamid.1");
    assert!(!b.fake.sent().iter().any(|m| m["text"]["body"].as_str().unwrap_or("").contains("unsigned")));

    deliver(vec![text("wamid.2", "15559990000", "who am i")]).await;
    let pairing = b.fake.wait_sent(|m| m["to"] == "15559990000").await;
    assert!(pairing["text"]["body"].as_str().unwrap().contains("pair approve whatsapp"), "{pairing}");

    std::fs::create_dir_all(b.work.join("build")).unwrap();
    deliver(vec![text("wamid.3", USER, "!terminal {\"command\": \"rm -rf build\"}")]).await;
    let prompt = b.fake.wait_sent(|m| m["type"] == "interactive").await;
    let list = &prompt["interactive"];
    assert_eq!(list["type"], "list");
    let rows = list["action"]["sections"][0]["rows"].as_array().unwrap().clone();
    let deny = rows.iter().find(|r| r["title"] == "Deny").unwrap()["id"].as_str().unwrap().to_string();
    let prompt_id = {
        let sent = b.fake.sent();
        let index = sent.iter().position(|m| m["type"] == "interactive").unwrap();
        format!("wamid.OUT{index}")
    };
    // A press on some other message is refused; the press on the prompt answers it.
    deliver(vec![press("wamid.4", &deny, "wamid.OTHER", true)]).await;
    b.fake.wait_sent(|m| m["text"]["body"] == "This approval has expired.").await;
    deliver(vec![press("wamid.5", &deny, &prompt_id, true)]).await;
    let recorded = b.fake.wait_sent(|m| m["text"]["body"] == "Approval recorded.").await;
    assert_eq!(recorded["context"]["message_id"], "wamid.5");
    b.fake
        .wait_sent(|m| m["text"]["body"].as_str().unwrap_or("").contains("The terminal tool returned"))
        .await;
    assert!(b.work.join("build").exists(), "a denied command does not run");

    // WhatsApp cannot redraw a picker, so /model answers in text.
    let before = b.fake.sent().iter().filter(|m| m["type"] == "interactive").count();
    deliver(vec![text("wamid.6", USER, "/model")]).await;
    b.fake.wait_sent(|m| m["context"]["message_id"] == "wamid.6").await;
    assert_eq!(b.fake.sent().iter().filter(|m| m["type"] == "interactive").count(), before);

    runner.stop().await;
    assert_eq!(runner.webhook("whatsapp", &body, Some(&signature(APP_SECRET, &body))).await.0, 503);
}
