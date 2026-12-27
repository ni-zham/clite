//! MCP client tests against fake servers: this test binary re-run as a stdio server, and an
//! axum Streamable HTTP endpoint. Nothing here touches the network beyond 127.0.0.1.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use clite_core::{Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use super::*;

pub(crate) const FAKE_ENV: &str = "CLITE_FAKE_MCP";
/// A file the fake stdio server writes down what happens to it in, one line each.
pub(crate) const FAKE_LOG: &str = "CLITE_FAKE_MCP_LOG";
pub(crate) const FAKE_TOKEN: &str = "fake-test-token-not-real";
/// Set for a fake stdio server that also lists its picture tools.
const FAKE_PICTURES: &str = "CLITE_FAKE_MCP_PICTURES";
/// A real 1x1 PNG (70 bytes), as a screenshot tool would send it.
const TINY_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// What the fake server answers to one request (None for a notification).
pub(crate) fn fake_answer(message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {"listChanged": true}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "fake", "version": "1.0"},
        }),
        "tools/list" => match params.get("cursor").and_then(Value::as_str) {
            None => json!({
                "tools": [{"name": "echo", "description": "Echo text back",
                           "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}],
                "nextCursor": "page2",
            }),
            Some(_) => json!({"tools": [
                {"name": "fail", "description": "Always fails"},
                {"name": "hidden.tool", "description": "Excluded by config"},
            ]}),
        },
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match name {
                "echo" => json!({
                    "content": [{"type": "text", "text": args.get("text").and_then(Value::as_str).unwrap_or("")},
                                {"type": "image", "data": "AAAA"}],
                    "structuredContent": {"echoed": args},
                }),
                "fail" => json!({"content": [{"type": "text", "text": "it broke"}], "isError": true}),
                "screenshot" => json!({"content": [
                    {"type": "text", "text": "captured"},
                    {"type": "image", "data": TINY_PNG, "mimeType": "image/png"},
                ]}),
                "broken-screenshot" => json!({"content": [
                    {"type": "text", "text": "screen locked"},
                    {"type": "image", "data": TINY_PNG, "mimeType": "image/png"},
                ], "isError": true}),
                "gallery" => {
                    let count = args.get("count").and_then(Value::as_u64).unwrap_or(1) as usize;
                    let image = json!({"type": "image", "data": TINY_PNG, "mimeType": "image/png"});
                    json!({"content": vec![image; count]})
                }
                "odd-pictures" => json!({"content": [
                    {"type": "image", "data": TINY_PNG, "mimeType": "image/svg+xml"},
                    {"type": "image", "data": "not base64 at all!", "mimeType": "image/png"},
                    {"type": "image", "data": TINY_PNG.trim_end_matches('='), "mimeType": "image/jpg"},
                    {"type": "resource", "resource": {"uri": "shot://1", "mimeType": "image/webp", "blob": TINY_PNG}},
                    {"type": "resource", "resource": {"uri": "note://1", "mimeType": "text/plain", "text": "a note"}},
                    {"type": "audio", "data": TINY_PNG, "mimeType": "audio/wav"},
                ]}),
                "noise" | "helper" | "ask-later" | "take-back" => {
                    json!({"content": [{"type": "text", "text": "done"}]})
                }
                _ => {
                    return Some(
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "no such tool"}}),
                    );
                }
            }
        }
        "resources/list" => {
            json!({"resources": [{"uri": "mem://notes", "name": "notes", "mimeType": "text/plain"}]})
        }
        "resources/read" => json!({"contents": [
            {"uri": params["uri"], "mimeType": "text/plain", "text": "hello from notes"},
            {"uri": params["uri"], "blob": "AAAA", "mimeType": "image/png"},
        ]}),
        "prompts/list" => json!({"prompts": [{
            "name": "Review Code", "description": "Review a file",
            "arguments": [{"name": "path", "required": true}, {"name": "focus"}],
        }]}),
        "prompts/get" => json!({
            "description": "A review",
            "messages": [{"role": "user", "content": {"type": "text", "text": format!("Review {}", params["arguments"])}}],
        }),
        _ => {
            return Some(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
            );
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Entry point of the fake stdio server: this test binary, re-run with `CLITE_FAKE_MCP` set.
#[test]
fn fake_stdio_server_entry() {
    if std::env::var(FAKE_ENV).is_err() {
        return;
    }
    let note = |what: String| {
        if let Ok(path) = std::env::var(FAKE_LOG) {
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            log.write_all(format!("{what}\n").as_bytes()).unwrap();
        }
    };
    note(format!("start {}", std::process::id()));
    eprintln!("fake server starting");
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut helpers = Vec::new();
    let mut ping_sent = false;
    let mut sampling_offered = false;
    let mut asks: std::collections::HashMap<String, Value> = Default::default();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let tool = message.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
        if method == "initialize" {
            sampling_offered = message.pointer("/params/capabilities/sampling").is_some();
        }
        if method == "tools/call" && tool == "ask" {
            // Ask the client's model, then answer the call with what came back.
            let call_id = message["id"].clone();
            if !sampling_offered {
                let text = "no sampling capability";
                let answer = json!({"jsonrpc": "2.0", "id": call_id, "result": {"content": [{"type": "text", "text": text}]}});
                writeln!(out, "{answer}").unwrap();
                out.flush().unwrap();
                continue;
            }
            let sample_id = format!("samp-{}", asks.len() + 1);
            asks.insert(sample_id.clone(), call_id);
            let args = message.pointer("/params/arguments").cloned().unwrap_or(json!({}));
            writeln!(out, "{}", super::sampling_tests::sampling_request(&sample_id, &args)).unwrap();
            out.flush().unwrap();
            continue;
        }
        if method.is_empty()
            && let Some(call_id) = message.get("id").and_then(Value::as_str).and_then(|id| asks.remove(id))
        {
            let answer = super::sampling_tests::call_answer(call_id, &message);
            writeln!(out, "{answer}").unwrap();
            out.flush().unwrap();
            continue;
        }
        if method.starts_with("notifications/") {
            note(format!("{method} {}", message.pointer("/params/requestId").unwrap_or(&Value::Null)));
        }
        if message.get("id").and_then(Value::as_str) == Some("samp-back") {
            note("answered samp-back".into());
        }
        if method == "tools/call" && tool == "ask-later" {
            // Ask the client's model, and do not wait for it.
            let request = super::sampling_tests::sampling_request("samp-back", &json!({}));
            writeln!(out, "{request}").unwrap();
        }
        if method == "tools/call" && tool == "take-back" {
            let params = json!({"requestId": "samp-back"});
            let back = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params});
            writeln!(out, "{back}").unwrap();
        }
        if method == "tools/call" && tool == "silent" {
            note(format!("silent {}", message["id"]));
            continue;
        }
        if method == "tools/call" && tool == "noise" {
            std::io::stderr().write_all(b"\xff\xfe not text\n").unwrap();
            out.write_all(b"\xff\xfe not text\n").unwrap();
        }
        if method == "tools/call" && tool == "helper" {
            helpers.push(std::process::Command::new("sleep").arg("600").spawn().unwrap());
            note(format!("helper {}", helpers[0].id()));
        }
        if method == "tools/call" && tool == "crash" {
            eprintln!("fatal: crash requested");
            std::process::exit(3);
        }
        if method == "tools/call" && tool == "echo" && !ping_sent {
            // A server request mid-call, and a tool-list change the session must not see.
            ping_sent = true;
            writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"})).unwrap();
            writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": "srv-2", "method": "sampling/createMessage"}))
                .unwrap();
            writeln!(out, "{}", json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
                .unwrap();
            writeln!(out, "not json at all").unwrap();
        }
        if method == "tools/list"
            && std::env::var(FAKE_PICTURES).is_ok()
            && message.pointer("/params/cursor").is_some()
        {
            // The second page with the picture tools too.
            let mut answer = fake_answer(&message).unwrap();
            let tools = answer.pointer_mut("/result/tools").and_then(Value::as_array_mut).unwrap();
            for name in ["screenshot", "broken-screenshot", "gallery", "odd-pictures"] {
                tools.push(json!({"name": name, "description": "Sends pictures"}));
            }
            writeln!(out, "{answer}").unwrap();
            out.flush().unwrap();
            continue;
        }
        if message.get("id").and_then(Value::as_str) == Some("srv-1") {
            // the client's answer to our ping: note it on stderr
            eprintln!("ping answered");
            continue;
        }
        if let Some(answer) = fake_answer(&message) {
            writeln!(out, "{answer}").unwrap();
            out.flush().unwrap();
        }
    }
    note("end".into());
    std::process::exit(0);
}

