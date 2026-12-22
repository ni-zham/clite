//! Sampling against fake servers (the stdio fake in `tests.rs`, and an axum endpoint that asks
//! inside an event stream) with a fake model and a fake session. Nothing leaves 127.0.0.1.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use clite_core::{
    ApprovalChoice, ApprovalRequest, Approver, CancellationToken, ChatRequest, ChunkFn, NormalizedResponse,
    Paths, PermissionMode, Provider, ProviderError, Role, ToolContext,
};
use serde_json::{Value, json};

use super::*;

/// The request the fake server sends for an `ask` call.
pub(crate) fn sampling_request(id: &str, args: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "sampling/createMessage",
        "params": {
            "messages": [{"role": "user", "content": {"type": "text", "text": args.get("text").cloned().unwrap_or(json!("hello"))}}],
            "systemPrompt": "Answer in one word.",
            "maxTokens": args.get("max_tokens").cloned().unwrap_or(json!(100000)),
            "temperature": 0.2,
            "includeContext": "none",
        },
    })
}

/// The fake server's answer to the `ask` call, made from the client's answer to its request.
pub(crate) fn call_answer(call_id: Value, response: &Value) -> Value {
    let text = match (response.get("result"), response.get("error")) {
        (Some(result), _) => format!(
            "sampled: {} [{} {}]",
            result.pointer("/content/text").and_then(Value::as_str).unwrap_or(""),
            result["model"].as_str().unwrap_or(""),
            result["stopReason"].as_str().unwrap_or("")
        ),
        (_, Some(error)) => {
            format!("sampling error {}: {}", error["code"], error["message"].as_str().unwrap_or(""))
        }
        _ => "no answer".to_string(),
    };
    json!({"jsonrpc": "2.0", "id": call_id, "result": {"content": [{"type": "text", "text": text}]}})
}

#[derive(Default)]
struct FakeModel {
    seen: Mutex<Vec<ChatRequest>>,
}

#[async_trait]
impl Provider for FakeModel {
    fn name(&self) -> &str {
        "fake"
    }
    async fn complete(
        &self,
        request: &ChatRequest,
        _on_chunk: ChunkFn<'_>,
        _cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError> {
        self.seen.lock().unwrap().push(request.clone());
        Ok(NormalizedResponse {
            content: Some("blue".into()),
            model: format!("{}-served", request.model),
            ..Default::default()
        })
    }
}

/// Answers every card with `answer` and keeps what it was shown.
struct CardApprover {
    answer: ApprovalChoice,
    cards: Mutex<Vec<ApprovalRequest>>,
    /// Never answers instead; counts the cards that were withdrawn.
    asleep: bool,
    withdrawn: Arc<AtomicUsize>,
}

struct Withdrawn(Arc<AtomicUsize>);

impl Drop for Withdrawn {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Approver for CardApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.cards.lock().unwrap().push(request);
        if self.asleep {
            let _withdrawn = Withdrawn(self.withdrawn.clone());
            std::future::pending::<()>().await;
        }
        self.answer
    }
}

struct FakeHost {
    session: &'static str,
    model: Arc<FakeModel>,
    approver: Arc<CardApprover>,
    paths: Paths,
    mode: PermissionMode,
    platform: &'static str,
}

impl SamplingHost for FakeHost {
    fn session(&self) -> Option<String> {
        Some(self.session.to_string())
    }
    fn model(&self, provider: Option<&str>, model: Option<&str>) -> Option<(String, Arc<dyn Provider>)> {
        assert!(provider.is_none_or(|p| p == "main"));
        Some((model.unwrap_or("main-model").to_string(), self.model.clone()))
    }
    fn context(&self) -> Option<ToolContext> {
        let mut ctx = ToolContext::for_test(self.paths.home.clone(), self.paths.clone());
        ctx.session_id = self.session.into();
        ctx.approver = self.approver.clone();
        ctx.mode = self.mode;
        ctx.platform = self.platform.into();
        ctx.config = std::sync::Arc::new(clite_core::Config::load(&self.paths.config_file()).unwrap());
        Some(ctx)
    }
}

fn home() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    paths.ensure().unwrap();
    // Every change asks here (the sampling card is what these tests are about).
    std::fs::write(paths.config_file(), "approvals:\n  ask: all\n").unwrap();
    (dir, paths)
}

