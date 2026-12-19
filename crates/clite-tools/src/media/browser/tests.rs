//! Tests of the `browser` tool. No real browser is started: a fake DevTools endpoint on
//! loopback (a WebSocket that answers CDP commands from a script) stands in for Chrome, and
//! the frames it would send are also read from `testdata/transcript.jsonl`. The one test that
//! needs a real Chrome is `#[ignore]`d.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::{
    ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, Tool, ToolContext, async_trait,
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::cdp::{CdpEvent, Incoming, decode, encode};
use super::*;

// ── frames and pure helpers ──────────────────────────────────────────────────────────────

#[test]
fn a_fake_transcript_decodes_into_replies_and_events() {
    let frames: Vec<Option<Incoming>> = include_str!("testdata/transcript.jsonl")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(decode)
        .collect();
    assert_eq!(frames.len(), 16);
    let replies: Vec<(u64, &Result<Value, String>)> = frames
        .iter()
        .filter_map(|f| match f {
            Some(Incoming::Reply { id, outcome }) => Some((*id, outcome)),
            _ => None,
        })
        .collect();
    let events: Vec<&CdpEvent> = frames
        .iter()
        .filter_map(|f| match f {
            Some(Incoming::Event(e)) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(replies.len(), 11);
    assert_eq!(events.len(), 3);
    assert_eq!(frames.iter().filter(|f| f.is_none()).count(), 2, "junk and an id-less frame are skipped");
    assert_eq!(replies.iter().map(|(id, _)| *id).collect::<Vec<_>>(), (1..=11).collect::<Vec<u64>>());

    assert_eq!(replies[0].1.as_ref().unwrap()["browserContextId"], "fake-context-1");
    assert_eq!(replies[2].1.as_ref().unwrap()["sessionId"], "fake-session-1");
    assert_eq!(replies[9].1.as_ref().unwrap_err(), "No target with given id found");
    assert_eq!(replies[10].1.as_ref().unwrap_err(), "CDP error");

    assert_eq!(events[0].method, "Target.attachedToTarget");
    assert_eq!(events[0].session_id, None);
    assert_eq!(events[1].method, "Fetch.requestPaused");
    assert_eq!(events[1].session_id.as_deref(), Some("fake-session-1"));
    assert_eq!(events[1].params.pointer("/request/url").and_then(Value::as_str), Some("http://site.test/"));

    // Runtime.evaluate: a value, an object and a thrown exception.
    assert_eq!(evaluation_value(replies[6].1.as_ref().unwrap()).unwrap(), json!("complete"));
    let page = evaluation_value(replies[7].1.as_ref().unwrap()).unwrap();
    assert_eq!(format_snapshot(&page, 100)["elements"], json!(["[1] a: Home"]));
    assert_eq!(
        evaluation_value(replies[8].1.as_ref().unwrap()).unwrap_err(),
        "ReferenceError: nope is not defined"
    );
}

#[test]
fn commands_are_addressed_to_their_session() {
    let plain: Value = serde_json::from_str(&encode(7, None, "Browser.close", json!({}))).unwrap();
    assert_eq!(plain, json!({"id": 7, "method": "Browser.close", "params": {}}));
    let paged: Value =
        serde_json::from_str(&encode(8, Some("fake-session-1"), "Page.enable", json!({"a": 1}))).unwrap();
    assert_eq!(paged["sessionId"], "fake-session-1");
    assert_eq!(paged["params"]["a"], 1);
}

#[test]
fn a_snapshot_keeps_lines_and_truncates_like_python() {
    let raw = json!({
        "url": "http://site.test/",
        "title": "Site",
        "text": "  Hello  \n\n\n world \n",
        "elements": [
            {"ref": 1, "tag": "button", "type": "", "label": "Go"},
            {"ref": 2, "tag": "input", "type": "password", "label": "pw"},
        ],
    });
    let shown = format_snapshot(&raw, 100);
    assert_eq!(shown["text"], "Hello\nworld");
    assert_eq!(shown["title"], "Site");
    assert_eq!(shown["elements"], json!(["[1] button: Go", "[2] input/password: pw"]));
    let short = format_snapshot(&raw, 3);
    assert_eq!(short["text"], "Hel\n[... truncated]");
    // A page that answered nothing still has the four fields.
    let empty = format_snapshot(&Value::Null, 10);
    assert_eq!(empty, json!({"url": "", "title": "", "text": "", "elements": []}));
}

#[test]
fn key_names_become_cdp_key_events() {
    assert_eq!(
        key_event("Enter"),
        json!({"key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r"})
    );
    assert_eq!(key_event("Tab")["windowsVirtualKeyCode"], 9);
    assert_eq!(key_event("Esc")["code"], "Escape");
    assert_eq!(key_event("Space")["key"], " ");
    assert_eq!(key_event("a"), json!({"key": "a", "code": "", "windowsVirtualKeyCode": 65, "text": "a"}));
}

fn config(yaml: &str) -> Config {
    Config::from_yaml(yaml).unwrap()
}

#[tokio::test]
async fn only_public_http_pages_outside_the_blocklist_may_load() {
    let plain = config("browser:\n  blocked_domains: [ads.test]\n");
    assert!(url_refusal("ftp://site.test/", &plain).await.unwrap().contains("only http and https"));
    assert!(url_refusal("file:///etc/passwd", &plain).await.unwrap().contains("got file"));
    assert!(url_refusal("not a url", &plain).await.unwrap().contains("no scheme"));
    assert_eq!(url_refusal("data:text/html,hi", &plain).await, None);
    assert_eq!(url_refusal("about:blank", &plain).await, None);
    assert!(
        url_refusal("https://cdn.ads.test/x.js", &plain).await.unwrap().contains("browser.blocked_domains")
    );
    assert!(url_refusal("http://127.0.0.1:9222/json", &plain).await.unwrap().contains("non-public"));
    assert!(url_refusal("http://[::1]/", &plain).await.unwrap().contains("non-public"));

    let open = config("web:\n  allow_private_urls: true\nbrowser:\n  allowed_domains: [site.test]\n");
    assert_eq!(url_refusal("http://www.site.test/a", &open).await, None);
    assert!(url_refusal("http://other.test/", &open).await.unwrap().contains("browser.allowed_domains"));
    assert!(url_refusal("http://notsite.test/", &open).await.unwrap().contains("browser.allowed_domains"));
}

#[test]
fn no_chrome_is_an_error_that_names_chrome() {
    let empty = tempfile::tempdir().unwrap();
    let path = Some(empty.path().as_os_str().to_owned());
    let missing = find_executable(&Config::default(), path.clone()).unwrap_err();
    assert!(missing.contains("Chrome"), "{missing}");

    let wrong = config("browser:\n  executable_path: /nonexistent/fake-chrome-not-real\n");
    let err = find_executable(&wrong, path.clone()).unwrap_err();
    assert!(err.contains("Chrome") && err.contains("browser.executable_path"), "{err}");
    assert!(!BrowserTool.is_available(&wrong));

    std::fs::write(empty.path().join("chromium"), b"").unwrap();
    assert_eq!(find_executable(&Config::default(), path).unwrap(), empty.path().join("chromium"));
    assert!(BrowserTool.is_available(&config("browser:\n  cdp_url: ws://127.0.0.1:1/devtools/browser/x\n")));
}

#[test]
fn the_schema_matches_python() {
    let tool = BrowserTool;
    assert_eq!(tool.name(), "browser");
    assert_eq!(tool.toolset(), "browser");
    let params = tool.parameters();
    assert_eq!(
        params["properties"]["action"]["enum"],
        json!(["open", "read", "click", "type", "press", "back", "screenshot", "close"])
    );
    let mut keys: Vec<&String> = params["properties"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["action", "key", "ref", "submit", "text", "url"]);
    assert_eq!(params["properties"]["ref"]["type"], "integer");
    assert_eq!(params["required"], json!(["action"]));
    assert!(crate::builtin_tools().iter().any(|t| t.name() == "browser"));
}

#[test]
fn the_approval_card_says_what_happens_where() {
    assert_eq!(
        interactive_action_text("click", &json!({"ref": 3}), "site.test"),
        "browser click [3] on site.test"
    );
    assert_eq!(
        interactive_action_text("click", &json!({"text": "Buy"}), ""),
        "browser click \"Buy\" on this page"
    );
    assert_eq!(
        interactive_action_text("type", &json!({"ref": 2, "text": "hello", "submit": true}), "site.test"),
        "browser type \"hello\" into [2] and submit on site.test"
    );
    assert_eq!(interactive_action_text("press", &json!({}), "site.test"), "browser press Enter on site.test");
    let long = interactive_action_text("type", &json!({"text": "x".repeat(200)}), "site.test");
    assert!(long.contains(&format!("{}...", "x".repeat(80))) && !long.contains(&"x".repeat(81)));
}

// ── a fake DevTools endpoint ─────────────────────────────────────────────────────────────

/// The browser is one per process, so the tests that start one take turns.
static BROWSER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct FakeState {
    url: String,
    history: Vec<String>,
    /// Every command received, as sent.
    seen: Vec<Value>,
}

struct FakeChrome {
    endpoint: String,
    state: Arc<Mutex<FakeState>>,
}

impl FakeChrome {
    fn seen(&self) -> Vec<Value> {
        self.state.lock().unwrap().seen.clone()
    }
    fn methods(&self) -> Vec<String> {
        self.seen().iter().map(|m| m["method"].as_str().unwrap_or("").to_string()).collect()
    }
    /// How many times an element was looked up to be clicked or typed into.
    fn targeted(&self) -> usize {
        self.seen()
            .iter()
            .filter(|m| m["method"] == "Runtime.evaluate")
            .filter(|m| m["params"]["expression"].as_str().unwrap_or("").contains("found: true"))
            .count()
    }
    async fn wait_for(&self, method: &str, count: usize) {
        for _ in 0..200 {
            if self.methods().iter().filter(|m| m.as_str() == method).count() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{method} was not sent {count} times: {:?}", self.methods());
    }
}

const PAGE_TEXT: &str = "  Welcome to the fake site  \n\n Sign in below \n";

type Answer = (Result<Value, String>, Vec<Value>);

/// What the fake answers to one command, and the events it sends before the answer.
fn answer(state: &Mutex<FakeState>, method: &str, params: &Value) -> Answer {
    let mut state = state.lock().unwrap();
    let session = "fake-session-1";
    match method {
        "Target.createBrowserContext" => (Ok(json!({"browserContextId": "fake-context-1"})), vec![]),
        "Target.createTarget" => {
            state.url = "about:blank".into();
            (Ok(json!({"targetId": "fake-target-1"})), vec![])
        }
        "Target.attachToTarget" => (Ok(json!({"sessionId": session})), vec![]),
        "Page.navigate" => {
            let url = params["url"].as_str().unwrap_or("").to_string();
            state.history.push(url.clone());
            state.url = url.clone();
            // The page asks for itself, an allowed script and a blocked tracker.
            let paused = |id: &str, url: &str| {
                json!({"method": "Fetch.requestPaused", "sessionId": session,
                       "params": {"requestId": id, "request": {"url": url, "method": "GET"}}})
            };
            let events = vec![
                paused("fake-request-1", &url),
                paused("fake-request-2", "http://cdn.site.test/app.js"),
                paused("fake-request-3", "http://pixel.ads.test/track.gif"),
            ];
            (Ok(json!({"frameId": "fake-frame-1", "loaderId": "fake-loader-1"})), events)
        }
        "Page.getNavigationHistory" => {
            let entries: Vec<Value> = state
                .history
                .iter()
                .enumerate()
                .map(|(i, u)| json!({"id": i as i64 + 100, "url": u}))
                .collect();
            (Ok(json!({"currentIndex": entries.len() as i64 - 1, "entries": entries})), vec![])
        }
        "Page.navigateToHistoryEntry" => {
            let index = params["entryId"].as_i64().unwrap_or(100) as usize - 100;
            state.url = state.history[index].clone();
            state.history.truncate(index + 1);
            (Ok(json!({})), vec![])
        }
        "Page.captureScreenshot" => {
            let png =
                base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfake-image-not-real");
            (Ok(json!({"data": png})), vec![])
        }
        "Runtime.evaluate" => {
            let expression = params["expression"].as_str().unwrap_or("");
            let value = if expression.contains("found: false") {
                if expression.contains("data-clite-ref=\"9\"") {
                    json!({"found": false})
                } else if expression.contains("data-clite-ref=\"2\"") {
                    json!({"found": true, "type": "password"})
                } else {
                    json!({"found": true, "type": "text"})
                }
            } else if expression == "document.readyState" {
                json!("complete")
            } else if expression == "location.href" {
                json!(state.url)
            } else if expression.contains("data-clite-ref") {
                json!({
                    "url": state.url,
                    "title": "Fake site",
                    "text": PAGE_TEXT,
                    "elements": [
                        {"ref": 1, "tag": "input", "type": "text", "label": "user"},
                        {"ref": 2, "tag": "input", "type": "password", "label": "pass"},
                        {"ref": 3, "tag": "button", "type": "", "label": "Sign in"},
                    ],
                })
            } else {
                return (Err(format!("the fake does not know {expression}")), vec![]);
            };
            (Ok(json!({"result": {"type": "object", "value": value}})), vec![])
        }
        "Target.disposeBrowserContext"
        | "Page.enable"
        | "Fetch.enable"
        | "Fetch.continueRequest"
        | "Fetch.failRequest"
        | "Input.insertText"
        | "Input.dispatchKeyEvent" => (Ok(json!({})), vec![]),
        other => (Err(format!("'{other}' wasn't found")), vec![]),
    }
}

async fn fake_chrome() -> FakeChrome {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(FakeState::default()));
    let shared = state.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = shared.clone();
            tokio::spawn(async move {
                let Ok(socket) = tokio_tungstenite::accept_async(stream).await else { return };
                let (mut sink, mut stream) = socket.split();
                while let Some(Ok(WsMessage::Text(text))) = stream.next().await {
                    let Ok(command) = serde_json::from_str::<Value>(&text) else { continue };
                    state.lock().unwrap().seen.push(command.clone());
                    let method = command["method"].as_str().unwrap_or("");
                    let (outcome, events) = answer(&state, method, &command["params"]);
                    for event in events {
                        let _ = sink.send(WsMessage::text(event.to_string())).await;
                    }
                    let mut reply = match outcome {
                        Ok(result) => json!({"id": command["id"], "result": result}),
                        Err(message) => {
                            json!({"id": command["id"], "error": {"code": -32000, "message": message}})
                        }
                    };
                    if let Some(session) = command.get("sessionId") {
                        reply["sessionId"] = session.clone();
                    }
                    if sink.send(WsMessage::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    FakeChrome { endpoint: format!("ws://{addr}/devtools/browser/fake-browser-not-real"), state }
}

struct FakeUser {
    answer: ApprovalChoice,
    asked: Mutex<Vec<ApprovalRequest>>,
}

impl FakeUser {
    fn answering(answer: ApprovalChoice) -> Arc<FakeUser> {
        Arc::new(FakeUser { answer, asked: Mutex::new(Vec::new()) })
    }
    fn asked(&self) -> Vec<ApprovalRequest> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeUser {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.asked.lock().unwrap().push(request);
        self.answer
    }
}

struct Setup {
    home: tempfile::TempDir,
    chrome: FakeChrome,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl Setup {
    /// A fake Chrome and a home whose config points the tool at it (`extra` is more YAML
    /// under `browser:`). Whatever browser an earlier test left is closed first.
    async fn new(extra: &str) -> Setup {
        let turn = BROWSER_LOCK.lock().await;
        shutdown_browser().await;
        let chrome = fake_chrome().await;
        let home = tempfile::tempdir().unwrap();
        Setup { home, chrome, _turn: turn }.configured(extra)
    }

    fn configured(self, extra: &str) -> Setup {
        // Every action asks here (the prompt is what these tests are about).
        let yaml = format!(
            "approvals:\n  ask: all\nweb:\n  allow_private_urls: true\nbrowser:\n  cdp_url: {}\n  timeout_seconds: 5\n  blocked_domains: [ads.test]\n{extra}",
            self.chrome.endpoint
        );
        std::fs::write(self.home.path().join("config.yaml"), yaml).unwrap();
        self
    }

    fn ctx(&self, mode: PermissionMode, user: &Arc<FakeUser>) -> ToolContext {
        let paths = Paths::at(self.home.path().join("home"));
        let mut ctx = ToolContext::for_test(self.home.path().to_path_buf(), paths);
        ctx.config = Arc::new(Config::load(&self.home.path().join("config.yaml")).unwrap());
        ctx.approver = user.clone() as Arc<dyn Approver>;
        ctx.mode = mode;
        ctx
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Value {
        let out = BrowserTool.call(args, ctx).await;
        serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"))
    }

    async fn done(self) {
        shutdown_browser().await;
    }
}

fn error_of(out: &Value) -> String {
    out.get("error").and_then(Value::as_str).unwrap_or_default().to_string()
}

#[tokio::test]
async fn without_chrome_the_tool_says_so_and_does_not_panic() {
    let _turn = BROWSER_LOCK.lock().await;
    shutdown_browser().await;
    let home = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::for_test(home.path().to_path_buf(), Paths::at(home.path().join("home")));
    ctx.config = Arc::new(config(
        "web:\n  allow_private_urls: true\nbrowser:\n  executable_path: /nonexistent/fake-chrome-not-real\n",
    ));
    for args in [json!({"action": "open", "url": "https://site.test/"}), json!({"action": "read"})] {
        let out: Value = serde_json::from_str(&BrowserTool.call(args, &ctx).await).unwrap();
        assert!(error_of(&out).contains("Chrome"), "{out}");
    }
    // Closing what never opened is not an error.
    let out: Value = serde_json::from_str(&BrowserTool.call(json!({"action": "close"}), &ctx).await).unwrap();
    assert_eq!(out["closed"], false);
}

#[tokio::test]
async fn open_reads_the_page_and_every_request_passes_the_url_check() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = setup.ctx(PermissionMode::Normal, &user);

    let page = setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    assert_eq!(page["url"], "http://site.test/login", "{page}");
    assert_eq!(page["title"], "Fake site");
    assert_eq!(page["text"], "Welcome to the fake site\nSign in below");
    assert_eq!(
        page["elements"],
        json!(["[1] input/text: user", "[2] input/password: pass", "[3] button: Sign in"])
    );
    assert!(user.asked().is_empty(), "reading asks nobody");

    setup.chrome.wait_for("Fetch.continueRequest", 2).await;
    setup.chrome.wait_for("Fetch.failRequest", 1).await;
    let seen = setup.chrome.seen();
    let request_of = |method: &str| -> Vec<String> {
        seen.iter()
            .filter(|m| m["method"] == method)
            .map(|m| m["params"]["requestId"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(request_of("Fetch.continueRequest"), ["fake-request-1", "fake-request-2"]);
    assert_eq!(request_of("Fetch.failRequest"), ["fake-request-3"]);
    let methods = setup.chrome.methods();
    let fetch_enable = methods.iter().position(|m| m == "Fetch.enable").unwrap();
    let navigate = methods.iter().position(|m| m == "Page.navigate").unwrap();
    assert!(fetch_enable < navigate, "interception is on before the first page loads: {methods:?}");

    // The page is kept for the session: read and back reuse it.
    let again = setup.call(&ctx, json!({"action": "read"})).await;
    assert_eq!(again["url"], "http://site.test/login");
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/next"})).await;
    let back = setup.call(&ctx, json!({"action": "back"})).await;
    assert_eq!(back["url"], "http://site.test/login");
    assert_eq!(setup.chrome.methods().iter().filter(|m| *m == "Target.createTarget").count(), 1);

    // A refused address never reaches the browser.
    let refused = setup.call(&ctx, json!({"action": "open", "url": "https://ads.test/"})).await;
    assert!(error_of(&refused).starts_with("Refused: ads.test is in browser.blocked_domains"), "{refused}");
    assert!(!setup.chrome.seen().iter().any(|m| m["params"]["url"] == "https://ads.test/"));

    let closed = setup.call(&ctx, json!({"action": "close"})).await;
    assert_eq!(closed["closed"], true);
    assert!(setup.chrome.methods().contains(&"Target.disposeBrowserContext".to_string()));
    setup.done().await;
}

#[tokio::test]
async fn clicks_typing_and_keys_ask_through_the_gate() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = setup.ctx(PermissionMode::Normal, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;

    let clicked = setup.call(&ctx, json!({"action": "click", "ref": 3})).await;
    assert_eq!(clicked["title"], "Fake site", "{clicked}");
    let typed = setup
        .call(&ctx, json!({"action": "type", "ref": 1, "text": "fake-user-not-real", "submit": true}))
        .await;
    assert_eq!(typed["title"], "Fake site", "{typed}");
    let pressed = setup.call(&ctx, json!({"action": "press", "key": "Tab"})).await;
    assert_eq!(pressed["title"], "Fake site", "{pressed}");

    let asked = user.asked();
    let cards: Vec<&str> = asked.iter().map(|r| r.command.as_str()).collect();
    assert_eq!(
        cards,
        [
            "browser click [3] on site.test",
            "browser type \"fake-user-not-real\" into [1] and submit on site.test",
            "browser press Tab on site.test",
        ]
    );
    assert!(asked.iter().all(|r| r.tool_name == "browser" && r.pattern_keys == [INTERACTIVE_KEY]));
    assert_eq!(asked[1].description, "type into a web page and submit it");

    let seen = setup.chrome.seen();
    let inserted: Vec<&Value> = seen.iter().filter(|m| m["method"] == "Input.insertText").collect();
    assert_eq!(inserted.len(), 1);
    assert_eq!(inserted[0]["params"]["text"], "fake-user-not-real");
    let keys: Vec<(&str, &str)> = seen
        .iter()
        .filter(|m| m["method"] == "Input.dispatchKeyEvent")
        .map(|m| (m["params"]["type"].as_str().unwrap(), m["params"]["key"].as_str().unwrap()))
        .collect();
    assert_eq!(keys, [("keyDown", "Enter"), ("keyUp", "Enter"), ("rawKeyDown", "Tab"), ("keyUp", "Tab")]);
    setup.done().await;
}

#[tokio::test]
async fn a_yes_for_the_session_covers_later_clicks() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Session);
    let ctx = setup.ctx(PermissionMode::Normal, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    setup.call(&ctx, json!({"action": "click", "ref": 3})).await;
    setup.call(&ctx, json!({"action": "click", "text": "Sign in"})).await;
    setup.call(&ctx, json!({"action": "press"})).await;
    assert_eq!(user.asked().len(), 1);
    assert_eq!(setup.chrome.targeted(), 2);
    setup.done().await;
}

#[tokio::test]
async fn plan_mode_reads_but_refuses_to_act() {
    let setup = Setup::new("  interactive_domains: [site.test]\n").await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = setup.ctx(PermissionMode::Plan, &user);
    let page = setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    assert_eq!(page["title"], "Fake site", "{page}");

    for args in [
        json!({"action": "click", "ref": 3}),
        json!({"action": "type", "ref": 1, "text": "x", "submit": true}),
        json!({"action": "press", "key": "Enter"}),
    ] {
        let out = setup.call(&ctx, args).await;
        assert_eq!(error_of(&out), crate::gate::PLAN_REFUSAL, "{out}");
    }
    assert!(user.asked().is_empty());
    assert_eq!(setup.chrome.targeted(), 0);
    assert!(!setup.chrome.methods().iter().any(|m| m.starts_with("Input.")));
    setup.done().await;
}

#[tokio::test]
async fn a_denied_action_is_not_done() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = setup.ctx(PermissionMode::Normal, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    let out = setup.call(&ctx, json!({"action": "click", "ref": 3})).await;
    assert!(error_of(&out).starts_with("The user denied"), "{out}");
    assert_eq!(setup.chrome.targeted(), 0);
    setup.done().await;
}

#[tokio::test]
async fn unattended_runs_act_only_on_interactive_domains() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let mut ctx = setup.ctx(PermissionMode::Normal, &user);
    ctx.platform = "cron".into();
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    let out = setup.call(&ctx, json!({"action": "click", "ref": 3})).await;
    assert!(error_of(&out).contains("there is no one to ask"), "{out}");
    assert_eq!(setup.chrome.targeted(), 0);

    let setup = setup.configured("  interactive_domains: [site.test]\n");
    let mut ctx = setup.ctx(PermissionMode::Normal, &user);
    ctx.platform = "cron".into();
    let out = setup.call(&ctx, json!({"action": "click", "ref": 3})).await;
    assert_eq!(out["title"], "Fake site", "{out}");
    assert_eq!(user.asked().len(), 1, "the listed domain is not asked about");
    setup.done().await;
}

#[tokio::test]
async fn password_fields_are_never_typed_into() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = setup.ctx(PermissionMode::Bypass, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/login"})).await;
    let out = setup.call(&ctx, json!({"action": "type", "ref": 2, "text": "fake-password-not-real"})).await;
    assert_eq!(error_of(&out), "Refused: the agent never types into password fields.");
    assert!(!setup.chrome.methods().contains(&"Input.insertText".to_string()));

    let missing = setup.call(&ctx, json!({"action": "click", "ref": 9})).await;
    assert!(error_of(&missing).contains("element [9] is not on the page"), "{missing}");
    let bad = setup.call(&ctx, json!({"action": "click", "ref": "three"})).await;
    assert_eq!(error_of(&bad), "ref must be an element number");
    let unknown = setup.call(&ctx, json!({"action": "scroll"})).await;
    assert!(error_of(&unknown).starts_with("Unknown action"), "{unknown}");
    setup.done().await;
}

#[tokio::test]
async fn a_screenshot_is_saved_in_the_home_not_the_project() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = setup.ctx(PermissionMode::Plan, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/"})).await;
    let shot = setup.call(&ctx, json!({"action": "screenshot"})).await;
    let path = std::path::PathBuf::from(shot["path"].as_str().unwrap());
    assert!(path.starts_with(ctx.paths.home.join("browser").join("screenshots")), "{shot}");
    assert!(std::fs::read(&path).unwrap().starts_with(b"\x89PNG"));
    assert!(shot["note"].as_str().unwrap().contains("vision_analyze"));
    setup.done().await;
}

#[tokio::test]
async fn a_closed_session_closes_its_own_context() {
    let setup = Setup::new("").await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let ctx = setup.ctx(PermissionMode::Normal, &user);
    setup.call(&ctx, json!({"action": "open", "url": "http://site.test/"})).await;
    close_browser_session("test").await;
    assert!(setup.chrome.methods().contains(&"Target.disposeBrowserContext".to_string()));
    let out = setup.call(&ctx, json!({"action": "close"})).await;
    assert_eq!(out["closed"], false);
    setup.done().await;
}

// ── a real browser ───────────────────────────────────────────────────────────────────────

/// Needs Chrome or Chromium on PATH: `cargo test -p clite-tools real_chrome -- --ignored`.
#[tokio::test]
#[ignore = "needs a real Chrome or Chromium on PATH"]
async fn real_chrome_opens_reads_and_clicks_a_local_page() {
    let _turn = BROWSER_LOCK.lock().await;
    shutdown_browser().await;
    let home = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::for_test(home.path().to_path_buf(), Paths::at(home.path().join("home")));
    ctx.mode = PermissionMode::Bypass;
    let page = "data:text/html,<title>Local</title><p>Hello</p>\
                <button onclick=\"document.querySelector('p').innerText='Clicked'\">Press me</button>";
    let call = |args: Value| {
        let ctx = ctx.clone();
        async move { serde_json::from_str::<Value>(&BrowserTool.call(args, &ctx).await).unwrap() }
    };
    let opened = call(json!({"action": "open", "url": page})).await;
    assert_eq!(opened["title"], "Local", "{opened}");
    assert!(opened["elements"][0].as_str().unwrap().contains("Press me"));
    let clicked = call(json!({"action": "click", "text": "Press me"})).await;
    assert!(clicked["text"].as_str().unwrap().contains("Clicked"), "{clicked}");
    let shot = call(json!({"action": "screenshot"})).await;
    assert!(std::path::Path::new(shot["path"].as_str().unwrap()).is_file());
    shutdown_browser().await;
}
