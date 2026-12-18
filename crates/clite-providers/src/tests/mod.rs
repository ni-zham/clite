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

mod credentials;
mod resolution;
mod streaming;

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