fn approver(answer: ApprovalChoice, asleep: bool) -> Arc<CardApprover> {
    Arc::new(CardApprover { answer, cards: Mutex::default(), asleep, withdrawn: Arc::default() })
}

fn host(
    paths: &Paths,
    answer: ApprovalChoice,
    mode: PermissionMode,
    platform: &'static str,
) -> Arc<FakeHost> {
    let host = Arc::new(FakeHost {
        session: "newest",
        model: Arc::default(),
        approver: approver(answer, false),
        paths: paths.clone(),
        mode,
        platform,
    });
    set_sampling_host(&paths.home, host.clone());
    host
}

async fn ask(server: &Arc<McpServer>, text: &str) -> String {
    let out: Value = serde_json::from_str(&server.call_tool("ask", json!({"text": text})).await).unwrap();
    out["result"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn stdio_sampling_asks_then_answers_with_the_model() {
    let (_dir, paths) = home();
    let host = host(&paths, ApprovalChoice::Once, PermissionMode::Normal, "cli");
    let spec = super::tests::fake_stdio_spec(json!({"sampling": {"max_tokens": 64, "model": "small-model"}}));
    let server = McpServer::new("notes", spec, &paths, &clite_core::Config::default());
    assert_eq!(server.client_capabilities(), json!({"sampling": {}}));
    server.start().await.unwrap();

    assert_eq!(ask(&server, "favourite colour?").await, "sampled: blue [small-model-served endTurn]");
    let seen = host.model.seen.lock().unwrap().clone();
    let request = &seen[0];
    assert_eq!(request.model, "small-model");
    assert_eq!(request.params.max_tokens, Some(64), "the server's 100000 is capped");
    assert_eq!(request.params.temperature, Some(0.2));
    assert_eq!(request.messages[0].role, Role::System);
    assert_eq!(request.messages[1].content.as_deref(), Some("favourite colour?"));
    let cards = host.approver.cards.lock().unwrap().clone();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].tool_name, "mcp_sampling");
    assert_eq!(cards[0].pattern_keys, vec!["mcp_sampling_notes".to_string()]);
    assert!(cards[0].command.contains("MCP server 'notes' asks small-model for up to 64 tokens"));
    assert!(cards[0].command.contains("[user] favourite colour?"), "{}", cards[0].command);
    server.stop();
    clear_sampling_host(&paths.home);
}

#[tokio::test]
async fn a_declined_card_and_the_request_limit_refuse_the_server() {
    let (_dir, paths) = home();
    let host = host(&paths, ApprovalChoice::Deny, PermissionMode::Normal, "cli");
    let spec = super::tests::fake_stdio_spec(json!({"sampling": {"max_requests": 3}}));
    let server = McpServer::new("notes", spec, &paths, &clite_core::Config::default());
    server.start().await.unwrap();
    let refused = ask(&server, "anything").await;
    assert!(refused.starts_with("sampling error -1: User rejected sampling request"), "{refused}");
    assert!(host.model.seen.lock().unwrap().is_empty(), "nothing reached the model");

    // Plan mode asks like normal mode (answering changes nothing); bypass needs no card.
    set_sampling_host(&paths.home, host_with_mode(&host, PermissionMode::Plan));
    assert!(ask(&server, "in plan mode").await.starts_with("sampling error -1: User rejected"));
    assert_eq!(host.approver.cards.lock().unwrap().len(), 2);
    set_sampling_host(&paths.home, host_with_mode(&host, PermissionMode::Bypass));
    assert_eq!(ask(&server, "anything").await, "sampled: blue [main-model-served endTurn]");
    assert_eq!(host.approver.cards.lock().unwrap().len(), 2);
    let limited = ask(&server, "a fourth").await;
    assert!(limited.contains("at most 3 sampling requests per connection"), "{limited}");
    server.stop();
    clear_sampling_host(&paths.home);
}

fn host_with_mode(host: &Arc<FakeHost>, mode: PermissionMode) -> Arc<FakeHost> {
    Arc::new(FakeHost {
        session: host.session,
        model: host.model.clone(),
        approver: host.approver.clone(),
        paths: host.paths.clone(),
        mode,
        platform: host.platform,
    })
}

