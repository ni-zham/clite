//! The binary end to end with the offline mock provider, in a throwaway home.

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
    fn run_with_input(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(env!("CARGO_BIN_EXE_clite-rust"))
            .args(args)
            .env("CLITE_RUST_HOME", self.dir.path().join("home"))
            .env_remove("CLITE_HOME")
            .current_dir(self.dir.path())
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

    // A risky command with nobody at the keyboard is denied, not run.
    let marker = home.dir.path().join("marker");
    std::fs::create_dir(&marker).unwrap();
    let cmd = format!(r#"!terminal {{"command": "rm -rf {}"}}"#, marker.display());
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

#[test]
fn skills_list_search_and_view() {
    let home = Home::new();
    let out = home.run(&["skills"]);
    assert_eq!(stdout(&out).trim(), "No skills installed.");
    let skill = home.dir.path().join("home/skills/notes/tidy-notes");
    std::fs::create_dir_all(skill.join("references")).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy-notes\ndescription: Tidy meeting notes.\n---\n\nKeep it short.\n",
    )
    .unwrap();
    std::fs::write(skill.join("references/style.md"), "Bullets.\n").unwrap();
    let out = home.run(&["skills", "list"]);
    assert!(stdout(&out).starts_with("tidy-notes"), "{}", stdout(&out));
    let out = home.run(&["skills", "search", "meeting"]);
    assert!(stdout(&out).contains("tidy-notes"));
    assert_eq!(home.run(&["skills", "search", "zzzz"]).status.code(), Some(1));
    let out = home.run(&["skills", "view", "tidy-notes"]);
    assert!(stdout(&out).contains("Keep it short.") && stdout(&out).contains("style.md"), "{}", stdout(&out));
    let out = home.run(&["skills", "view", "tidy-notes", "references/style.md"]);
    assert!(stdout(&out).contains("Bullets."));
    assert_eq!(home.run(&["skills", "view", "nope"]).status.code(), Some(1));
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
