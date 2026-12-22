//! End-to-end tests: the server driven by C-lite's own MCP client over stdio (this test
//! binary runs itself as the server) and over HTTP (a local listener), with the offline mock
//! provider. Nothing here touches the network beyond 127.0.0.1.

use std::sync::Arc;
use std::time::Duration;

use clite_core::{Config, Paths};
use clite_ext::mcp::McpServer;
use serde_json::{Value, json};

use crate::protocol;
use crate::service::McpService;
use crate::settings::{McpSettings, Overrides};

const SERVE_ENV: &str = "CLITE_FAKE_MCP_SERVE_HOME";
const TOKEN_ENV: &str = "CLITE_TEST_MCP_TOKEN";
const TOKEN: &str = "fake-test-token-not-real-0123456789abcdef";
const QUIET: &str = "memory:\n  memory_enabled: false\n  user_profile_enabled: false\n";

fn home() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    std::fs::write(paths.config_file(), QUIET).unwrap();
    let skill = paths.skills_dir().join("tidy-notes");
    std::fs::create_dir_all(skill.join("references")).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy-notes\ndescription: Tidy meeting notes into a short summary.\n---\n\n# Tidy notes\n\nKeep it short.\n",
    )
    .unwrap();
    std::fs::write(skill.join("references/style.md"), "Use bullet points.\n").unwrap();
    (dir, paths)
}

fn service_at(paths: &Paths, settings: McpSettings) -> Arc<McpService> {
    let config = Config::load(&paths.config_file()).unwrap();
    McpService::with(paths.clone(), paths.home.clone(), config, settings, None, Some("mock".into()), None)
}

fn structured(result: &Value) -> Value {
    result["structuredContent"].clone()
}

// ── settings ─────────────────────────────────────────────────────────────────────────────

#[test]
fn settings_defaults_overrides_and_checks() {
    let s = McpSettings::from_config(&Config::default(), &Overrides::default()).unwrap();
    assert_eq!(s, McpSettings::default());
    assert_eq!((s.transport.as_str(), s.port, s.http_path.as_str()), ("stdio", 8766, "/mcp"));

    let config = Config::from_yaml("mcp_server:\n  timeout: 12\n  port: 9000\n  max_sessions: 3\n").unwrap();
    let overrides = Overrides { transport: Some("http".into()), port: Some(9100), ..Default::default() };
    let s = McpSettings::from_config(&config, &overrides).unwrap();
    assert_eq!((s.transport.as_str(), s.timeout, s.port, s.max_sessions), ("http", 12.0, 9100, 3));

    let bad = Config::from_yaml(
        "mcp_server:\n  http_path: mcp/\n  timeout: 0\n  auth_token_env: 1BAD\n  max_sessions: 0\n  colour: red\n",
    )
    .unwrap();
    let err = McpSettings::from_config(&bad, &Overrides::default()).unwrap_err();
    assert!(err.starts_with("Invalid MCP server settings: "), "{err}");
    for part in ["http_path", "timeout", "auth_token_env", "max_sessions", "colour: unknown setting"] {
        assert!(err.contains(part), "{part} missing in {err}");
    }
    let err = McpSettings::from_config(
        &Config::default(),
        &Overrides { transport: Some("ws".into()), port: Some(70_000), ..Default::default() },
    )
    .unwrap_err();
    assert!(err.contains("transport") && err.contains("port"), "{err}");
}

