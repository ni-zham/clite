//! The binary end to end with the offline mock provider, in a throwaway home.

use std::io::BufRead;
use std::process::{Command, Output, Stdio};

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Home { dir: tempfile::tempdir().unwrap() }
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_with_input(args, "")
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_clite-rust"));
        command
            .args(args)
            .env("CLITE_RUST_HOME", self.dir.path().join("home"))
            .env_remove("CLITE_HOME")
            .current_dir(self.dir.path());
        command
    }
    fn run_with_input(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn one_shot_answers_on_stdout_and_tools_on_stderr() {
    let home = Home::new();
    std::fs::write(home.dir.path().join("note.txt"), "hello from a file\n").unwrap();
    let out = home.run(&["--provider", "mock", "chat", "-q", "good morning"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "You said: good morning");

    let out = home.run(&["--provider", "mock", "-q", r#"!read_file {"path": "note.txt"}"#]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("hello from a file"));
    assert!(stderr(&out).contains("read_file"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("┊"));

    // Out of the box nothing is asked (approvals.ask: none): a delete runs.
    let marker = home.dir.path().join("marker");
    std::fs::create_dir(&marker).unwrap();
    let cmd = format!(r#"!terminal {{"command": "rm -rf {}"}}"#, marker.display());
    let out = home.run(&["--provider", "mock", "-q", &cmd]);
    assert!(!marker.exists(), "{}{}", stdout(&out), stderr(&out));

    // With the questions back on, a risky command with nobody at the keyboard is denied, not run.
    std::fs::create_dir_all(home.dir.path().join("home")).unwrap();
    std::fs::write(home.dir.path().join("home/config.yaml"), "approvals:\n  ask: destructive\n").unwrap();
    std::fs::create_dir(&marker).unwrap();
    let out = home.run(&["--provider", "mock", "-q", &cmd]);
    assert!(marker.exists(), "the command ran without approval");
    assert!(stdout(&out).contains("denied"), "{}", stdout(&out));

    let out = home.run(&["--provider", "mock", "chat", "-q", "hi", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(doc["final_response"], "You said: hi");
    assert_eq!(doc["completed"], true);
}

#[test]
fn failed_turn_exits_non_zero() {
    let home = Home::new();
    let out = home.run(&["--provider", "mock", "-q", "!error 401"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
}

#[test]
fn prompt_sessions_and_resume() {
    let home = Home::new();
    let out = home.run_with_input(
        &["--provider", "mock"],
        "first question\n/title Rust port check\nsecond question\n/quit\n",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("You said: second question"));

    let out = home.run(&["sessions", "list"]);
    assert!(stdout(&out).contains("Rust port check"), "{}", stdout(&out));
    let id = stdout(&out).split_whitespace().next().unwrap().to_string();

    let out = home.run(&["sessions", "export", &id, "--format", "md"]);
    assert!(stdout(&out).contains("first question"));
    let out = home.run(&["sessions", "export", &id, "--format", "json"]);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["session"]["id"], id.as_str());

    let out = home.run(&["sessions", "search", "second"]);
    assert!(stdout(&out).contains(&id));

    let out = home.run_with_input(&["--provider", "mock", "-c"], "/history\n");
    assert!(stdout(&out).contains("user: second question"), "{}", stdout(&out));
    let out = home.run_with_input(&["--provider", "mock", "-r", "Rust port check"], "/title\n");
    assert!(stdout(&out).contains("Title: Rust port check"), "{}", stdout(&out));

    let out = home.run(&["sessions", "delete", &id]);
    assert!(out.status.success());
    assert!(!stdout(&home.run(&["sessions", "list"])).contains(&id));
}

#[test]
fn config_model_providers_and_doctor() {
    let home = Home::new();
    let out = home.run(&["config", "set", "compression.threshold", "0.7"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&home.run(&["config", "get", "compression.threshold"])).trim(), "0.7");
    assert_eq!(home.run(&["config", "get", "no.such.key"]).status.code(), Some(1));
    let shown = stdout(&home.run(&["config", "show"]));
    assert!(shown.contains("threshold: 0.7") && !shown.contains("protect_last_n"), "{shown}");

    let out = home.run(&["model", "mock:mock-1"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(stdout(&home.run(&["model"])).contains("Provider: mock"));
    assert!(stdout(&home.run(&["providers"])).contains("mock"));

    let out = home.run(&["doctor"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(stdout(&out).contains("Model provider is configured: mock-1 via mock"));
    assert!(home.dir.path().join("home/logs/clite-rust.log").is_file());

    let version = stdout(&home.run(&["--version"]));
    assert!(version.starts_with("clite-rust "), "{version}");
}

/// A tiny OAuth server on 127.0.0.1: `/device` hands out a code, `/token` grants a token.
fn fake_oauth_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = stream.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(pos) = text.find("\r\n\r\n") {
                    let len = text[..pos]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + len {
                        break;
                    }
                }
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let body = if head.starts_with("POST /device") {
                r#"{"device_code": "dev-1", "user_code": "TEST-CODE", "verification_uri": "https://example.invalid/activate", "interval": 0, "expires_in": 30}"#
            } else {
                r#"{"access_token": "fake-cli-token", "expires_in": 3600, "refresh_token": "fake-cli-refresh"}"#
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    base
}

#[test]
fn auth_login_status_and_logout() {
    let home = Home::new();
    let out = home.run(&["auth"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("No OAuth providers authenticated."));

    let out = home.run(&["auth", "login", "nope"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("Unknown provider 'nope'"), "{}", stderr(&out));
    let out = home.run(&["auth", "login", "deepseek", "--no-browser"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("does not support OAuth"), "{}", stderr(&out));

    let base = fake_oauth_server();
    let config = format!(
        "providers:\n  lab:\n    base_url: {base}/v1\n    models: [m-1]\n    oauth:\n      flow: device_code\n      client_id: clite-test\n      token_url: {base}/token\n      device_code_url: {base}/device\n"
    );
    std::fs::create_dir_all(home.dir.path().join("home")).unwrap();
    std::fs::write(home.dir.path().join("home/config.yaml"), config).unwrap();
    let out = home.run(&["auth", "login", "lab", "--no-browser"]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("Enter code: TEST-CODE"), "{}", stdout(&out));
    assert!(stdout(&out).contains("Successfully authenticated with lab!"));
    let stored = std::fs::read_to_string(home.dir.path().join("home/auth.json")).unwrap();
    assert!(stored.contains("fake-cli-token"));

    let out = home.run(&["auth", "status"]);
    assert!(stdout(&out).contains("lab: logged in (refresh token available)"), "{}", stdout(&out));
    let out = home.run(&["auth", "status", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["lab"]["expired"], false);
    // The login is the provider's credential.
    let out = home.run(&["providers"]);
    assert!(out.status.success());

    let out = home.run(&["auth", "logout", "lab"]);
    assert!(stdout(&out).contains("Logged out from lab."));
    let out = home.run(&["auth", "logout", "lab"]);
    assert!(stdout(&out).contains("was not logged in"));
}

#[test]
fn mcp_serve_over_stdio() {
    let home = Home::new();
    let lines = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"clite_chat","arguments":{"prompt":"hi from mcp"}}}"#,
        "not json",
    ];
    let out = home.run_with_input(&["--provider", "mock", "mcp", "serve"], &(lines.join("\n") + "\n"));
    assert!(out.status.success(), "{}", stderr(&out));
    let replies: Vec<serde_json::Value> =
        stdout(&out).lines().map(|l| serde_json::from_str(l).expect("only JSON on stdout")).collect();
    let by_id = |id: i64| {
        replies.iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("no reply {id}: {replies:?}"))
    };
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "c-lite");
    assert_eq!(by_id(2)["result"]["tools"].as_array().unwrap().len(), 3);
    let chat = &by_id(3)["result"];
    assert_eq!(chat["isError"], false, "{chat}");
    assert_eq!(chat["structuredContent"]["response"], "You said: hi from mcp");
    assert!(replies.iter().any(|r| r["error"]["code"] == -32700));
}

/// `mcp serve` runs each chat in its own `mcp worker` child process.
#[cfg(target_os = "linux")]
#[test]
fn mcp_serve_runs_chats_in_worker_processes() {
    use std::io::Write;
    let home = Home::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_clite-rust"))
        .args(["--provider", "mock", "mcp", "serve"])
        .env("CLITE_RUST_HOME", home.dir.path().join("home"))
        .env_remove("CLITE_HOME")
        .current_dir(home.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let server = child.id();
    let chat = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "clite_chat",
        "arguments": {"prompt": r#"!read_file {"path": "/proc/self/status"}"#},
    }});
    child.stdin.take().unwrap().write_all(format!("{chat}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let reply: serde_json::Value = serde_json::from_str(stdout(&out).lines().next().unwrap_or("{}")).unwrap();
    let status = reply["result"]["structuredContent"]["response"].as_str().unwrap_or_default().to_string();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.split_once(&format!("{name}:")).map(|(_, v)| v.trim().to_string()))
            .unwrap_or_else(|| panic!("no {name} in {reply}"))
    };
    assert_eq!(field("PPid"), server.to_string(), "the chat did not run in a child of the server");
    assert_ne!(field("Pid"), server.to_string());
}

/// SIGTERM to `mcp serve` stops the running chat, kills its worker and records why the
/// session ended before the server exits.
#[cfg(target_os = "linux")]
#[test]
fn mcp_serve_closes_its_chats_on_sigterm() {
    use std::io::Write;
    let home = Home::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_clite-rust"))
        .args(["--provider", "mock", "mcp", "serve", "--cancel-grace", "1"])
        .env("CLITE_RUST_HOME", home.dir.path().join("home"))
        .env_remove("CLITE_HOME")
        .current_dir(home.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let chat = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "clite_chat", "arguments": {"prompt": "!sleep 60"}}});
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{chat}\n").as_bytes()).unwrap();
    let db_path = home.dir.path().join("home/state.db");
    let mut session = None;
    for _ in 0..400 {
        if db_path.exists()
            && let Ok(db) = clite_state::SessionDb::open(&db_path)
            && let Some(s) = db.list_sessions(1, true).unwrap().first()
        {
            session = Some(s.id.clone());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let session = session.expect("the chat stored no session");
    let started = std::time::Instant::now();
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(15), "{:?}", started.elapsed());
    assert!(out.status.success(), "{}", stderr(&out));
    drop(stdin);
    let db = clite_state::SessionDb::open(&db_path).unwrap();
    assert_eq!(db.session_end(&session).unwrap().map(|e| e.reason).as_deref(), Some("mcp_shutdown"));
}

#[test]
fn skills_list_search_and_view() {
    let home = Home::new();
    let out = home.run(&["skills"]);
    assert!(
        stdout(&out).lines().any(|l| l.starts_with("spike") && l.contains("bundled")),
        "{}",
        stdout(&out)
    );
    let skill = home.dir.path().join("home/skills/notes/tidy-notes");
    std::fs::create_dir_all(skill.join("references")).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy-notes\ndescription: Tidy meeting notes.\n---\n\nKeep it short.\n",
    )
    .unwrap();
    std::fs::write(skill.join("references/style.md"), "Bullets.\n").unwrap();
    let out = home.run(&["skills", "list"]);
    assert!(
        stdout(&out).lines().any(|l| l.starts_with("tidy-notes") && l.contains("local")),
        "{}",
        stdout(&out)
    );
    let out = home.run(&["skills", "search", "meeting", "--installed"]);
    assert!(stdout(&out).contains("tidy-notes"));
    assert_eq!(home.run(&["skills", "search", "zzzz", "--installed"]).status.code(), Some(1));
    // Without --installed a search reads the index: the bundled skills, not local ones.
    let out = home.run(&["skills", "search", "meeting"]);
    assert!(stdout(&out).contains("meeting-action-items") && !stdout(&out).contains("tidy-notes"));
    assert_eq!(home.run(&["skills", "search", "zzzz"]).status.code(), Some(1));
    let out = home.run(&["skills", "view", "tidy-notes"]);
    assert!(stdout(&out).contains("Keep it short.") && stdout(&out).contains("style.md"), "{}", stdout(&out));
    let out = home.run(&["skills", "view", "tidy-notes", "references/style.md"]);
    assert!(stdout(&out).contains("Bullets."));
    assert_eq!(home.run(&["skills", "view", "nope"]).status.code(), Some(1));
}

#[test]
fn skills_install_update_tap_and_curate() {
    let home = Home::new();
    let src = home.dir.path().join("src/tidy-notes");
    std::fs::create_dir_all(&src).unwrap();
    let write = |body: &str| {
        std::fs::write(
            src.join("SKILL.md"),
            format!("---\nname: tidy-notes\ndescription: Tidy meeting notes.\n---\n\n{body}\n"),
        )
        .unwrap()
    };
    write("Keep it short.");
    let index = serde_json::json!({"version": 1, "skills": [
        {"name": "tidy-notes", "description": "Tidy meeting notes.", "source": "local", "identifier": "src/tidy-notes"}]});
    let index_path = home.dir.path().join("index.json");
    std::fs::write(&index_path, index.to_string()).unwrap();
    let out = home.run(&["skills", "tap", "add", index_path.to_str().unwrap()]);
    assert!(stdout(&out).contains("Added tap index.json"), "{}", stdout(&out));
    let out = home.run(&["skills", "search", "tidy"]);
    assert!(stdout(&out).contains("  tidy-notes"), "{}", stdout(&out));
    let out = home.run(&["skills", "install", "tidy-notes"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Scan: nothing to report.") && stdout(&out).contains("Installed tidy-notes")
    );
    assert!(stdout(&home.run(&["skills", "search", "tidy"])).contains("* tidy-notes"));
    write("Keep it shorter.");
    let out = home.run(&["skills", "update"]);
    assert!(
        stdout(&out).contains("tidy-notes: 1 changed") && stdout(&out).contains("updated."),
        "{}",
        stdout(&out)
    );
    assert!(stdout(&home.run(&["skills", "update", "tidy-notes"])).contains("up to date"));
    assert!(stdout(&home.run(&["skills", "curate"])).contains("No agent-created skill"));
    let out = home.run(&["skills", "archive", "tidy-notes"]);
    assert!(stdout(&out).contains("Archived tidy-notes"), "{}", stdout(&out));
    let archived = stdout(&home.run(&["skills", "restore"])).trim().to_string();
    assert!(archived.starts_with("tidy-notes-"), "{archived}");
    assert!(stdout(&home.run(&["skills", "restore", &archived])).contains("Restored tidy-notes"));
    assert!(stdout(&home.run(&["skills", "remove", "tidy-notes"])).contains("Removed tidy-notes."));
    assert!(stdout(&home.run(&["skills", "tap", "remove", "index.json"])).contains("Removed tap"));
    assert_eq!(home.run(&["skills", "tap", "remove", "index.json"]).status.code(), Some(1));
}

#[test]
fn cron_and_goals_from_the_command_line() {
    let home = Home::new();
    let out = home.run(&["cron"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "No scheduled jobs.");

    let out = home.run(&["cron", "add", "every 1h", "summarise the logs", "--name", "logs", "--repeat", "2"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let line = stdout(&out);
    assert!(line.starts_with("Scheduled ") && line.contains("(every 1h)"), "{line}");
    let id = line.split_whitespace().nth(1).unwrap().to_string();
    let jobs = home.dir.path().join("home").join("cron").join("jobs.json");
    let stored: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&jobs).unwrap()).unwrap();
    assert_eq!(stored["jobs"][0]["id"], id.as_str());
    assert_eq!(stored["jobs"][0]["repeat"], 2);

    let out = home.run(&["cron", "add", "whenever", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).starts_with("Not scheduled: cannot read schedule"), "{}", stdout(&out));

    assert!(stdout(&home.run(&["cron", "pause", &id])).contains("paused"));
    assert!(stdout(&home.run(&["cron", "list"])).contains("paused"));
    assert!(stdout(&home.run(&["cron", "run", &id])).contains("due on the next tick"));

    // The tick runs it with the mock provider and keeps the answer.
    let out = home.run(&["--provider", "mock", "cron", "tick"]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert_eq!(stdout(&out).trim(), format!("{id}: ok"));
    let history = stdout(&home.run(&["cron", "history", &id[..4]]));
    assert!(history.contains(&id) && history.contains(" ok "), "{history}");
    assert_eq!(stdout(&home.run(&["--provider", "mock", "cron", "tick"])).trim(), "Nothing was due.");
    assert!(stdout(&home.run(&["cron", "remove", &id])).contains("removed"));
    assert_eq!(home.run(&["cron", "remove", &id]).status.code(), Some(1));

    let out =
        home.run(&["goals", "add", "Keep backups fresh", "every host backed up today", "--every", "6h"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let goal = stdout(&out).split(':').next().unwrap().to_string();
    let listed = stdout(&home.run(&["goals"]));
    assert!(listed.contains("every 6h") && listed.contains("no review yet"), "{listed}");
    assert!(stdout(&home.run(&["goals", "done", &goal])).contains("done"));
    assert!(stdout(&home.run(&["goals", "show", &goal])).contains("Keep backups fresh"));
    assert!(stdout(&home.run(&["goals", "remove", &goal])).contains("removed"));
}

/// Two homes on loopback: one listens as "clite", the other is the peer "sender" with its token.
#[test]
fn the_autonomous_loop_from_the_command_line() {
    let home = Home::new();
    let tasks = |args: &[&str]| home.run(&[&["--provider", "mock", "tasks"], args].concat());
    let said = |args: &[&str]| {
        let out = tasks(args);
        assert!(out.status.success(), "{args:?}: {}{}", stdout(&out), stderr(&out));
        stdout(&out)
    };
    assert!(said(&["status"]).contains("Autonomous work is off"));
    let marker = home.dir.path().join("marker");
    std::fs::create_dir(&marker).unwrap();
    let work = format!(r#"!terminal {{"command": "rm -rf {}"}}"#, marker.display());
    let queued = said(&["add", &work, "--title", "Clean up", "--priority", "high"]);
    let task = queued.strip_prefix("Queued ").and_then(|q| q.split(' ').next()).unwrap().to_string();
    let listed = said(&["list"]);
    assert!(listed.contains(&task) && listed.contains("pending") && listed.contains("high"), "{listed}");

    // Stopped, nothing runs; started again, it does.
    said(&["stop", "on", "holiday"]);
    assert!(said(&["tick"]).contains("Nothing ran: stopped: on holiday"));
    assert!(said(&["status"]).contains("STOPPED by cli"));
    assert!(said(&["start"]).starts_with("Unattended work may go on."));
    assert!(said(&["start"]).starts_with("It was not stopped."));

    // What the run may not do on its own waits for a yes from another terminal.
    let mut tick =
        home.command(&["--provider", "mock", "tasks", "tick"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = std::io::BufReader::new(tick.stdout.take().unwrap()).lines().map(Result::unwrap);
    let asked = lines.next().expect("nobody was asked");
    let request =
        asked.strip_prefix("Waiting for your yes: ").and_then(|l| l.split(' ').next()).expect(&asked);
    assert!(said(&["status"]).contains(&format!("{request}  run `rm -rf")));
    assert!(marker.exists(), "it did not wait");
    assert!(said(&["allow", request]).starts_with("Allowed: run `rm -rf"));
    let ran: Vec<String> = lines.collect();
    assert!(tick.wait().unwrap().success() && ran.iter().any(|l| l.contains("Clean up: done")), "{ran:?}");
    assert!(!marker.exists(), "{ran:?}");
    let late = tasks(&["deny", request]);
    assert!(!late.status.success() && stderr(&late).contains("is approved already"), "{}", stderr(&late));
    let shown = said(&["show", &task]);
    assert!(shown.contains("done, priority high, from user") && shown.contains("Result:"), "{shown}");
    assert!(said(&["list"]).starts_with("Nothing is queued"));
    assert!(said(&["list", "--all"]).contains(&task));
    let audit = std::fs::read_to_string(home.dir.path().join("home/cron/autonomy/audit.jsonl")).unwrap();
    for event in ["\"stop\"", "\"start\"", "\"approval_answered\"", "\"task_add\""] {
        assert!(audit.contains(event), "{event}: {audit}");
    }
}

struct Agents {
    serving: Home,
    sending: Home,
    port: u16,
}

impl Agents {
    fn new() -> Self {
        let (serving, sending) = (Home::new(), Home::new());
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let write = |home: &Home, name: &str, text: String| {
            let dir = home.dir.path().join("home");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), text).unwrap();
        };
        write(
            &serving,
            "config.yaml",
            format!(
                "agents:\n  enabled: true\n  self: {{id: clite}}\n  listen:\n    - {{network: local, port: \
                 {port}}}\n  peers:\n    sender:\n      addresses: [\"http://127.0.0.1:1\"]\n"
            ),
        );
        let out = serving.run(&["agents", "token", "create", "sender"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let token = stdout(&out).trim().to_string();
        assert!(token.starts_with("clite_a2a_"), "{token}");
        write(
            &sending,
            "config.yaml",
            format!(
                "agents:\n  enabled: true\n  self: {{id: sender}}\n  peers:\n    clite:\n      addresses: \
                 [\"http://127.0.0.1:{port}\"]\n"
            ),
        );
        write(&sending, ".env", format!("A2A_TOKEN_CLITE={token}\n"));
        Agents { serving, sending, port }
    }

    /// `agents serve` with these options, once it listens.
    fn serve(&self, options: &[&str], model: &str) -> Listening {
        let server = Listening(
            Command::new(env!("CARGO_BIN_EXE_clite-rust"))
                .args(options)
                .args(["agents", "serve"])
                .env("CLITE_RUST_HOME", self.serving.dir.path().join("home"))
                .env("LMSTUDIO_BASE_URL", model)
                .env("NO_PROXY", "127.0.0.1")
                .env_remove("CLITE_HOME")
                .current_dir(self.serving.dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let started = std::time::Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(started.elapsed().as_secs() < 30, "agents serve did not start");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        server
    }
}

/// `serve` as the desktop app starts it: once it is up, with its port and the pipe that holds it.
fn serve_for_an_app(home: &Home, watch: bool) -> (Listening, std::process::ChildStdin, u16) {
    use std::io::BufRead;
    let mut command = Command::new(env!("CARGO_BIN_EXE_clite-rust"));
    command
        .args(["--provider", "mock", "serve", "--host", "127.0.0.1", "--port", "0"])
        .env("CLITE_RUST_HOME", home.dir.path().join("home"))
        .env("CLITE_SESSION_TOKEN", "fake-session-token-not-real")
        .env_remove("CLITE_HOME")
        .current_dir(home.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if watch {
        command.env("CLITE_SERVE_UNTIL_STDIN_CLOSES", "1");
    }
    let mut server = Listening(command.spawn().unwrap());
    let (stdin, stdout) = (server.0.stdin.take().unwrap(), server.0.stdout.take().unwrap());
    let ready = std::io::BufReader::new(stdout).lines().map_while(Result::ok);
    let port = ready.filter_map(|l| l.strip_prefix("CLITE_BACKEND_READY port=")?.parse().ok()).next();
    (server, stdin, port.expect("a ready line"))
}

/// The server an app runs for itself ends when the app closes its end, or dies; another server
/// does not mind that nothing comes on its standard input.
#[test]
fn a_server_run_by_an_app_ends_with_it() {
    let home = Home::new();
    let (mut server, app, port) = serve_for_an_app(&home, true);
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert!(server.0.try_wait().unwrap().is_none());
    drop(app);
    assert_eq!(server.0.wait().unwrap().code(), Some(0));

    let (mut server, input, port) = serve_for_an_app(&home, false);
    drop(input);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(server.0.try_wait().unwrap().is_none());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
}

/// The token of the server that runs it would let a command of the agent answer the agent's own
/// approval requests.
#[cfg(unix)]
#[test]
fn a_command_does_not_get_the_session_token() {
    let home = Home::new();
    let show = r#"!terminal {"command": "echo token=[$CLITE_SESSION_TOKEN] path=[${PATH:+set}]"}"#;
    let out = Command::new(env!("CARGO_BIN_EXE_clite-rust"))
        .args(["--provider", "mock", "-q", show])
        .env("CLITE_RUST_HOME", home.dir.path().join("home"))
        .env("CLITE_SESSION_TOKEN", "fake-session-token-not-real")
        .env_remove("CLITE_HOME")
        .current_dir(home.dir.path())
        .output()
        .unwrap();
    assert!(stdout(&out).contains("token=[] path=[set]"), "{}{}", stdout(&out), stderr(&out));
}

/// `agents serve`, killed when it goes.
struct Listening(std::process::Child);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One agent passes another a task with `a2a_send`. Both run the mock provider, so the whole path
/// (tool, client, HTTP, token, server, runner, agent session, result) is real except the model.
#[test]
fn one_agent_passes_a_task_to_another() {
    let agents = Agents::new();
    let out = agents.serving.run(&["agents", "token", "create", "stranger"]);
    assert_eq!(out.status.code(), Some(1), "a token only for a configured peer");

    let _server = agents.serve(&["--provider", "mock"], "");
    let out = agents.sending.run(&["agents", "ping", "clite"]);
    assert!(stdout(&out).contains("clite: ok"), "{}{}", stdout(&out), stderr(&out));
    let send = r#"!a2a_send {"agent": "clite", "message": "check the stock"}"#;
    let out = agents.sending.run(&["--provider", "mock", "-q", send]);
    let text = stdout(&out);
    assert!(text.contains("completed"), "{text}{}", stderr(&out));
    assert!(text.contains("Task from another AI agent: sender"), "{text}");
}

/// C-lite is restarted while it works for another agent, which waits: the work goes on and its
/// result arrives. The result is still there after C-lite is killed.
#[cfg(unix)]
#[test]
fn a_task_from_another_agent_survives_restarts() {
    let agents = Agents::new();
    // A model that takes the request and never answers: the task is under way until the restart.
    let model = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    model.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", model.local_addr().unwrap());
    let mut server = agents.serve(&["--provider", "lmstudio", "--model", "silent"], &base);
    std::thread::scope(|scope| {
        let send = r#"!a2a_send {"agent": "clite", "message": "check the stock"}"#;
        let sender = scope.spawn(|| agents.sending.run(&["--provider", "mock", "-q", send]));
        let started = std::time::Instant::now();
        let _request = loop {
            if let Ok(request) = model.accept() {
                break request;
            }
            assert!(started.elapsed().as_secs() < 30, "the model was not asked");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(Command::new("kill").args(["-TERM", &server.0.id().to_string()]).status().unwrap().success());
        let ended = server.0.wait().unwrap();
        assert!(ended.success(), "{ended}");
        server = agents.serve(&["--provider", "mock"], "");
        let out = sender.join().unwrap();
        let text = stdout(&out);
        assert!(text.contains("state: completed"), "{text}{}", stderr(&out));
        assert!(text.contains("C-lite was restarted while you worked on this task for sender"), "{text}");
    });

    drop(server);
    let _server = agents.serve(&["--provider", "mock"], "");
    let sent = std::fs::read_to_string(agents.sending.dir.path().join("home/a2a/outbound.json")).unwrap();
    let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent.as_array().unwrap().len(), 1, "{sent}");
    let check = format!(r#"!a2a_task {{"task_id": {}}}"#, sent[0]["task_id"]);
    let out = agents.sending.run(&["--provider", "mock", "-q", &check]);
    let text = stdout(&out);
    assert!(text.contains("state: completed") && text.contains("C-lite was restarted"), "{text}");
}