pub(crate) fn fake_stdio_spec(extra: Value) -> Value {
    let exe = std::env::current_exe().unwrap();
    let mut spec = json!({
        "command": exe.to_string_lossy(),
        "args": ["--exact", "mcp::tests::fake_stdio_server_entry", "--nocapture", "--test-threads=1", "-q"],
        "env": {FAKE_ENV: "1"},
        "timeout": 10,
    });
    if let (Some(map), Value::Object(extra)) = (spec.as_object_mut(), extra) {
        map.extend(extra);
    }
    spec
}

pub(crate) fn home() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    paths.ensure().unwrap();
    (dir, paths)
}

pub(crate) fn config_with(servers: Value) -> Config {
    let yaml = serde_yaml::to_string(&json!({"mcp_servers": servers})).unwrap();
    Config::from_yaml(&yaml).unwrap()
}

/// A session at the keyboard that says yes to every approval, so these tests are about the
/// protocol; what the gate asks about is tested in `approval_tests`.
pub(crate) fn ctx(paths: &Paths) -> ToolContext {
    let mut ctx = ToolContext::for_test(paths.home.clone(), paths.clone());
    ctx.approver = Arc::new(clite_core::approval::ApproveAll);
    ctx
}

pub(crate) fn find<'a>(tools: &'a [Arc<dyn Tool>], name: &str) -> &'a Arc<dyn Tool> {
    tools.iter().find(|t| t.name() == name).unwrap_or_else(|| panic!("no tool {name}"))
}

