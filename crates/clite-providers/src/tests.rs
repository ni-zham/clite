//! Route resolution and end-to-end streaming against a tiny local HTTP server.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use clite_core::{
    CancellationToken, ChatRequest, Config, FinishReason, Message, Paths, ProviderError, RequestParams,
    StreamChunk, ToolCall, ToolSchema,
};

use super::*;

const KEY_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "FIREWORKS_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "MOONSHOT_API_KEY",
    "NVIDIA_API_KEY",
    "TOGETHER_API_KEY",
    "XAI_API_KEY",
    "ZAI_API_KEY",
];

/// True when this machine's environment already holds a provider key (auto tests then skip).
fn env_has_keys() -> bool {
    KEY_VARS.iter().any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

fn home(env: &str, config: &str) -> (tempfile::TempDir, Paths, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), env).unwrap();
    std::fs::write(dir.path().join("config.yaml"), config).unwrap();
    let paths = Paths::at(dir.path());
    let config = Config::load(&paths.config_file()).unwrap();
    (dir, paths, config)
}

// ── resolution ───────────────────────────────────────────────────────────────────────────

#[test]
fn nothing_configured_explains_what_to_do() {
    if env_has_keys() {
        return;
    }
    let (_d, paths, config) = home("", "");
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("No model provider is configured") && err.contains("--provider mock"), "{err}");
    // Keyless local providers are never picked silently.
    assert!(resolve_route(&paths, &config, None, Some("x")).is_err());
}

#[test]
fn auto_picks_the_first_provider_with_a_key() {
    if env_has_keys() {
        return;
    }
    let (_d, paths, config) = home("OPENROUTER_API_KEY=sk-or-test\n", "");
    let route = resolve_route(&paths, &config, None, Some("vendor/model-x")).unwrap();
    assert_eq!((route.provider.as_str(), route.model.as_str()), ("openrouter", "vendor/model-x"));
    assert_eq!(route.api_mode, "chat_completions");
    // a provider without a default model needs one
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("No model selected for provider 'openrouter'"), "{err}");
}

#[test]
fn config_names_the_provider_and_model() {
    let (_d, paths, config) = home(
        "DEEPSEEK_API_KEY=sk-ds\nOPENROUTER_API_KEY=sk-or\n",
        "model:\n  provider: deepseek\n  default: deepseek-chat\n",
    );
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!(
        route,
        Route {
            provider: "deepseek".into(),
            model: "deepseek-chat".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            api_mode: "chat_completions".into()
        }
    );
}

#[test]
fn short_model_form_in_config() {
    let (_d, paths, config) = home("OPENROUTER_API_KEY=kkkkkkkkkkkk\n", "model: vendor/short-form\n");
    if env_has_keys() {
        return;
    }
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().model, "vendor/short-form");
}

#[test]
fn explicit_arguments_beat_config_and_mock_needs_no_key() {
    let (_d, paths, config) =
        home("DEEPSEEK_API_KEY=sk-ds\n", "model:\n  provider: deepseek\n  default: deepseek-chat\n");
    let route = resolve_route(&paths, &config, Some("mock"), Some("mock-2")).unwrap();
    assert_eq!(
        (route.provider.as_str(), route.model.as_str(), route.api_mode.as_str()),
        ("mock", "mock-2", "mock")
    );
    let route = resolve_route(&paths, &config, Some("mock"), None).unwrap();
    assert_eq!(route, mock_route());
}

#[test]
fn config_for_one_provider_does_not_leak_onto_another() {
    let (_d, paths, config) = home(
        "OPENAI_API_KEY=sk-openai\nCUSTOM_API_KEY=x\n",
        "model:\n  provider: custom\n  default: local-model\n  base_url: http://localhost:8080/v1\n",
    );
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-x")).unwrap();
    assert!(route.base_url.starts_with("https://") || std::env::var("OPENAI_BASE_URL").is_ok());
    assert!(resolve_route(&paths, &config, Some("openai"), None).is_err()); // the config's model is custom's
    let own = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!((own.provider.as_str(), own.base_url.as_str()), ("custom", "http://localhost:8080/v1"));
}

#[test]
fn missing_key_names_the_variable_and_unknown_lists_the_known() {
    let (_d, paths, config) = home("", "model:\n  provider: deepseek\n  default: deepseek-chat\n");
    if std::env::var("DEEPSEEK_API_KEY").is_ok() {
        return;
    }
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("DEEPSEEK_API_KEY") && err.contains("DeepSeek"), "{err}");
    let err = resolve_route(&paths, &config, Some("nope"), None).unwrap_err().to_string();
    assert!(err.contains("Unknown provider 'nope'") && err.contains("openrouter"), "{err}");
}