// ── protocol, in process ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn chat_sessions_validation_and_timeouts() {
    let (_dir, paths) = home();
    let settings = McpSettings { max_sessions: 1, timeout: 0.5, cancel_grace: 2.0, ..Default::default() };
    let service = service_at(&paths, settings);

    let first = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hello"})).await;
    assert_eq!(first["isError"], false, "{first}");
    let chat = structured(&first);
    assert_eq!(chat["response"], "You said: hello");
    assert_eq!(chat["completed"], true);
    assert_eq!(chat["interrupted"], false);
    assert!(chat["error"].is_null());
    let session = chat["session_id"].as_str().unwrap().to_string();
    // The text content is the same JSON.
    let text: Value = serde_json::from_str(first["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, chat);

    // Continue the session: the agent sees the earlier turn.
    let again =
        protocol::call_tool(&service, "clite_chat", &json!({"prompt": "again", "session_id": session})).await;
    assert_eq!(structured(&again)["session_id"], json!(session), "{again}");

    // A session this server never issued.
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "x", "session_id": "nope"})).await;
    assert_eq!(r["isError"], true);
    assert_eq!(structured(&r)["error"], "Unknown session_id; use one returned by this MCP server");

    // max_sessions 1: a new session pushes the old one out.
    let other = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "fresh"})).await;
    assert_ne!(structured(&other)["session_id"], json!(session));
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "x", "session_id": session})).await;
    assert_eq!(r["isError"], true, "{r}");

    // Argument checks.
    for (args, needle) in [
        (json!({"prompt": "   "}), "prompt must not be blank"),
        (json!({"prompt": ""}), "at least 1"),
        (json!({}), "prompt: field required"),
        (json!({"prompt": "x", "colour": "red"}), "colour: extra inputs are not permitted"),
        (json!({"prompt": 5}), "valid string"),
    ] {
        let r = protocol::call_tool(&service, "clite_chat", &args).await;
        assert_eq!(r["isError"], true);
        let error = structured(&r)["error"].as_str().unwrap().to_string();
        assert!(error.contains(needle), "{needle} not in {error}");
    }
    let r = protocol::call_tool(&service, "nope", &json!({})).await;
    assert_eq!(structured(&r)["error"], "Unknown tool: nope");

    // A chat past its timeout is interrupted and reported as such.
    let started = std::time::Instant::now();
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "!sleep 20"})).await;
    assert_eq!(structured(&r)["error"], "C-lite chat exceeded its configured timeout", "{r}");
    assert!(started.elapsed() < Duration::from_secs(10));
    // The next chat runs normally.
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "after"})).await;
    assert_eq!(structured(&r)["response"], "You said: after");

    // A background process a chat started does not outlive the chat.
    let work = tempfile::tempdir().unwrap();
    let config = Config::load(&paths.config_file()).unwrap();
    let service = McpService::with(
        paths.clone(),
        work.path().to_path_buf(),
        config,
        McpSettings::default(),
        None,
        Some("mock".into()),
        None,
    );
    let r = protocol::call_tool(
        &service,
        "clite_chat",
        &json!({"prompt": r#"!terminal {"command": "sleep 1; touch survived", "background": true}"#}),
    )
    .await;
    let chat = structured(&r);
    assert!(chat["response"].as_str().unwrap().contains("process_id"), "{chat}");
    let session = chat["session_id"].as_str().unwrap();
    assert!(clite_tools::tools::process::list(Some(session)).is_empty(), "it is still listed");
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(!work.path().join("survived").exists(), "the background process outlived the chat");
}

#[tokio::test]
async fn skills_resources_and_prompts() {
    let (_dir, paths) = home();
    let service = service_at(&paths, McpSettings::default());

    let r = protocol::call_tool(&service, "clite_skills_search", &json!({"query": "meeting notes"})).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(structured(&r)["skills"][0]["name"], "tidy-notes");
    let r = protocol::call_tool(&service, "clite_skills_search", &json!({"limit": 99})).await;
    assert!(structured(&r)["error"].as_str().unwrap().contains("limit"));

    let r = protocol::call_tool(&service, "clite_skill_read", &json!({"name": "tidy-notes"})).await;
    assert!(structured(&r)["content"].as_str().unwrap().contains("Keep it short."), "{r}");
    let r = protocol::call_tool(
        &service,
        "clite_skill_read",
        &json!({"name": "tidy-notes", "file_path": "references/style.md"}),
    )
    .await;
    assert_eq!(structured(&r)["content"], "Use bullet points.\n");
    let r = protocol::call_tool(&service, "clite_skill_read", &json!({"name": "missing"})).await;
    assert_eq!(structured(&r)["error"], "Skill 'missing' is not available to this MCP server");

    let catalog = protocol::read_resource(&service, "clite://skills/catalog").await.unwrap();
    let text: Value = serde_json::from_str(catalog["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["skills"][0]["name"], "tidy-notes");
    let file =
        protocol::read_resource(&service, "clite://skills/tidy-notes/references%2Fstyle.md").await.unwrap();
    assert!(file["contents"][0]["text"].as_str().unwrap().contains("bullet points"));
    let skill = protocol::read_resource(&service, "clite://skills/tidy-notes/SKILL.md").await.unwrap();
    assert!(skill["contents"][0]["text"].as_str().unwrap().contains("skill_dir"));
    assert_eq!(
        protocol::read_resource(&service, "clite://skills/tidy-notes").await.unwrap_err(),
        "Skill URI requires a name and file path"
    );
    assert_eq!(
        protocol::read_resource(&service, "https://example.invalid/x").await.unwrap_err(),
        "Unknown C-lite resource URI"
    );

    let prompt =
        protocol::get_prompt(&service, "clite_task", &json!({"task": "Tidy these", "skill": "tidy-notes"}))
            .await
            .unwrap();
    let text = prompt["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(text.starts_with("Use C-lite's clite_chat tool to perform this task:\n\nTidy these"));
    assert!(text.contains("Skill instructions:\n"));
    assert!(protocol::get_prompt(&service, "clite_task", &json!({})).await.unwrap_err().contains("task"));
    assert_eq!(
        protocol::get_prompt(&service, "other", &json!({})).await.unwrap_err(),
        "Unknown C-lite prompt"
    );

    let reply =
        protocol::handle(&service, json!({"jsonrpc": "2.0", "id": 7, "method": "nope"})).await.unwrap();
    assert_eq!(reply["error"]["code"], protocol::METHOD_NOT_FOUND);
    assert!(
        protocol::handle(&service, json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await
            .is_none()
    );
    let init = protocol::handle(
        &service,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
    )
    .await
    .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "c-lite");
}

// ── stdio, end to end ────────────────────────────────────────────────────────────────────

/// Not a test of its own: the stdio test runs this binary with only this entry selected and
/// `CLITE_FAKE_MCP_SERVE_HOME` set, making it the server.
#[test]
fn stdio_server_entry() {
    let Ok(home) = std::env::var(SERVE_ENV) else { return };
    let paths = Paths::at(std::path::PathBuf::from(home));
    let service = service_at(&paths, McpSettings::default());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(crate::stdio::serve_stdio(service)).unwrap();
}

fn client_config() -> Config {
    Config::default()
}

#[tokio::test]
async fn stdio_end_to_end_with_the_clite_client() {
    let (_dir, paths) = home();
    let (_client_dir, client_paths) = {
        let dir = tempfile::tempdir().unwrap();
        let p = Paths::at(dir.path().join("client"));
        p.ensure().unwrap();
        (dir, p)
    };
    let exe = std::env::current_exe().unwrap();
    let spec = json!({
        "command": exe.to_string_lossy(),
        "args": ["--exact", "tests::stdio_server_entry", "--nocapture", "--test-threads=1", "-q"],
        "env": {SERVE_ENV: paths.home.to_string_lossy()},
        "timeout": 30,
    });
    let client = McpServer::new("clite", spec, &client_paths, &client_config());
    client.start().await.unwrap();
    assert_eq!(client.server_info()["name"], "c-lite");
    let names: Vec<String> = client.tools().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["clite_chat", "clite_skills_search", "clite_skill_read"]);
    assert_eq!(client.resources().len(), 1);
    assert_eq!(client.prompts()[0].name, "clite_task");

    let out = client.call_tool("clite_chat", json!({"prompt": "hello over stdio"})).await;
    let chat: Value = serde_json::from_str(&out).unwrap();
    let result = if chat.get("result").is_some() { chat["result"].clone() } else { chat.clone() };
    let text = result.to_string();
    assert!(text.contains("You said: hello over stdio"), "{out}");

    let out = client.call_tool("clite_chat", json!({"prompt": "x", "session_id": "nope"})).await;
    assert!(out.contains("Unknown session_id"), "{out}");

    let out = client.read_resource("clite://skills/catalog").await;
    assert!(out.contains("tidy-notes"), "{out}");
    let out =
        client.read_prompt("clite_task", serde_json::Map::from_iter([("task".into(), json!("Do it"))])).await;
    assert!(out.contains("Do it"), "{out}");
    client.stop();
}

// ── HTTP, end to end ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn http_end_to_end_auth_and_sessions() {
    let (_dir, paths) = home();
    std::fs::write(paths.env_file(), format!("{TOKEN_ENV}={TOKEN}\n")).unwrap();
    let settings = McpSettings { auth_token_env: TOKEN_ENV.into(), ..Default::default() };
    let service = service_at(&paths, settings.clone());

    // A short token is refused before anything listens.
    let short =
        service_at(&paths, McpSettings { auth_token_env: "CLITE_TEST_MCP_NO_TOKEN".into(), ..settings });
    assert!(crate::http::load_token(&short).unwrap_err().contains("at least 32 characters"));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(crate::http::serve_http(service, listener));
    let url = format!("http://127.0.0.1:{port}/mcp");

    let client_dir = tempfile::tempdir().unwrap();
    let client_paths = Paths::at(client_dir.path().join("client"));
    client_paths.ensure().unwrap();
    let spec = json!({"url": url, "headers": {"Authorization": format!("Bearer {TOKEN}")}, "timeout": 30});
    let client = McpServer::new("clite", spec, &client_paths, &client_config());
    client.start().await.unwrap();
    assert_eq!(client.tools().len(), 3);
    let out = client.call_tool("clite_chat", json!({"prompt": "hello over http"})).await;
    assert!(out.contains("You said: hello over http"), "{out}");
    let out = client.call_tool("clite_skills_search", json!({"query": "notes"})).await;
    assert!(out.contains("tidy-notes"), "{out}");

    let http = reqwest::Client::new();
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});
    let post = |auth: Option<&str>| {
        let mut request = http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        request
    };
    let bearer = format!("Bearer {TOKEN}");

    // Authentication.
    let r = post(None).json(&init).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.headers()["www-authenticate"], "Bearer");
    let r = post(Some("Bearer fake-test-token-not-real-but-wrong-000000")).json(&init).send().await.unwrap();
    assert_eq!(r.status(), 401);

    // DNS rebinding protection.
    let r = post(Some(&bearer)).header("Host", "evil.example:80").json(&init).send().await.unwrap();
    assert_eq!(r.status(), 421);
    let r = post(Some(&bearer)).header("Origin", "http://evil.example").json(&init).send().await.unwrap();
    assert_eq!(r.status(), 403);

    // Sessions.
    let r = post(Some(&bearer)).json(&init).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let session = r.headers()["mcp-session-id"].to_str().unwrap().to_string();
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["result"]["serverInfo"]["name"], "c-lite");
    let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
    assert_eq!(post(Some(&bearer)).json(&ping).send().await.unwrap().status(), 400);
    let r = post(Some(&bearer)).header("Mcp-Session-Id", "unknown").json(&ping).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = post(Some(&bearer)).header("Mcp-Session-Id", &session).json(&ping).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let r = post(Some(&bearer)).header("Mcp-Session-Id", &session).json(&note).send().await.unwrap();
    assert_eq!(r.status(), 202);
    let r = http.get(&url).header("Authorization", &bearer).send().await.unwrap();
    assert_eq!(r.status(), 405);
    let r = http.post(&url).header("Authorization", &bearer).body("{}").send().await.unwrap();
    assert_eq!(r.status(), 415);
    let r = http
        .delete(&url)
        .header("Authorization", &bearer)
        .header("Mcp-Session-Id", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = post(Some(&bearer)).header("Mcp-Session-Id", &session).json(&ping).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = http
        .post(format!("http://127.0.0.1:{port}/other"))
        .header("Authorization", &bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    client.stop();
}

// ── worker processes ─────────────────────────────────────────────────────────────────────

const WORKER_ENV: &str = "CLITE_FAKE_MCP_WORKER";

/// Not a test of its own: a worker test runs this binary with only this entry selected and
/// `CLITE_FAKE_MCP_WORKER` set, making it a chat's worker process.
#[test]
fn worker_entry() {
    if std::env::var(WORKER_ENV).is_err() {
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(crate::worker::run(
        tokio::io::stdin(),
        std::io::stdout(),
        clite_core::process::stop_requested(),
    ))
    .unwrap();
}

fn worker_command() -> crate::service::WorkerCommand {
    crate::service::WorkerCommand {
        program: std::env::current_exe().unwrap(),
        args: ["--exact", "tests::worker_entry", "--nocapture", "--test-threads=1", "-q"]
            .map(str::to_string)
            .to_vec(),
        env: vec![(WORKER_ENV.into(), "1".into())],
    }
}

fn worker_service(paths: &Paths, settings: McpSettings) -> Arc<McpService> {
    let service = service_at(paths, settings);
    service.set_worker(worker_command());
    service
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // A zombie still answers signal 0; on Linux its state says it is gone.
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && stat.rfind(')').is_some_and(|i| stat[i + 1..].trim_start().starts_with('Z'))
    {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[tokio::test]
async fn chats_run_in_worker_processes() {
    let (_dir, paths) = home();
    let service = worker_service(&paths, McpSettings { timeout: 60.0, ..Default::default() });

    let first = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hello worker"})).await;
    assert_eq!(first["isError"], false, "{first}");
    let chat = structured(&first);
    assert_eq!(chat["response"], "You said: hello worker");
    assert_eq!(chat["completed"], true);
    let session = chat["session_id"].as_str().unwrap().to_string();
    assert!(!session.is_empty());
    // The worker told the server which tools its session has.
    let tools = service.worker_tools();
    assert!(tools.contains("terminal") && tools.contains("skills_list"), "{tools:?}");

    // The next chat runs in a fresh worker that resumes the same session.
    let again =
        protocol::call_tool(&service, "clite_chat", &json!({"prompt": "again", "session_id": session})).await;
    assert_eq!(structured(&again)["session_id"], json!(session), "{again}");
    let db = clite_state::SessionDb::open(&paths.state_db()).unwrap();
    assert_eq!(db.count_messages(&session).unwrap(), 4);

    // The worker is not this process: the file tools read its own /proc/self.
    #[cfg(target_os = "linux")]
    {
        let r = protocol::call_tool(
            &service,
            "clite_chat",
            &json!({"prompt": r#"!read_file {"path": "/proc/self/status"}"#}),
        )
        .await;
        let text = structured(&r)["response"].as_str().unwrap().to_string();
        let pid = text
            .lines()
            .find_map(|l| l.split("Pid:").nth(1).filter(|_| !l.contains("PPid") && !l.contains("TracerPid")))
            .map(|p| p.trim().to_string())
            .unwrap_or_else(|| panic!("no Pid line in {text}"));
        assert_ne!(pid, std::process::id().to_string(), "{text}");
    }

    // A session this server never issued is refused before any worker starts.
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "x", "session_id": "nope"})).await;
    assert_eq!(structured(&r)["error"], "Unknown session_id; use one returned by this MCP server");
}

#[tokio::test]
async fn a_worker_is_stopped_on_timeout_and_on_cancel() {
    let (_dir, paths) = home();
    let settings = McpSettings { timeout: 1.5, cancel_grace: 1.0, ..Default::default() };
    let service = worker_service(&paths, settings);

    let started = std::time::Instant::now();
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "!sleep 30"})).await;
    assert_eq!(structured(&r)["error"], "C-lite chat exceeded its configured timeout", "{r}");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());

    // Cancelled from outside: the chat ends interrupted, soon.
    let chat = {
        let service = service.clone();
        tokio::spawn(async move { service.chat("!sleep 30".into(), None).await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    let started = std::time::Instant::now();
    service.interrupt();
    let turn = chat.await.unwrap().unwrap();
    assert!(turn.report.interrupted, "{turn:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

    // The next chat still runs.
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "after"})).await;
    assert_eq!(structured(&r)["response"], "You said: after", "{r}");
}