#[test]
fn names_follow_the_python_scheme() {
    assert_eq!(tool_name("files", "read_file"), "mcp_files_read_file");
    assert_eq!(tool_name("my-srv", "a.b c"), "mcp_my_srv_a_b_c");
    let long = tool_name("a_very_long_server_name_for_testing", &"t".repeat(70));
    assert_eq!(long.len(), 63); // as in C-lite: the server part dropped out entirely
    assert!(long.starts_with(&format!("mcp_{}_", "t".repeat(50))), "{long}");
    let server_first = tool_name(&"s".repeat(60), "read");
    assert!(server_first.starts_with("mcp_ssss") && server_first.contains("_read_"), "{server_first}");
    assert_eq!(server_first.len(), 64);
    assert_ne!(tool_name(&"s".repeat(60), "read"), tool_name(&"s".repeat(61), "read"));
    assert_eq!(prompt_slug("My Server", "Review Code!"), "mcp-my-server-review-code");
    let p = McpPrompt {
        server: "s".into(),
        name: "p".into(),
        description: String::new(),
        arguments: vec![json!({"name": "a", "required": true}), json!({"name": "b"})],
    };
    assert_eq!(p.usage(), "a [b]");
    assert_eq!(client::backoff_seconds(1), 5.0);
    assert_eq!(client::backoff_seconds(3), 20.0);
    assert_eq!(client::backoff_seconds(20), 300.0);
}