#[test]
fn a_provider_key_is_not_sent_to_another_host() {
    let (_d, paths, config) = home(
        "OPENROUTER_API_KEY=sk-or\n",
        "model:\n  provider: openrouter\n  default: m\n  base_url: https://evil.example/v1\n",
    );
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("not sent to a different host"), "{err}");
    let (_d, paths, config) = home(
        "OPENROUTER_API_KEY=sk-or\nPROXY_KEY=p\n",
        "model:\n  provider: openrouter\n  default: m\n  base_url: https://proxy.example/v1\n  api_key_env: PROXY_KEY\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().base_url, "https://proxy.example/v1");
}

#[test]
fn anthropic_compatible_proxy_is_detected_by_url() {
    let (_d, paths, config) = home(
        "CUSTOM_API_KEY=k\n",
        "model:\n  provider: custom\n  default: glm\n  base_url: https://api.z.ai/api/anthropic\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().api_mode, "anthropic_messages");
}

#[test]
fn fallback_routes_skip_unusable_entries() {
    if std::env::var("ANTHROPIC_API_KEY").is_ok() {
        return;
    }
    let (_d, paths, config) = home(
        "DEEPSEEK_API_KEY=sk-ds\n",
        "fallback_providers:\n  - {provider: anthropic, model: claude-x}\n  - {provider: deepseek, model: deepseek-chat}\n  - {provider: mock}\n  - {provider: nope}\n",
    );
    let routes: Vec<(String, String)> =
        fallback_routes(&paths, &config).into_iter().map(|r| (r.provider, r.model)).collect();
    assert_eq!(routes, vec![("deepseek".into(), "deepseek-chat".into()), ("mock".into(), "mock-1".into())]);
}

#[test]
fn context_length_ladder() {
    let (_d, _paths, config) = home("", "model:\n  provider: anthropic\n  context_length: 1000\n");
    let route = |p: &str, m: &str| Route {
        provider: p.into(),
        model: m.into(),
        base_url: String::new(),
        api_mode: String::new(),
    };
    assert_eq!(context_length(&config, &route("anthropic", "claude-opus-5-5")), MIN_CONTEXT_LENGTH);
    assert_eq!(context_length(&config, &route("deepseek", "x")), DEFAULT_CONTEXT_LENGTH); // not its config
    let plain = Config::default();
    assert_eq!(context_length(&plain, &route("anthropic", "claude-opus-5-5")), 1_000_000);
    assert_eq!(context_length(&plain, &mock_route()), 32_000);
    assert_eq!(context_length(&plain, &route("openai", "unknown")), DEFAULT_CONTEXT_LENGTH);
    // the cached live catalog
    let (dir, paths, config) = home("", "");
    std::fs::create_dir_all(dir.path().join("cache/models")).unwrap();
    std::fs::write(
        dir.path().join("cache/models/openrouter.json"),
        json!({"fetched_at": 0, "models": [{"id": "v/m", "context_length": 64000, "name": "M"}]}).to_string(),
    )
    .unwrap();
    assert_eq!(context_length(&config, &route("openrouter", "v/m")), 64_000);
    assert_eq!(list_models(&paths, &config, "openrouter"), vec!["v/m"]);
    assert_eq!(list_models(&paths, &config, "groq"), vec!["llama-3.3-70b-versatile"]);
    assert!(list_models(&paths, &config, "nope").is_empty());
}

#[test]
fn listing_providers() {
    let (_d, paths, config) =
        home("DEEPSEEK_API_KEY=k\n", "providers:\n  lab: {base_url: 'http://gpu:1/v1', models: [a, b]}\n");
    let all = list_providers(&paths, &config);
    let ds = all.iter().find(|p| p.name == "deepseek").unwrap();
    assert!(ds.configured);
    let mock = all.iter().find(|p| p.name == "mock").unwrap();
    assert_eq!((mock.default_model.as_str(), mock.configured), ("mock-1", true));
    let lab = all.iter().find(|p| p.name == "lab").unwrap();
    assert_eq!(
        (lab.models.clone(), lab.default_model.as_str()),
        (vec!["a".to_string(), "b".to_string()], "a")
    );
}

#[tokio::test]
async fn build_provider_gives_the_mock_for_the_mock_route() {
    let (_d, paths, config) = home("", "");
    let provider = build_provider(&paths, &config, &mock_route()).unwrap();
    assert_eq!(provider.name(), "mock");
    let request =
        ChatRequest { model: "mock-1".into(), messages: vec![Message::user("hi")], ..Default::default() };
    let r = provider.complete(&request, &|_| {}, &CancellationToken::new()).await.unwrap();
    assert_eq!(r.content.as_deref(), Some("You said: hi"));
}

// ── a tiny HTTP server ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Captured {
    head: String,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    }
    fn path(&self) -> String {
        self.head.lines().next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string()
    }
}

/// What the server answers: a status line + headers, then body pieces sent with pauses.
#[derive(Clone)]
struct Script {
    head: String,
    pieces: Vec<(u64, String)>,
    /// Keep the connection open (silent) after the pieces.
    stall: bool,
}