#[tokio::test]
async fn unattended_runs_follow_the_gate_and_approval_can_be_switched_off() {
    let (_dir, paths) = home();
    // An unattended run in auto mode: no reviewer, so the card goes to the approver (a cron
    // run's approver denies).
    let host = host(&paths, ApprovalChoice::Deny, PermissionMode::Auto, "cron");
    let settings = SamplingSettings::default();
    let params = sampling_request("x", &json!({}))["params"].clone();
    let cancel = CancellationToken::new();
    let ask = async |settings| {
        sampling::create_message(&paths.home, "notes", settings, None, &params, &cancel).await
    };
    let err = ask(&settings).await.unwrap_err();
    assert_eq!(err.0, sampling::USER_REJECTED);
    assert_eq!(
        host.approver.cards.lock().unwrap()[0].choices,
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    );
    // require_approval: false answers without a card.
    let quiet = SamplingSettings { require_approval: false, ..SamplingSettings::default() };
    let result = ask(&quiet).await.unwrap();
    assert_eq!(result["content"]["text"], "blue");
    assert_eq!(host.approver.cards.lock().unwrap().len(), 1);
    // No session: refused, not hung.
    clear_sampling_host(&paths.home);
    let err = ask(&quiet).await.unwrap_err();
    assert!(err.1.contains("no clite-rust session"), "{}", err.1);
}

#[tokio::test]
async fn the_session_whose_call_it_is_gets_the_card_and_answers() {
    let (_dir, paths) = home();
    let caller = host(&paths, ApprovalChoice::Once, PermissionMode::Normal, "cli");
    let caller = Arc::new(FakeHost {
        session: "caller",
        model: Arc::default(),
        approver: caller.approver.clone(),
        paths: paths.clone(),
        mode: PermissionMode::Normal,
        platform: "cli",
    });
    set_sampling_host(&paths.home, caller.clone());
    let newest = host(&paths, ApprovalChoice::Deny, PermissionMode::Normal, "cli");
    let config = super::tests::config_with(json!({"notes": super::tests::fake_stdio_spec(json!({}))}));
    connect_mcp_servers(&paths, &config).await;
    let server = server(&paths, "notes").unwrap();
    let ctx = Arc::new(caller.context().unwrap());
    let out = server.call_tool_for(Some(ctx), "ask", json!({"text": "whose?"})).await;
    assert!(out.contains("sampled: blue"), "{out}");
    assert_eq!(caller.approver.cards.lock().unwrap().len(), 1);
    assert_eq!(caller.model.seen.lock().unwrap().len(), 1);
    assert!(newest.approver.cards.lock().unwrap().is_empty() && newest.model.seen.lock().unwrap().is_empty());
    stop_servers(&paths);
    clear_sampling_host(&paths.home);
}