#[tokio::test]
async fn a_worker_that_fails_or_cannot_start_is_reported() {
    let (_dir, paths) = home();
    let service = service_at(&paths, McpSettings::default());
    service.set_worker(crate::service::WorkerCommand {
        program: paths.home.join("no-such-program"),
        args: Vec::new(),
        env: Vec::new(),
    });
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hi"})).await;
    assert_eq!(r["isError"], true);
    assert!(
        structured(&r)["error"].as_str().unwrap().contains("could not start the MCP agent worker"),
        "{r}"
    );

    // A worker that exits without a result.
    service.set_worker(crate::service::WorkerCommand {
        program: "sh".into(),
        args: vec!["-c".into(), "cat >/dev/null; echo not json".into()],
        env: Vec::new(),
    });
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hi"})).await;
    assert_eq!(
        structured(&r)["error"],
        "MCP agent worker exited without a result; see stderr or profile logs",
        "{r}"
    );

    // A provider that cannot be built fails inside the worker, which still answers.
    let config = Config::load(&paths.config_file()).unwrap();
    let broken = McpService::with(
        paths.clone(),
        paths.home.clone(),
        config,
        McpSettings::default(),
        None,
        Some("fake-provider-not-real".into()),
        None,
    );
    broken.set_worker(worker_command());
    let r = protocol::call_tool(&broken, "clite_chat", &json!({"prompt": "hi"})).await;
    assert_eq!(r["isError"], true, "{r}");
    let result = structured(&r);
    assert_eq!(result["exit_reason"], crate::worker::WORKER_ERROR, "{r}");
    assert!(!result["error"].as_str().unwrap_or_default().is_empty(), "{r}");
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_worker_kills_its_whole_tree() {
    // A worker that ignores SIGTERM and leaves a grandchild behind.
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", "trap '' TERM; sleep 60 & echo $!; wait"])
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id().unwrap();
    let mut out = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut out, &mut line).await.unwrap();
    let grandchild: u32 = line.trim().parse().unwrap();
    assert!(alive(grandchild));
    #[cfg(target_os = "linux")]
    assert!(crate::process::descendants(pid).contains(&grandchild));

    let started = std::time::Instant::now();
    crate::process::stop(&mut child, Duration::from_millis(300)).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!alive(pid), "the worker survived");
    for _ in 0..50 {
        if !alive(grandchild) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(grandchild), "its child survived");
}