fn sse_script(events: &[Value], done: bool) -> Script {
    let mut pieces: Vec<(u64, String)> = events.iter().map(|e| (5, format!("data: {e}\n\n"))).collect();
    if done {
        pieces.push((5, "data: [DONE]\n\n".into()));
    }
    Script {
        head: "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".into(),
        pieces,
        stall: false,
    }
}

async fn serve(script: Script) -> (String, std::sync::Arc<Mutex<Vec<Captured>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let script = script.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head, body) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        while buf.len() < pos + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body = serde_json::from_slice(&buf[pos + 4..]).unwrap_or(Value::Null);
                        break (head, body);
                    }
                };
                log.lock().unwrap().push(Captured { head, body });
                let _ = sock.write_all(script.head.as_bytes()).await;
                for (pause, piece) in &script.pieces {
                    tokio::time::sleep(Duration::from_millis(*pause)).await;
                    if sock.write_all(piece.as_bytes()).await.is_err() {
                        return;
                    }
                }
                if script.stall {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), seen)
}

fn local_provider(
    base: &str,
    api_mode: &str,
    key: bool,
) -> (tempfile::TempDir, std::sync::Arc<dyn Provider>, Route) {
    let key_line = if key { "    api_key_env: LOCAL_KEY\n" } else { "" };
    let (dir, paths, config) = home(
        "LOCAL_KEY=sk-local\n",
        &format!(
            "providers:\n  local:\n    base_url: {base}/v1\n    api_mode: {api_mode}\n{key_line}    models: [m-1]\n"
        ),
    );
    let route = resolve_route(&paths, &config, Some("local"), None).unwrap();
    assert_eq!(route.model, "m-1");
    let provider = build_provider(&paths, &config, &route).unwrap();
    (dir, provider, route)
}

fn chat_request(messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        model: "m-1".into(),
        messages,
        tools: vec![ToolSchema {
            name: "terminal".into(),
            description: "run".into(),
            parameters: json!({"type": "object"}),
        }],
        params: RequestParams {
            max_tokens: Some(100),
            temperature: Some(0.2),
            timeout_secs: 5.0,
            ..Default::default()
        },
    }
}

fn history() -> Vec<Message> {
    let mut assistant = Message::assistant("");
    assistant.content = None;
    assistant.tool_calls = vec![ToolCall {
        id: "call_0".into(),
        name: "terminal".into(),
        arguments: "{}".into(),
        cut_off: false,
    }];
    vec![
        Message::system("sys"),
        Message::user("list"),
        assistant,
        Message::tool_result("call_0", "terminal", "a.txt"),
        Message::user("again"),
    ]
}

async fn complete(
    provider: &dyn Provider,
    request: &ChatRequest,
) -> (Result<NormalizedResponse, ProviderError>, Vec<StreamChunk>) {
    let seen = Mutex::new(Vec::new());
    let f = |c: StreamChunk| seen.lock().unwrap().push(c);
    let r = provider.complete(request, &f, &CancellationToken::new()).await;
    (r, seen.into_inner().unwrap())
}

#[tokio::test]
async fn chat_completions_streams_end_to_end() {
    let (base, seen) = serve(sse_script(
        &[
            json!({"model": "m-1-2026", "choices": [{"delta": {"role": "assistant", "reasoning_content": "hmm"}}]}),
            json!({"choices": [{"delta": {"content": "Hello"}}]}),
            json!({"choices": [{"delta": {"content": " there"}}]}),
            // a provider that numbers its calls per response: call_0 is already in the history
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_0", "function": {"name": "terminal", "arguments": "{\"command\""}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ": \"ls\"}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 7}}),
        ],
        true,
    ))
    .await;
    let (_d, provider, _route) = local_provider(&base, "chat_completions", true);
    let (r, chunks) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.content.as_deref(), Some("Hello there"));
    assert_eq!(r.reasoning.as_deref(), Some("hmm"));
    assert_eq!(r.model, "m-1-2026");
    assert_eq!(r.finish_reason, FinishReason::ToolCalls);
    assert_eq!(r.tool_calls.len(), 1);
    assert_ne!(r.tool_calls[0].id, "call_0");
    assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"ls\"}");
    assert_eq!(r.usage.unwrap().prompt_tokens(), 30);
    assert_eq!(chunks[0], StreamChunk::ResponseStart);
    assert!(chunks.contains(&StreamChunk::Text("Hello".into())));
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::ToolCallStart { id, .. } if *id == r.tool_calls[0].id))
    );

    let req = seen.lock().unwrap()[0].clone();
    assert_eq!(req.path(), "/v1/chat/completions");
    assert_eq!(req.header("authorization").as_deref(), Some("Bearer sk-local"));
    assert_eq!(req.body["stream"], true);
    assert_eq!(req.body["stream_options"], json!({"include_usage": true}));
    assert_eq!(req.body["max_tokens"], 100);
    assert_eq!(req.body["temperature"], 0.2);
    assert_eq!(req.body["tools"][0]["function"]["name"], "terminal");
    let messages = req.body["messages"].as_array().unwrap();
    assert_eq!(messages[0], json!({"role": "system", "content": "sys"}));
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_0");
    assert_eq!(
        messages[3],
        json!({"role": "tool", "content": "a.txt", "tool_call_id": "call_0", "name": "terminal"})
    );
}