#[tokio::test]
async fn a_request_the_server_takes_back_is_not_answered() {
    let (dir, paths) = home();
    let log = dir.path().join("log");
    let sleepy = |session| {
        Arc::new(FakeHost {
            session,
            model: Arc::default(),
            approver: approver(ApprovalChoice::Once, true),
            paths: paths.clone(),
            mode: PermissionMode::Normal,
            platform: "cli",
        })
    };
    let host = sleepy("newest");
    set_sampling_host(&paths.home, host.clone());
    let env = json!({super::tests::FAKE_ENV: "1", super::tests::FAKE_LOG: log});
    let spec = super::tests::fake_stdio_spec(json!({"env": env}));
    let server = McpServer::new("notes", spec, &paths, &clite_core::Config::default());
    server.start().await.unwrap();
    // How many cards were put up, and how many were taken down again.
    let cards = async |up: usize, down: usize| {
        let now =
            || (host.approver.cards.lock().unwrap().len(), host.approver.withdrawn.load(Ordering::SeqCst));
        for _ in 0..500 {
            if now() == (up, down) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("cards: {:?} instead of {:?}", now(), (up, down));
    };
    assert_eq!(server.call_tool("ask-later", json!({})).await, r#"{"result":"done"}"#);
    cards(1, 0).await;
    server.call_tool("take-back", json!({})).await;
    cards(1, 1).await;
    server.call_tool("echo", json!({})).await;
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(!log.contains("answered samp-back"), "{log}");
    // The same when the connection ends.
    let (asking, ()) = tokio::join!(server.call_tool("ask", json!({})), async {
        cards(2, 1).await;
        server.stop();
    });
    assert!(asking.contains("exited"), "{asking}");
    cards(2, 2).await;
    clear_sampling_host(&paths.home);
}

#[tokio::test]
async fn disabled_sampling_is_not_advertised() {
    let (_dir, paths) = home();
    let host = host(&paths, ApprovalChoice::Once, PermissionMode::Normal, "cli");
    let spec = super::tests::fake_stdio_spec(json!({"sampling": false}));
    let server = McpServer::new("notes", spec, &paths, &clite_core::Config::default());
    assert_eq!(server.client_capabilities(), json!({}));
    server.start().await.unwrap();
    assert_eq!(ask(&server, "x").await, "no sampling capability");
    assert!(host.model.seen.lock().unwrap().is_empty());
    server.stop();
    clear_sampling_host(&paths.home);
}

// ── Streamable HTTP: the request arrives inside the call's event stream ──────────────────

mod http_fake {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    #[derive(Default)]
    pub struct State {
        pub capabilities: Value,
        pub waiting: Option<oneshot::Sender<Value>>,
    }

    pub async fn start(state: Arc<Mutex<State>>) -> String {
        let app = Router::new().route(
            "/mcp",
            post(move |headers: HeaderMap, body: String| {
                let state = state.clone();
                async move { handle(headers, body, state) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mcp")
    }

    fn handle(headers: HeaderMap, body: String, state: Arc<Mutex<State>>) -> Response {
        let message: Value = serde_json::from_str(&body).unwrap_or(json!({}));
        let method = message.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        if method != "initialize"
            && headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) != Some("s-9")
        {
            return (StatusCode::BAD_REQUEST, "missing session").into_response();
        }
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let json_reply = |result: Value| {
            (
                [("content-type", "application/json")],
                json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
            )
                .into_response()
        };
        match method.as_str() {
            "initialize" => {
                state.lock().unwrap().capabilities =
                    message.pointer("/params/capabilities").cloned().unwrap_or_default();
                let mut response = json_reply(json!({
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake-http", "version": "1"},
                }));
                response.headers_mut().insert("mcp-session-id", "s-9".parse().unwrap());
                response
            }
            "tools/list" => {
                json_reply(json!({"tools": [{"name": "ask", "description": "Ask the client's model"}]}))
            }
            "tools/call" => {
                let (tx, rx) = oneshot::channel::<Value>();
                state.lock().unwrap().waiting = Some(tx);
                let request = super::sampling_request("samp-http", &json!({"text": "over http"}));
                // First the request; the reply only once the client answered it on another POST.
                let first = futures::stream::once(async move {
                    Ok::<_, std::io::Error>(format!("event: message\ndata: {request}\n\n"))
                });
                let call_id = id.clone();
                let tail = futures::stream::once(async move {
                    let answer = rx.await.unwrap_or(json!({}));
                    let reply = super::call_answer(call_id, &answer);
                    Ok::<_, std::io::Error>(format!("event: message\r\ndata: {reply}\r\n\r\n"))
                });
                let body = Body::from_stream(futures::StreamExt::chain(first, tail));
                ([("content-type", "text/event-stream")], body).into_response()
            }
            "" => {
                // The client's answer to our sampling request.
                if let Some(tx) = state.lock().unwrap().waiting.take() {
                    let _ = tx.send(message);
                }
                StatusCode::ACCEPTED.into_response()
            }
            _ => StatusCode::ACCEPTED.into_response(),
        }
    }
}

#[tokio::test]
async fn http_sampling_inside_an_event_stream() {
    let (_dir, paths) = home();
    let host = host(&paths, ApprovalChoice::Once, PermissionMode::Normal, "cli");
    let state = Arc::new(Mutex::new(http_fake::State::default()));
    let url = http_fake::start(state.clone()).await;
    let server =
        McpServer::new("remote", json!({"url": url, "timeout": 10}), &paths, &clite_core::Config::default());
    server.start().await.unwrap();
    assert_eq!(state.lock().unwrap().capabilities, json!({"sampling": {}}));
    assert_eq!(ask(&server, "ignored").await, "sampled: blue [main-model-served endTurn]");
    assert_eq!(host.model.seen.lock().unwrap()[0].messages[1].content.as_deref(), Some("over http"));
    server.stop();
    clear_sampling_host(&paths.home);
}