// ── skill activation ─────────────────────────────────────────────────────────────────────

fn conditional_skill(paths: &Paths, name: &str, metadata: &str) {
    let dir = paths.skills_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Conditional helper {name}.\nmetadata:\n  clite:\n{metadata}---\n\nUse the helper.\n"),
    )
    .unwrap();
}

async fn searched(service: &McpService, query: &str) -> Vec<String> {
    let found = service.search(query, 50, "").await.unwrap();
    found["skills"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn the_catalog_offers_only_skills_whose_conditions_hold() {
    let (_dir, paths) = home();
    conditional_skill(&paths, "hidden-helper", "    requires_tools: [fake-unavailable-tool]\n");
    conditional_skill(&paths, "terminal-helper", "    requires_toolsets: [terminal]\n");
    conditional_skill(&paths, "file-fallback", "    fallback_for_tools: [read_file]\n");
    conditional_skill(&paths, "remote-helper", "    requires_tools: [mcp_remote_tool]\n");
    conditional_skill(&paths, "no-remote-fallback", "    fallback_for_tools: [mcp_remote_tool]\n");
    let service = service_at(&paths, McpSettings::default());

    // The chats' toolset is clite-cron: it has read_file, and requires_toolsets names the
    // toolsets themselves, as C-lite compares them.
    let listed = searched(&service, "").await;
    assert_eq!(listed, ["no-remote-fallback", "tidy-notes"], "{listed:?}");
    assert!(searched(&service, "conditional helper").await.iter().all(|n| n == "no-remote-fallback"));
    for name in ["hidden-helper", "terminal-helper", "file-fallback", "remote-helper"] {
        assert_eq!(
            service.read(name, None).await.unwrap_err(),
            format!("Skill '{name}' is not available to this MCP server")
        );
        let uri = format!("clite://skills/{name}/SKILL.md");
        assert!(protocol::read_resource(&service, &uri).await.is_err(), "{name} readable as a resource");
        let prompt = protocol::get_prompt(&service, "clite_task", &json!({"task": "x", "skill": name})).await;
        assert!(prompt.is_err(), "{name} offered in the prompt");
    }
    let catalog = protocol::read_resource(&service, "clite://skills/catalog").await.unwrap();
    assert!(!catalog.to_string().contains("hidden-helper"), "{catalog}");

    // A tool the chats gained after startup (an outbound MCP server's, reported by the
    // worker) brings its skill in and retires its fallback.
    service.capture_tools(["mcp_remote_tool".to_string()]);
    let listed = searched(&service, "").await;
    assert_eq!(listed, ["remote-helper", "tidy-notes"], "{listed:?}");
    assert!(
        service.read("remote-helper", None).await.unwrap()["content"].as_str().unwrap().contains("helper")
    );

    // An explicit toolset list for the mcp platform.
    let config = Config::from_yaml(&format!("{QUIET}platform_toolsets:\n  mcp: [terminal]\n")).unwrap();
    let service = McpService::with(
        paths.clone(),
        paths.home.clone(),
        config,
        McpSettings::default(),
        None,
        Some("mock".into()),
        None,
    );
    let listed = searched(&service, "").await;
    assert_eq!(
        listed,
        ["file-fallback", "no-remote-fallback", "terminal-helper", "tidy-notes"],
        "{listed:?}"
    );
}

#[tokio::test]
async fn a_chat_reports_its_tools_for_the_catalog() {
    let (_dir, paths) = home();
    conditional_skill(&paths, "terminal-tool-helper", "    requires_tools: [terminal]\n");
    let config = Config::from_yaml(&format!("{QUIET}platform_toolsets:\n  mcp: [file]\n")).unwrap();
    let service = McpService::with(
        paths.clone(),
        paths.home.clone(),
        config,
        McpSettings::default(),
        None,
        Some("mock".into()),
        None,
    );
    service.set_worker(worker_command());
    assert!(!searched(&service, "").await.contains(&"terminal-tool-helper".to_string()));
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hi"})).await;
    assert_eq!(r["isError"], false, "{r}");
    let tools = service.worker_tools();
    assert!(tools.contains("read_file") && !tools.contains("terminal"), "{tools:?}");
    assert!(!searched(&service, "").await.contains(&"terminal-tool-helper".to_string()));
}

// ── why a session ended ──────────────────────────────────────────────────────────────────

use crate::service::end_reason;

fn ended(paths: &Paths, session: &str) -> Option<String> {
    clite_state::SessionDb::open(&paths.state_db()).unwrap().session_end(session).unwrap().map(|e| e.reason)
}

async fn wait_for_session(paths: &Paths) -> String {
    for _ in 0..200 {
        if std::fs::metadata(paths.state_db()).is_ok() {
            let db = clite_state::SessionDb::open(&paths.state_db()).unwrap();
            if let Some(s) = db.list_sessions(1, true).unwrap().first() {
                return s.id.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no session was stored");
}

/// Every way a chat ends, recorded on its session, in process or in a worker.
async fn end_reasons(worker: bool) {
    let (_dir, paths) = home();
    let settings = McpSettings { timeout: 1.5, cancel_grace: 1.0, ..Default::default() };
    let service = if worker { worker_service(&paths, settings) } else { service_at(&paths, settings) };

    // Answered.
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hello"})).await;
    let session = structured(&r)["session_id"].as_str().unwrap().to_string();
    assert_eq!(ended(&paths, &session).as_deref(), Some(end_reason::COMPLETE));

    // The provider failed.
    let r =
        protocol::call_tool(&service, "clite_chat", &json!({"prompt": "!error 401", "session_id": session}))
            .await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(ended(&paths, &session).as_deref(), Some(end_reason::ERROR));

    // Past the timeout.
    let r =
        protocol::call_tool(&service, "clite_chat", &json!({"prompt": "!sleep 30", "session_id": session}))
            .await;
    assert_eq!(structured(&r)["error"], "C-lite chat exceeded its configured timeout", "{r}");
    assert_eq!(ended(&paths, &session).as_deref(), Some(end_reason::TIMEOUT));

    // The caller gave up on it.
    let chat = {
        let service = service.clone();
        tokio::spawn(async move { service.chat("!sleep 30".into(), None).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancelled = wait_for_session_after(&paths, &session).await;
    chat.abort();
    let _ = chat.await;
    wait_until_idle(&service).await;
    assert_eq!(ended(&paths, &cancelled).as_deref(), Some(end_reason::CANCELLED));

    // The server is closing.
    let chat = {
        let service = service.clone();
        tokio::spawn(async move { service.chat("!sleep 30".into(), None).await })
    };
    let closing = wait_for_session_after(&paths, &cancelled).await;
    service.shutdown().await;
    assert!(service.idle());
    let turn = chat.await.unwrap().unwrap();
    assert!(turn.report.interrupted, "{turn:?}");
    assert_eq!(ended(&paths, &closing).as_deref(), Some(end_reason::SHUTDOWN));

    // A resumed session is live while its chat runs, then ends again.
    let r =
        protocol::call_tool(&service, "clite_chat", &json!({"prompt": "back", "session_id": closing})).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(ended(&paths, &closing).as_deref(), Some(end_reason::COMPLETE));

    // The client closed the stdio transport while a chat ran.
    let (client, server) = tokio::io::duplex(1 << 16);
    let (server_read, server_write) = tokio::io::split(server);
    let serving = tokio::spawn(crate::stdio::serve_io(service.clone(), server_read, server_write));
    let (_client_read, mut client_write) = tokio::io::split(client);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "clite_chat", "arguments": {"prompt": "!sleep 30"}}});
    tokio::io::AsyncWriteExt::write_all(&mut client_write, format!("{call}\n").as_bytes()).await.unwrap();
    let left = wait_for_session_after(&paths, &closing).await;
    tokio::io::AsyncWriteExt::shutdown(&mut client_write).await.unwrap();
    serving.await.unwrap().unwrap();
    wait_until_idle(&service).await;
    assert_eq!(ended(&paths, &left).as_deref(), Some(end_reason::CLIENT_CLOSED));
}

/// A session newer than `previous`.
async fn wait_for_session_after(paths: &Paths, previous: &str) -> String {
    for _ in 0..400 {
        let newest = wait_for_session(paths).await;
        if newest != previous {
            return newest;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no new session was stored");
}

async fn wait_until_idle(service: &McpService) {
    for _ in 0..400 {
        if service.idle() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the chat did not finish");
}

#[tokio::test]
async fn every_end_of_an_in_process_chat_is_recorded() {
    end_reasons(false).await;
}

#[tokio::test]
async fn every_end_of_a_worker_chat_is_recorded() {
    end_reasons(true).await;
}

#[tokio::test]
async fn a_worker_that_dies_leaves_its_session_marked_as_failed() {
    let (_dir, paths) = home();
    let db = clite_state::SessionDb::open(&paths.state_db()).unwrap();
    db.create_session("fake-crashed-session", "mcp", "mock-1", None).unwrap();
    let service = service_at(&paths, McpSettings::default());
    service.set_worker(crate::service::WorkerCommand {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            r#"cat >/dev/null; echo '{"session_id": "fake-crashed-session", "tools": []}'; exit 3"#.into(),
        ],
        env: Vec::new(),
    });
    let r = protocol::call_tool(&service, "clite_chat", &json!({"prompt": "hi"})).await;
    assert!(structured(&r)["error"].as_str().unwrap().contains("exited without a result"), "{r}");
    assert_eq!(ended(&paths, "fake-crashed-session").as_deref(), Some(end_reason::ERROR));
}

#[tokio::test]
async fn a_cancelled_request_stops_only_its_own_chat() {
    let (_dir, paths) = home();
    let service = service_at(&paths, McpSettings { timeout: 30.0, ..Default::default() });
    let (client, server) = tokio::io::duplex(1 << 16);
    let (server_read, server_write) = tokio::io::split(server);
    let serving = tokio::spawn(crate::stdio::serve_io(service.clone(), server_read, server_write));
    let (client_read, mut client_write) = tokio::io::split(client);
    let call = |id: i64, prompt: &str| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "clite_chat", "arguments": {"prompt": prompt}}})
    };
    let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 2}});
    let mut input = String::new();
    for message in [call(1, "!sleep 1"), call(2, "queued behind the first")] {
        input.push_str(&format!("{message}\n"));
    }
    tokio::io::AsyncWriteExt::write_all(&mut client_write, input.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::io::AsyncWriteExt::write_all(&mut client_write, format!("{cancel}\n").as_bytes()).await.unwrap();
    let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(client_read));
    let first =
        tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await.unwrap().unwrap().unwrap();
    let first: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["id"], 1, "{first}");
    let chat = structured(&first["result"]);
    assert_eq!(
        (chat["completed"].clone(), chat["interrupted"].clone()),
        (json!(true), json!(false)),
        "{chat}"
    );
    tokio::io::AsyncWriteExt::shutdown(&mut client_write).await.unwrap();
    serving.await.unwrap().unwrap();
    // The cancelled chat never ran and got no reply.
    assert!(lines.next_line().await.unwrap().is_none());
    let db = clite_state::SessionDb::open(&paths.state_db()).unwrap();
    assert_eq!(db.list_sessions(10, true).unwrap().len(), 1);
}