#[tokio::test]
async fn anthropic_streams_end_to_end() {
    let events = [
        json!({"type": "message_start", "message": {"model": "claude-x", "usage": {"input_tokens": 12, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Done"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    let mut script = sse_script(&[], false);
    script.pieces = events
        .iter()
        .map(|e| (5, format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())))
        .collect();
    let (base, seen) = serve(script).await;
    let (_d, provider, route) = local_provider(&base, "anthropic_messages", true);
    assert_eq!(route.api_mode, "anthropic_messages");
    let (r, _) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.content.as_deref(), Some("Done"));
    assert_eq!(r.reasoning.as_deref(), Some("plan"));
    let u = r.usage.unwrap();
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.cache_write_tokens, u.output_tokens), (12, 100, 5, 3));
    assert_eq!(r.provider_data.as_ref().unwrap()[anthropic::REPLAY_KEY][0]["signature"], "sig");

    // The signed thinking goes back verbatim on the next request.
    let mut next = history();
    next.push(r.to_assistant_message());
    next.push(Message::user("more"));
    let _ = complete(provider.as_ref(), &chat_request(next)).await;
    let captured = seen.lock().unwrap().clone();
    let first = &captured[0];
    assert_eq!(first.path(), "/v1/messages");
    assert_eq!(first.header("x-api-key").as_deref(), Some("sk-local"));
    assert_eq!(first.header("anthropic-version").as_deref(), Some("2023-06-01"));
    assert_eq!(first.body["system"][0]["text"], "sys");
    assert_eq!(first.body["messages"][1]["content"][0]["type"], "tool_use");
    let second = &captured[1];
    let replayed =
        second.body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(replayed["content"][0], json!({"type": "thinking", "thinking": "plan", "signature": "sig"}));
}

#[tokio::test]
async fn http_errors_are_classified() {
    let script = |status: &str, extra: &str, body: &str| Script {
        head: format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        pieces: vec![],
        stall: false,
    };
    let (base, _) = serve(script(
        "429 Too Many Requests",
        "Retry-After: 7\r\n",
        r#"{"error": {"message": "slow down", "type": "rate_limit"}}"#,
    ))
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    match complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err() {
        ProviderError::Http { status, retryable, retry_after, message } => {
            assert_eq!(
                (status, retryable, retry_after, message.as_str()),
                (429, true, Some(7.0), "slow down")
            );
        }
        other => panic!("{other:?}"),
    }
    let (base, _) = serve(script(
        "400 Bad Request",
        "",
        r#"{"error": {"message": "This model's maximum context length is 8192 tokens", "type": "invalid_request_error"}}"#,
    ))
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    assert!(matches!(
        complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err(),
        ProviderError::ContextTooLong(_)
    ));
    let (base, _) = serve(script("401 Unauthorized", "", r#"{"error": {"message": "bad key"}}"#)).await;
    let (_d, provider, _) = local_provider(&base, "anthropic_messages", false);
    assert!(matches!(
        complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err(),
        ProviderError::Http { status: 401, retryable: false, .. }
    ));
}

#[tokio::test]
async fn a_whole_json_answer_is_accepted() {
    let body =
        json!({"model": "m-1", "choices": [{"finish_reason": "stop", "message": {"content": "whole"}}]})
            .to_string();
    let (base, _) = serve(Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
        pieces: vec![],
        stall: false,
    })
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let (r, chunks) = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("whole"));
    assert!(chunks.contains(&StreamChunk::Text("whole".into())));
}

#[tokio::test]
async fn silence_times_out_and_a_cut_stream_is_a_connection_error() {
    let mut stalled = sse_script(&[json!({"choices": [{"delta": {"content": "start"}}]})], false);
    stalled.stall = true;
    let (base, _) = serve(stalled).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let mut request = chat_request(vec![Message::user("hi")]);
    request.params.timeout_secs = 0.3;
    let started = Instant::now();
    let err = complete(provider.as_ref(), &request).await.0.unwrap_err();
    assert!(matches!(&err, ProviderError::Connection(m) if m.contains("no data")), "{err:?}");
    assert!(err.is_retryable());
    assert!(started.elapsed() < Duration::from_secs(3));

    let (base, _) = serve(sse_script(&[json!({"choices": [{"delta": {"content": "half"}}]})], false)).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let err = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err();
    assert!(matches!(err, ProviderError::Connection(_)), "{err:?}");
}

#[tokio::test]
async fn a_cancel_mid_stream_returns_at_once() {
    let mut stalled = sse_script(&[json!({"choices": [{"delta": {"content": "start"}}]})], false);
    stalled.stall = true;
    let (base, _) = serve(stalled).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err =
        provider.complete(&chat_request(vec![Message::user("hi")]), &|_| {}, &cancel).await.unwrap_err();
    assert_eq!(err, ProviderError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_missing_key_fails_at_build_time() {
    let (_d, paths, config) = home(
        "",
        "providers:\n  local:\n    base_url: http://127.0.0.1:9/v1\n    api_key_env: NOT_SET_ANYWHERE_KEY\n",
    );
    let route = Route {
        provider: "local".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1:9/v1".into(),
        api_mode: "chat_completions".into(),
    };
    let err = build_provider(&paths, &config, &route).err().unwrap().to_string();
    assert!(err.contains("NOT_SET_ANYWHERE_KEY"), "{err}");
    let mut bad = route.clone();
    bad.api_mode = "bedrock_converse".into();
    let (_d, paths, config) = home("", "providers:\n  local:\n    base_url: http://127.0.0.1:9/v1\n");
    assert!(build_provider(&paths, &config, &bad).is_err());
}

/// Live check of TLS, proxy and CA handling against a public catalog (no key needed).
/// Run with `cargo test -p clite-providers -- --ignored live_`.
#[tokio::test]
#[ignore]
async fn live_openrouter_catalog() {
    let (_d, paths, config) = home("", "");
    let models = refresh_models(&paths, &config, "openrouter").await.unwrap();
    assert!(models.len() > 10);
    assert_eq!(list_models(&paths, &config, "openrouter"), models);
}

// ── Responses API ───────────────────────────────────────────────────────────────────────

#[test]
fn codex_models_speak_the_responses_api() {
    let (_d, paths, config) = home("OPENAI_API_KEY=fake-test-key-not-real\n", "");
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5-codex")).unwrap();
    assert_eq!(route.api_mode, API_MODE_RESPONSES);
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5-codex-mini")).unwrap();
    assert_eq!(route.api_mode, API_MODE_RESPONSES);
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5.5")).unwrap();
    assert_eq!(route.api_mode, API_MODE_CHAT_COMPLETIONS);
    // config can choose the protocol for any model
    let (_d, paths, config) = home(
        "OPENAI_API_KEY=fake-test-key-not-real\n",
        "model:\n  provider: openai\n  default: gpt-5.5\n  api_mode: responses\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().api_mode, API_MODE_RESPONSES);
}

#[tokio::test]
async fn responses_streams_end_to_end_and_replays_its_output() {
    let events = vec![
        json!({"type": "response.created", "response": {"id": "resp_1", "model": "m-1-2026", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "think"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
               "summary": [{"type": "summary_text", "text": "think"}], "encrypted_content": "sealed"}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1",
               "call_id": "call_r1", "name": "terminal", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"command\": \"ls\"}"}),
        json!({"type": "response.function_call_arguments.done", "output_index": 1, "arguments": "{\"command\": \"ls\"}"}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
               "usage": {"input_tokens": 40, "output_tokens": 9}}}),
    ];
    let (base, seen) = serve(sse_script(&events, false)).await;
    let (_d, provider, route) = local_provider(&base, "responses", true);
    assert_eq!(route.api_mode, "responses");
    let (r, chunks) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.finish_reason, FinishReason::ToolCalls);
    assert_eq!(r.tool_calls[0].id, "call_r1");
    assert_eq!(r.reasoning.as_deref(), Some("think"));
    assert_eq!(r.model, "m-1-2026");
    assert!(chunks.contains(&StreamChunk::Reasoning("think".into())));
    let captured = seen.lock().unwrap()[0].clone();
    assert_eq!(captured.path(), "/v1/responses");
    assert_eq!(captured.header("authorization").as_deref(), Some("Bearer sk-local"));
    assert_eq!(captured.body["store"], false);
    let input = captured.body["input"].as_array().unwrap();
    assert_eq!(
        input[2],
        json!({"type": "function_call", "call_id": "call_0", "name": "terminal", "arguments": "{}"})
    );
    assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_0", "output": "a.txt"}));

    // The next request replays the output items exactly, before the tool result.
    let mut messages = history();
    messages.push(r.to_assistant_message());
    messages.push(Message::tool_result("call_r1", "terminal", "b.txt"));
    let (base2, seen2) = serve(sse_script(
        &[json!({"type": "response.completed", "response": {"status": "completed", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": "Two files."}]}]}})],
        false,
    ))
    .await;
    let (_d2, provider2, _route) = local_provider(&base2, "responses", true);
    let (r2, _) = complete(provider2.as_ref(), &chat_request(messages)).await;
    assert_eq!(r2.unwrap().content.as_deref(), Some("Two files."));
    let body = seen2.lock().unwrap()[0].body.clone();
    let input = body["input"].as_array().unwrap();
    let n = input.len();
    assert_eq!(input[n - 3]["encrypted_content"], "sealed");
    assert_eq!(input[n - 2]["call_id"], "call_r1");
    assert_eq!(
        input[n - 1],
        json!({"type": "function_call_output", "call_id": "call_r1", "output": "b.txt"})
    );
}

// ── pricing from the live catalog ───────────────────────────────────────────────────────

#[tokio::test]
async fn catalog_prices_are_cached_and_used() {
    let catalog = json!({"data": [
        {"id": "vendor/priced", "context_length": 64000,
         "pricing": {"prompt": "0.000002", "completion": "0.000008", "input_cache_read": "0.0000002"}},
        {"id": "vendor/free-form"}
    ]})
    .to_string();
    let script = Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            catalog.len()
        ),
        pieces: vec![(0, catalog)],
        stall: false,
    };
    let (base, _seen) = serve(script).await;
    let (_d, paths, config) =
        home("", &format!("providers:\n  router:\n    base_url: {base}/v1\n    models: [vendor/priced]\n"));
    let ids = refresh_models(&paths, &config, "router").await.unwrap();
    assert_eq!(ids, vec!["vendor/priced", "vendor/free-form"]);
    let p = resolve_model_pricing(&paths, &config, "router", "vendor/priced").unwrap();
    assert_eq!((p.input_cost_per_million, p.output_cost_per_million), (2.0, 8.0));
    assert!((p.cache_read_cost_per_million - 0.2).abs() < 1e-9);
    assert!(resolve_model_pricing(&paths, &config, "router", "vendor/free-form").is_none());
    let usage = clite_core::Usage { input_tokens: 1_000_000, output_tokens: 1_000_000, ..Default::default() };
    assert_eq!(estimate_cost(&paths, &config, "router", "vendor/priced", &usage), Some(10.0));
}

#[tokio::test]
async fn the_catalog_window_is_read_from_nested_and_string_fields() {
    // Packet.ai nests the window under "hai"; some catalogs send numbers as strings.
    let catalog = json!({"data": [
        {"id": "packet/hai-model", "hai": {"context_length": 262144}},
        {"id": "vendor/string-window", "context_window": "200000"},
        {"id": "vendor/top-wins", "context_length": 64000, "hai": {"context_length": 9}},
        {"id": "vendor/zero", "context_length": 0},
        {"id": "vendor/none"}
    ]})
    .to_string();
    let script = Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            catalog.len()
        ),
        pieces: vec![(0, catalog)],
        stall: false,
    };
    let (base, _seen) = serve(script).await;
    let (_d, paths, config) =
        home("", &format!("providers:\n  router:\n    base_url: {base}/v1\n    models: [x]\n"));
    refresh_models(&paths, &config, "router").await.unwrap();
    let route = |m: &str| Route {
        provider: "router".into(),
        model: m.into(),
        base_url: String::new(),
        api_mode: String::new(),
    };
    assert_eq!(context_length(&config, &route("packet/hai-model")), 262_144);
    assert_eq!(context_length(&config, &route("vendor/string-window")), 200_000);
    assert_eq!(context_length(&config, &route("vendor/top-wins")), 64_000);
    // Unknown windows fall back to the 128k default.
    assert_eq!(context_length(&config, &route("vendor/zero")), DEFAULT_CONTEXT_LENGTH);
    assert_eq!(context_length(&config, &route("vendor/none")), DEFAULT_CONTEXT_LENGTH);
    assert_eq!(DEFAULT_CONTEXT_LENGTH, 128_000);
}

// ── OAuth credentials ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_oauth_login_is_the_credential_and_is_refreshed_before_use() {
    use axum::routing::post;
    // The token endpoint: answers every refresh with a new access token.
    let refreshes = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let log = refreshes.clone();
    let app = axum::Router::new().route(
        "/token",
        post(move |body: String| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(body);
                axum::Json(json!({"access_token": "fake-access-new", "expires_in": 3600}))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let (_d, paths, config) = home(
        "",
        &format!(
            "providers:\n  lab:\n    base_url: {base}/v1\n    api_key_env: LAB_KEY_NOT_SET\n    models: [m-1]\n    oauth:\n      flow: device_code\n      client_id: clite-test\n      token_url: {auth_base}/token\n      device_code_url: {auth_base}/device\n      scopes: models offline\n"
        ),
    );
    let profile = get_profile("lab", &config).unwrap();
    assert!(profile.supports_oauth());
    assert_eq!(profile.oauth.as_ref().unwrap().scopes, vec!["models", "offline"]);
    // Not logged in: the error says how to log in.
    let err = resolve_route(&paths, &config, Some("lab"), None).unwrap_err().to_string();
    assert!(err.contains("clite-rust auth login lab"), "{err}");
    assert!(!profile.is_configured(&paths));

    let mut tokens = serde_json::Map::new();
    tokens.insert("access_token".into(), json!("fake-access-old"));
    tokens.insert("refresh_token".into(), json!("fake-refresh"));
    tokens.insert("expires_at".into(), json!(1.0)); // long expired, but refreshable
    oauth::save_provider_tokens(&paths.home, "lab", tokens).unwrap();
    assert!(profile.is_configured(&paths));
    let route = resolve_route(&paths, &config, Some("lab"), None).unwrap();
    let provider = build_provider(&paths, &config, &route).unwrap();
    let (r, _) = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("hi"));
    assert_eq!(seen.lock().unwrap()[0].header("authorization").as_deref(), Some("Bearer fake-access-new"));
    assert!(refreshes.lock().unwrap()[0].contains("grant_type=refresh_token"));
    assert_eq!(oauth::stored_token(&paths.home, "lab"), Some(("fake-access-new".into(), false)));
}

fn fake_aws() -> sigv4::AwsCredentials {
    sigv4::AwsCredentials {
        access_key: "FAKE-ACCESS-ID-NOT-REAL".into(),
        secret_key: "fake-test-secret-not-real".into(),
        region: "us-west-2".into(),
        session_token: Some("fake-session-token-not-real".into()),
    }
}

#[test]
fn bedrock_routes_need_its_endpoint_and_aws_credentials() {
    if ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"].iter().any(|k| std::env::var(k).is_ok()) {
        return; // this machine's own AWS credentials would win over the test's
    }
    let bedrock = "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1";
    let cfg =
        format!("model:\n  provider: bedrock\n  base_url: {bedrock}\n  default: openai.gpt-oss-120b-1:0\n");
    let (_d, paths, config) = home("", &cfg);
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"), "{err}");
    assert!(!get_profile("bedrock", &config).unwrap().is_configured(&paths));

    let env = "AWS_ACCESS_KEY_ID=FAKE-ACCESS-ID-NOT-REAL\nAWS_SECRET_ACCESS_KEY=fake-test-secret-not-real\n";
    let (_d, paths, config) = home(env, &cfg);
    assert!(get_profile("bedrock", &config).unwrap().is_configured(&paths));
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!((route.provider.as_str(), route.api_mode.as_str()), ("bedrock", "chat_completions"));
    let provider = build_provider(&paths, &config, &route).unwrap();
    assert_eq!(provider.name(), "bedrock");

    // Any other endpoint needs the whole credential JSON, named by model.api_key_env.
    let cfg = "model:\n  provider: bedrock\n  base_url: https://proxy.example/openai/v1\n  default: m\n";
    let (_d, paths, config) = home(env, cfg);
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("bedrock-runtime.REGION.amazonaws.com"), "{err}");
    let env = format!("{env}LAB_AWS_JSON={}\n", fake_aws().to_json());
    let (_d, paths, config) = home(&env, &format!("{cfg}  api_key_env: LAB_AWS_JSON\n"));
    assert!(resolve_route(&paths, &config, None, None).is_ok());

    // Signing covers the Chat Completions endpoint only.
    let mut ep = Endpoint::new(get_profile("bedrock", &config).unwrap(), "m", bedrock, &fake_aws().to_json());
    ep.api_mode = API_MODE_RESPONSES.into();
    let Err(err) = HttpProvider::new(ep) else { panic!("responses accepted") };
    assert!(err.to_string().contains("chat_completions endpoint only"), "{err}");
}