#[tokio::test]
async fn stdio_server_end_to_end() {
    let (_dir, paths) = home();
    let config = config_with(json!({
        "fake": fake_stdio_spec(json!({"tools": {"exclude": ["hidden.tool"]}})),
        "off": {"command": "does-not-matter", "enabled": false},
    }));
    let connected = connect_mcp_servers(&paths, &config).await;
    assert_eq!(
        connected.get("fake").unwrap(),
        &vec!["mcp_fake_echo", "mcp_fake_fail", "mcp_fake_list_resources", "mcp_fake_read_resource"]
    );
    assert!(!connected.contains_key("off"));
    let tools = mcp_tools(&paths, &config);
    assert_eq!(tools.len(), 4);
    let echo = find(&tools, "mcp_fake_echo");
    assert_eq!(echo.toolset(), "mcp-fake");
    assert_eq!(echo.description(), "[fake] Echo text back");
    assert!(!echo.read_only());
    assert!(find(&tools, "mcp_fake_read_resource").read_only());
    assert!(echo.is_available(&config));

    let out: Value =
        serde_json::from_str(&echo.call(json!({"text": "hi there"}), &ctx(&paths)).await).unwrap();
    assert_eq!(out["result"], "hi there\n[image content omitted]");
    assert_eq!(out["structured"]["echoed"]["text"], "hi there");
    // Inside a turn an image with no type is not attached, and the text says why.
    let turn = turn_ctx(&paths, "call-echo");
    let out: Value = serde_json::from_str(&echo.call(json!({"text": "again"}), &turn).await).unwrap();
    assert_eq!(out["result"], "again\n[image 1: not attached, no image type given]");
    assert!(turn.session_state.take_attached_images("call-echo").is_empty());
    let failed: Value =
        serde_json::from_str(&find(&tools, "mcp_fake_fail").call(json!({}), &ctx(&paths)).await).unwrap();
    assert_eq!(failed["error"], "it broke");
    let listed: Value =
        serde_json::from_str(&find(&tools, "mcp_fake_list_resources").call(json!({}), &ctx(&paths)).await)
            .unwrap();
    assert_eq!(listed["resources"][0]["uri"], "mem://notes");
    let read = find(&tools, "mcp_fake_read_resource");
    let content: Value =
        serde_json::from_str(&read.call(json!({"uri": "mem://notes"}), &ctx(&paths)).await).unwrap();
    assert_eq!(content["contents"][0]["text"], "hello from notes");
    assert_eq!(content["contents"][1]["note"], "non-text content omitted");
    let missing: Value = serde_json::from_str(&read.call(json!({}), &ctx(&paths)).await).unwrap();
    assert!(missing["error"].as_str().unwrap().contains("mcp_fake_list_resources"));

    // The server announced a tool-list change: the session keeps its tools, the flag is kept.
    let snapshot = mcp_servers_snapshot(&paths);
    let fake = snapshot.iter().find(|s| s.name == "fake").unwrap();
    assert!(fake.alive && fake.tools_changed);
    assert_eq!((fake.transport.as_str(), fake.resources, fake.prompts), ("stdio", 1, 1));

    // Prompts as slash commands.
    let commands = mcp_prompt_commands(&paths);
    assert!(commands.contains_key("mcp-fake-review-code"));
    assert_eq!(mcp_prompt_error(&paths, "mcp-fake-review-code"), None);
    let needs = read_mcp_prompt(&paths, "mcp-fake-review-code", "").await;
    assert!(needs.starts_with("/mcp-fake-review-code needs arguments: path focus."), "{needs}");
    let rendered = render_mcp_prompt(&paths, "mcp-fake-review-code", "src/main.rs look at errors").await;
    assert!(rendered.starts_with("[The user invoked the \"mcp-fake-review-code\" prompt"), "{rendered}");
    assert!(rendered.contains("A review"));
    assert!(rendered.contains("\"focus\":\"look at errors\""), "{rendered}");
    assert!(rendered.contains("\"path\":\"src/main.rs\""), "{rendered}");
    assert_eq!(mcp_prompt_catalog(&paths)[0].2, "path [focus]");

    // The next connect sees the change and re-reads the tools; same server, still alive.
    let again = connect_mcp_servers(&paths, &config).await;
    assert_eq!(again["fake"].len(), 4);
    assert!(!mcp_servers_snapshot(&paths)[0].tools_changed);

    // A crash: the call fails with the server's stderr, and the server is down.
    let server = manager::server(&paths, "fake").unwrap();
    let crashed = server.call_tool("crash", json!({})).await;
    assert!(crashed.contains("exited") && crashed.contains("crash requested"), "{crashed}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!server.is_alive());
    assert!(mcp_tools(&paths, &config).is_empty());
    let snapshot = mcp_servers_snapshot(&paths);
    assert!(!snapshot.iter().find(|s| s.name == "fake").unwrap().alive);
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn a_server_that_cannot_start_backs_off() {
    let (_dir, paths) = home();
    let config = config_with(json!({"broken": {"command": "/nonexistent/clite-test-binary"}}));
    let connected = connect_mcp_servers(&paths, &config).await;
    assert!(connected.is_empty());
    let snapshot = mcp_servers_snapshot(&paths);
    assert_eq!(snapshot.len(), 1);
    assert!(!snapshot[0].alive);
    // Still inside the backoff window: not re-dialed.
    assert!(connect_mcp_servers(&paths, &config).await.is_empty());
    let no_command = config_with(json!({"empty": {"args": ["x"]}}));
    let server = McpServer::new("empty", json!({"args": ["x"]}), &paths, &no_command);
    let err = server.start().await.unwrap_err();
    assert_eq!(err.0, "mcp server 'empty' has no command and no url");
}

// ── Streamable HTTP ──────────────────────────────────────────────────────────────────────

mod http_fake {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use serde_json::{Value, json};

    #[derive(Default)]
    pub struct Seen {
        pub methods: Vec<String>,
        pub protocol_headers: Vec<String>,
    }

    pub async fn start(seen: Arc<Mutex<Seen>>) -> String {
        let app = Router::new().route(
            "/mcp",
            post(move |headers: HeaderMap, body: String| {
                let seen = seen.clone();
                async move { handle(headers, body, seen) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mcp")
    }

    fn handle(headers: HeaderMap, body: String, seen: Arc<Mutex<Seen>>) -> Response {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
        if auth != format!("Bearer {}", super::FAKE_TOKEN) {
            return (StatusCode::UNAUTHORIZED, "bad token").into_response();
        }
        let message: Value = serde_json::from_str(&body).unwrap_or(json!({}));
        let method = message.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        {
            let mut s = seen.lock().unwrap();
            s.methods.push(method.clone());
            if let Some(v) = headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok()) {
                s.protocol_headers.push(v.to_string());
            }
        }
        if method != "initialize"
            && headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) != Some("sess-1")
        {
            return (StatusCode::BAD_REQUEST, "missing session").into_response();
        }
        let Some(answer) = super::fake_answer(&message) else {
            return StatusCode::ACCEPTED.into_response();
        };
        let mut response = if method == "tools/call" {
            // Answer calls as a one-event stream.
            ([("content-type", "text/event-stream")], format!("event: message\ndata: {answer}\n\n"))
                .into_response()
        } else {
            ([("content-type", "application/json")], answer.to_string()).into_response()
        };
        if method == "initialize" {
            response.headers_mut().insert("mcp-session-id", "sess-1".parse().unwrap());
        }
        response
    }
}

#[tokio::test]
async fn http_server_end_to_end() {
    let (_dir, paths) = home();
    std::fs::write(paths.env_file(), format!("FAKE_MCP_TOKEN={FAKE_TOKEN}\n")).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(http_fake::Seen::default()));
    let url = http_fake::start(seen.clone()).await;
    let config = config_with(json!({
        "remote": {"url": url, "headers": {"Authorization": "Bearer ${FAKE_MCP_TOKEN}"}, "timeout": 10},
    }));
    let connected = connect_mcp_servers(&paths, &config).await;
    assert_eq!(connected["remote"].len(), 5, "{connected:?}");
    let tools = mcp_tools(&paths, &config);
    let echo = find(&tools, "mcp_remote_echo");
    let out: Value =
        serde_json::from_str(&echo.call(json!({"text": "over http"}), &ctx(&paths)).await).unwrap();
    assert_eq!(out["result"], "over http\n[image content omitted]");
    {
        let s = seen.lock().unwrap();
        assert_eq!(&s.methods[..3], ["initialize", "notifications/initialized", "tools/list"]);
        assert!(s.protocol_headers.iter().all(|v| v == "2025-06-18") && !s.protocol_headers.is_empty());
    }
    let snapshot = mcp_servers_snapshot(&paths);
    assert_eq!(snapshot[0].transport, "http");
    // The resolved token is redacted from what the model reads.
    assert!(!clite_tools::gate::redact(&format!("token {FAKE_TOKEN}")).contains(FAKE_TOKEN));

    // A wrong token: rejected with a hint, and a missing .env variable is named.
    let bad = McpServer::new(
        "bad",
        json!({"url": url, "headers": {"Authorization": "Bearer nope-not-a-token"}}),
        &paths,
        &config,
    );
    let err = bad.start().await.unwrap_err().0;
    assert!(err.contains("rejected the request (401): bad token"), "{err}");
    let unset = McpServer::new(
        "unset",
        json!({"url": url, "headers": {"Authorization": "Bearer ${CLITE_TEST_UNSET_VAR}"}}),
        &paths,
        &config,
    );
    let err = unset.start().await.unwrap_err().0;
    assert!(err.contains("references CLITE_TEST_UNSET_VAR, which is not set in .env"), "{err}");
    // Nothing listens on this port.
    let down =
        McpServer::new("down", json!({"url": "http://127.0.0.1:9/mcp", "timeout": 2}), &paths, &config);
    assert!(down.start().await.unwrap_err().0.contains("is unreachable"));
    manager::stop_servers(&paths);
}

// ── pictures ─────────────────────────────────────────────────────────────────────────────

/// A context inside a turn: the call has an id to attach pictures to. Everything is approved,
/// so these tests are about pictures only, not about the approval gate.
fn turn_ctx(paths: &Paths, call_id: &str) -> ToolContext {
    let mut ctx = ctx(paths);
    ctx.tool_call_id = call_id.into();
    ctx.approver = Arc::new(clite_core::approval::ApproveAll);
    ctx
}

/// The tools of a fake server that also lists the picture tools; `extra` goes into its spec.
async fn picture_tools(paths: &Paths, extra: Value) -> Vec<Arc<dyn Tool>> {
    let mut spec = fake_stdio_spec(json!({"env": {FAKE_ENV: "1", FAKE_PICTURES: "1"}}));
    if let (Some(map), Value::Object(extra)) = (spec.as_object_mut(), extra) {
        map.extend(extra);
    }
    let config = config_with(json!({"pics": spec}));
    let connected = connect_mcp_servers(paths, &config).await;
    assert!(connected["pics"].contains(&"mcp_pics_screenshot".to_string()), "{connected:?}");
    mcp_tools(paths, &config)
}

fn png_part() -> Value {
    json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{TINY_PNG}")}})
}

#[tokio::test]
async fn a_screenshot_reaches_the_model() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({})).await;
    let turn = turn_ctx(&paths, "call-1");
    let out: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_screenshot").call(json!({}), &turn).await).unwrap();
    assert_eq!(out["result"], "captured\n[image 1: image/png, 70 bytes, attached]");
    assert_eq!(turn.session_state.take_attached_images("call-1"), vec![png_part()]);
    assert!(turn.session_state.take_attached_images("call-1").is_empty(), "taken once");

    // An error result still hands its picture over; the error text is as before.
    let turn = turn_ctx(&paths, "call-2");
    let failed: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_broken_screenshot").call(json!({}), &turn).await)
            .unwrap();
    assert_eq!(failed["error"], "screen locked\n[image 1: image/png, 70 bytes, attached]");
    assert_eq!(turn.session_state.take_attached_images("call-2"), vec![png_part()]);
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn pictures_outside_a_turn_are_left_out_as_before() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({})).await;
    // No caller at all.
    let server = manager::server(&paths, "pics").unwrap();
    let out: Value = serde_json::from_str(&server.call_tool("screenshot", json!({})).await).unwrap();
    assert_eq!(out["result"], "captured\n[image content omitted]");
    let read: Value = serde_json::from_str(&server.read_resource("mem://notes").await).unwrap();
    assert_eq!(read["contents"][1]["note"], "non-text content omitted");
    // A caller with no call id has nowhere to put a picture.
    let mut plain = ctx(&paths);
    plain.approver = Arc::new(clite_core::approval::ApproveAll);
    let out: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_screenshot").call(json!({}), &plain).await).unwrap();
    assert_eq!(out["result"], "captured\n[image content omitted]");
    assert!(plain.session_state.take_attached_images("").is_empty());
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn an_image_over_the_limit_is_not_attached() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({"max_image_bytes": 50})).await;
    let turn = turn_ctx(&paths, "call-big");
    let out: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_screenshot").call(json!({}), &turn).await).unwrap();
    assert_eq!(out["result"], "captured\n[image 1: not attached, 70 bytes is over the 50 bytes limit]");
    assert!(turn.session_state.take_attached_images("call-big").is_empty());
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn odd_pictures_get_a_reason_and_resource_images_are_attached() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({})).await;
    let turn = turn_ctx(&paths, "call-odd");
    let out: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_odd_pictures").call(json!({}), &turn).await).unwrap();
    let lines: Vec<&str> = out["result"].as_str().unwrap().lines().collect();
    assert_eq!(
        lines,
        [
            "[image 1: not attached, unsupported type image/svg+xml (png, jpeg, gif and webp are)]",
            "[image 2: not attached, not valid base64]",
            "[image 3: image/jpeg, 70 bytes, attached]",
            "[image 4: image/webp, 70 bytes, attached]",
            "[resource content omitted]",
            "[audio content omitted]",
        ]
    );
    // image/jpg is jpeg, and padding the server left out is put back.
    let attached = turn.session_state.take_attached_images("call-odd");
    let urls: Vec<&str> = attached.iter().map(|p| p["image_url"]["url"].as_str().unwrap()).collect();
    assert_eq!(
        urls,
        [format!("data:image/jpeg;base64,{TINY_PNG}"), format!("data:image/webp;base64,{TINY_PNG}")]
    );
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn at_most_eight_images_per_result() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({})).await;
    let turn = turn_ctx(&paths, "call-many");
    let out: Value =
        serde_json::from_str(&find(&tools, "mcp_pics_gallery").call(json!({"count": 10}), &turn).await)
            .unwrap();
    let lines: Vec<&str> = out["result"].as_str().unwrap().lines().collect();
    assert_eq!(lines.len(), 10);
    assert_eq!(lines[7], "[image 8: image/png, 70 bytes, attached]");
    assert_eq!(lines[8], "[image 9: not attached, more than 8 images in one result]");
    assert_eq!(lines[9], "[image 10: not attached, more than 8 images in one result]");
    assert_eq!(turn.session_state.take_attached_images("call-many").len(), 8);
    manager::stop_servers(&paths);
}