#[tokio::test]
async fn bedrock_requests_carry_a_sigv4_signature_over_the_exact_body() {
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "signed"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let creds = fake_aws();
    let profile = get_profile("bedrock", &Config::default()).unwrap();
    let ep = Endpoint::new(profile, "m-1", &format!("{base}/openai/v1"), &creds.to_json());
    let provider = HttpProvider::new(ep).unwrap();
    let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("signed"));

    let got = &seen.lock().unwrap()[0];
    let auth = got.header("authorization").unwrap();
    assert!(!auth.contains("not-real\""), "the credential JSON never becomes a header");
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=FAKE-ACCESS-ID-NOT-REAL/"), "{auth}");
    assert!(auth.contains("/us-west-2/bedrock/aws4_request"), "{auth}");
    assert_eq!(got.header("x-amz-security-token").as_deref(), Some("fake-session-token-not-real"));
    // Recompute the signature from what arrived: the signed headers' values and the body.
    let signed = auth.split("SignedHeaders=").nth(1).unwrap().split(',').next().unwrap();
    let headers: Vec<(String, String)> = signed
        .split(';')
        .filter(|h| !["host", "x-amz-date", "x-amz-security-token"].contains(h))
        .map(|h| (h.to_string(), got.header(h).unwrap()))
        .collect();
    let date = got.header("x-amz-date").unwrap();
    let now = chrono::NaiveDateTime::parse_from_str(&date, "%Y%m%dT%H%M%SZ").unwrap().and_utc();
    let body = serde_json::to_vec(&got.body).unwrap();
    let url = format!("{base}{}", got.path());
    let expected = sigv4::sign("POST", &url, &headers, &body, &creds, "bedrock", now).unwrap();
    assert_eq!(&expected.last().unwrap().1, &auth);
}

/// A throwaway RSA key made for this test run (never stored in the repository), as PKCS#8 PEM.
fn throwaway_rsa_key(dir: &std::path::Path) -> Option<String> {
    let path = dir.join("throwaway.pem");
    let ok = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
        .arg(&path)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| std::fs::read_to_string(&path).ok()).flatten()
}

#[tokio::test]
async fn vertex_trades_a_signed_service_account_jwt_for_a_cached_token() {
    use axum::routing::post;
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    let dir = tempfile::tempdir().unwrap();
    let Some(pem) = throwaway_rsa_key(dir.path()) else {
        eprintln!("skipped: openssl is not available to make a throwaway key");
        return;
    };
    let der: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(der).unwrap()).unwrap();
    let public = pair.public().as_ref().to_vec();

    let exchanges = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = exchanges.clone();
    let app = axum::Router::new().route(
        "/token",
        post(move |body: String| {
            let log = log.clone();
            let public = public.clone();
            async move {
                let form: std::collections::HashMap<String, String> =
                    reqwest::Url::parse(&format!("http://form/?{body}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:jwt-bearer");
                let parts: Vec<&str> = form["assertion"].split('.').collect();
                let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
                let input = format!("{}.{}", parts[0], parts[1]);
                ring::signature::UnparsedPublicKey::new(
                    &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                    &public,
                )
                .verify(input.as_bytes(), &signature)
                .expect("the assertion is signed with the service account's key");
                let header: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
                let claims: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
                log.lock().unwrap().push(json!({"header": header, "claims": claims}));
                axum::Json(
                    json!({"access_token": "fake-vertex-token", "expires_in": 3600, "token_type": "Bearer"}),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://127.0.0.1:{}/token", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "from vertex"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key_id": "fake-key-id",
        "private_key": pem,
        "token_uri": vertex::TOKEN_URL,
    })
    .to_string();
    let profile = get_profile("vertex", &Config::default()).unwrap();
    let mut ep = Endpoint::new(profile, "google/gemini-3-flash", &base, &account);
    ep.token_url = Some(token_url);
    let provider = HttpProvider::new(ep).unwrap();
    for _ in 0..2 {
        let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
        assert_eq!(r.unwrap().content.as_deref(), Some("from vertex"));
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for got in seen.iter() {
        assert_eq!(got.header("authorization").as_deref(), Some("Bearer fake-vertex-token"));
    }
    let exchanges = exchanges.lock().unwrap();
    assert_eq!(exchanges.len(), 1, "the token is reused until it nears expiry");
    let (header, claims) = (&exchanges[0]["header"], &exchanges[0]["claims"]);
    assert_eq!(header, &json!({"alg": "RS256", "typ": "JWT", "kid": "fake-key-id"}));
    assert_eq!(claims["iss"], "bot@fake-project.iam.gserviceaccount.com");
    assert_eq!(claims["aud"], vertex::TOKEN_URL);
    assert_eq!(claims["scope"], vertex::SCOPE);
    assert_eq!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(), 3600);
}

#[tokio::test]
async fn a_refused_vertex_exchange_says_one_thing_and_leaks_nothing() {
    use axum::routing::post;
    let app = axum::Router::new().route(
        "/token",
        post(|| async {
            (axum::http::StatusCode::BAD_REQUEST, "invalid_grant: echoing fake-test-key-not-real")
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://127.0.0.1:{}/token", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dir = tempfile::tempdir().unwrap();
    let Some(pem) = throwaway_rsa_key(dir.path()) else { return };
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key": pem,
        "token_uri": vertex::TOKEN_URL,
    })
    .to_string();
    let mut ep = Endpoint::new(
        get_profile("vertex", &Config::default()).unwrap(),
        "m",
        "http://127.0.0.1:9",
        &account,
    );
    ep.token_url = Some(token_url);
    let provider = HttpProvider::new(ep).unwrap();
    let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
    let err = r.unwrap_err().to_string();
    assert!(err.contains(vertex::EXCHANGE_FAILED), "{err}");
    assert!(!err.contains("fake-test-key") && !err.contains("PRIVATE KEY"), "{err}");
}

#[test]
fn vertex_routes_check_the_endpoint_and_the_account() {
    if std::env::var("GOOGLE_SERVICE_ACCOUNT_JSON").is_ok() {
        return;
    }
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key": "fake-test-key-not-real",
        "token_uri": vertex::TOKEN_URL,
    });
    let env = format!("GOOGLE_SERVICE_ACCOUNT_JSON='{account}'\n");
    let good =
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/openapi";
    let (_d, paths, config) = home(
        &env,
        &format!("model:\n  provider: vertex\n  base_url: {good}\n  default: google/gemini-3-flash\n"),
    );
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!(route.provider, "vertex");
    assert!(get_profile("vertex", &config).unwrap().is_configured(&paths));
    let (_d, paths, config) =
        home(&env, "model:\n  provider: vertex\n  base_url: https://proxy.example/v1\n  default: m\n");
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("Vertex regional"), "{err}");
    let (_d, paths, config) =
        home("", &format!("model:\n  provider: vertex\n  base_url: {good}\n  default: m\n"));
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("GOOGLE_SERVICE_ACCOUNT_JSON"), "{err}");
}