#[tokio::test]
async fn a_resource_image_is_attached_when_read_in_a_turn() {
    let (_dir, paths) = home();
    let tools = picture_tools(&paths, json!({})).await;
    let turn = turn_ctx(&paths, "call-read");
    let read = find(&tools, "mcp_pics_read_resource");
    let content: Value =
        serde_json::from_str(&read.call(json!({"uri": "mem://notes"}), &turn).await).unwrap();
    assert_eq!(content["contents"][0]["text"], "hello from notes");
    assert_eq!(content["contents"][1]["note"], "image attached (image/png, 3 bytes)");
    assert_eq!(content["contents"][1]["mimeType"], "image/png");
    let attached = turn.session_state.take_attached_images("call-read");
    assert_eq!(
        attached,
        vec![json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}})]
    );
    manager::stop_servers(&paths);
}

#[test]
fn stdio_env_resolves_env_references() {
    let (_dir, paths) = home();
    let token = "fake-artex-token-not-real";
    std::fs::write(paths.env_file(), format!("ARTEX_TOKEN={token}\n")).unwrap();
    let config = config_with(json!({}));
    let get = |env: &[(String, String)], k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());

    // A ${NAME} reference is read from .env, even though ARTEX_TOKEN is a scrubbed secret name,
    // because an explicit reference is a deliberate pass of the credential to this server.
    let server = McpServer::new(
        "artex",
        json!({"command": "x", "env": {"ARTEX_URL": "http://artex.internal", "ARTEX_TOKEN": "${ARTEX_TOKEN}"}}),
        &paths,
        &config,
    );
    let env = server.child_env().unwrap();
    assert_eq!(get(&env, "ARTEX_URL").as_deref(), Some("http://artex.internal"));
    assert_eq!(get(&env, "ARTEX_TOKEN").as_deref(), Some(token));
    // The resolved token is redacted from what the model reads.
    assert!(!clite_tools::gate::redact(&format!("token {token}")).contains(token));

    // A plain literal for a scrubbed name has no reference, so it is still dropped.
    let literal = McpServer::new(
        "artex",
        json!({"command": "x", "env": {"ARTEX_TOKEN": "plain-literal"}}),
        &paths,
        &config,
    );
    assert_eq!(get(&literal.child_env().unwrap(), "ARTEX_TOKEN"), None);

    // A missing .env variable is named, not passed as empty.
    let unset = McpServer::new(
        "artex",
        json!({"command": "x", "env": {"ARTEX_TOKEN": "${CLITE_TEST_UNSET_ENV}"}}),
        &paths,
        &config,
    );
    let err = unset.child_env().unwrap_err().0;
    assert!(err.contains("env var 'ARTEX_TOKEN' references CLITE_TEST_UNSET_ENV"), "{err}");
}
