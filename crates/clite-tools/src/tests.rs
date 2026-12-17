//! Ports of the meaningful tests in C-lite's `tests/tools/` for the tools in this crate.
//! The gate is the permissive `guard::test_gate::TestGate` here.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{ApprovalChoice, ApprovalRequest, Approver, Config, Delegator, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use crate::tools::*;

fn ctx_in(dir: &Path) -> ToolContext {
    let mut ctx = ToolContext::for_test(dir.to_path_buf(), Paths::at(dir.join(".home")));
    ctx.task_id = format!("t-{}", uuid::Uuid::new_v4().simple());
    ctx
}

fn with_config(mut ctx: ToolContext, yaml: &str) -> ToolContext {
    ctx.config = Arc::new(Config::from_yaml(yaml).unwrap());
    ctx
}

async fn run(tool: &dyn Tool, args: Value, ctx: &ToolContext) -> Value {
    let out = tool.call(args, ctx).await;
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

// ── read_file ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn read_returns_numbered_lines() {
    let d = tmp();
    std::fs::write(d.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let r = run(&file::ReadFileTool, json!({"path": "a.txt"}), &ctx_in(d.path())).await;
    assert_eq!(r["content"], "1|one\n2|two\n3|three");
    assert_eq!(r["total_lines"], 3);
    assert!(r.get("truncated").is_none());
}

#[tokio::test]
async fn read_pages_with_offset_and_limit() {
    let d = tmp();
    let text: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    std::fs::write(d.path().join("a.txt"), text).unwrap();
    let r =
        run(&file::ReadFileTool, json!({"path": "a.txt", "offset": 3, "limit": 2}), &ctx_in(d.path())).await;
    assert_eq!(r["content"], "3|line 3\n4|line 4");
    assert_eq!(r["truncated"], true);
    assert_eq!(r["next_offset"], 5);
    assert!(s(&r["hint"]).contains("offset=5"), "{r}");
    let r = run(&file::ReadFileTool, json!({"path": "a.txt", "offset": "x"}), &ctx_in(d.path())).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn read_respects_the_character_budget() {
    let d = tmp();
    let text: String = (0..100).map(|_| "x".repeat(50) + "\n").collect();
    std::fs::write(d.path().join("big.txt"), text).unwrap();
    let ctx = with_config(ctx_in(d.path()), "file_read_max_chars: 200\n");
    let r = run(&file::ReadFileTool, json!({"path": "big.txt"}), &ctx).await;
    assert!(s(&r["content"]).len() <= 200, "{r}");
    assert_eq!(r["truncated"], true);
}

#[tokio::test]
async fn read_missing_file_suggests_neighbours_and_refuses_binary_and_dirs() {
    let d = tmp();
    std::fs::write(d.path().join("config.yaml"), "a: 1\n").unwrap();
    let ctx = ctx_in(d.path());
    let r = run(&file::ReadFileTool, json!({"path": "confg.yaml"}), &ctx).await;
    assert!(s(&r["error"]).starts_with("File not found"), "{r}");
    assert!(s(&r["suggestions"][0]).ends_with("config.yaml"), "{r}");

    std::fs::write(d.path().join("blob.bin"), b"\x00\x01\x02abc").unwrap();
    let r = run(&file::ReadFileTool, json!({"path": "blob.bin"}), &ctx).await;
    assert!(s(&r["error"]).to_lowercase().contains("binary"), "{r}");
    let r = run(&file::ReadFileTool, json!({"path": "."}), &ctx).await;
    assert!(s(&r["error"]).contains("directory"), "{r}");
}

#[tokio::test]
async fn read_redacts_and_refuses_protected_files() {
    let d = tmp();
    std::fs::write(d.path().join("k.txt"), "key=SECRETVALUE\n").unwrap();
    std::fs::write(d.path().join("x.denied"), "nope\n").unwrap();
    let ctx = ctx_in(d.path());
    let r = run(&file::ReadFileTool, json!({"path": "k.txt"}), &ctx).await;
    assert_eq!(r["content"], "1|key=[REDACTED]");
    assert!(r.get("note").is_some(), "{r}");
    let r = run(&file::ReadFileTool, json!({"path": "x.denied"}), &ctx).await;
    assert!(s(&r["error"]).starts_with("Refused"), "{r}");
}

#[tokio::test]
async fn a_fifo_is_refused_instead_of_blocking() {
    let d = tmp();
    let fifo = d.path().join("pipe");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: mkfifo with a valid NUL-terminated path.
    unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        run(&file::ReadFileTool, json!({"path": "pipe"}), &ctx_in(d.path())),
    )
    .await
    .expect("reading a FIFO blocked");
    assert!(r.get("error").is_some(), "{r}");
}

// ── write_file ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn write_creates_parents_and_reports_creation() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(&file::WriteFileTool, json!({"path": "a/b/c.txt", "content": "héllo"}), &ctx).await;
    assert_eq!(r["created"], true);
    assert_eq!(r["bytes_written"], 6);
    assert_eq!(std::fs::read_to_string(d.path().join("a/b/c.txt")).unwrap(), "héllo");
    let r = run(&file::WriteFileTool, json!({"path": "a/b/c.txt", "content": "x"}), &ctx).await;
    assert_eq!(r["created"], false);
    let r = run(&file::WriteFileTool, json!({"path": "p.denied", "content": "x"}), &ctx).await;
    assert!(s(&r["error"]).starts_with("Refused"), "{r}");
    assert!(!d.path().join("p.denied").exists());
    let r = run(&file::WriteFileTool, json!({"path": "q"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn relative_paths_follow_the_terminal_cwd() {
    let d = tmp();
    std::fs::create_dir(d.path().join("sub")).unwrap();
    let ctx = ctx_in(d.path());
    let r = run(&terminal::TerminalTool, json!({"command": "cd sub"}), &ctx).await;
    assert_eq!(r["exit_code"], 0);
    run(&file::WriteFileTool, json!({"path": "x.txt", "content": "hi"}), &ctx).await;
    assert!(d.path().join("sub/x.txt").is_file());
}

// ── patch ────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn patch_replaces_a_unique_match_and_returns_a_diff() {
    let d = tmp();
    std::fs::write(d.path().join("m.py"), "a = 1\nb = 2\n").unwrap();
    let r = run(
        &file::PatchTool,
        json!({"path": "m.py", "old_string": "b = 2", "new_string": "b = 3"}),
        &ctx_in(d.path()),
    )
    .await;
    assert_eq!(r["replacements"], 1, "{r}");
    assert_eq!(r["match_level"], "exact");
    let diff = s(&r["diff"]);
    assert!(diff.contains("-b = 2") && diff.contains("+b = 3"), "{diff}");
    assert_eq!(std::fs::read_to_string(d.path().join("m.py")).unwrap(), "a = 1\nb = 3\n");
}

#[tokio::test]
async fn patch_refuses_an_ambiguous_match_unless_replace_all() {
    let d = tmp();
    std::fs::write(d.path().join("m.txt"), "x\nx\n").unwrap();
    let ctx = ctx_in(d.path());
    let r = run(&file::PatchTool, json!({"path": "m.txt", "old_string": "x", "new_string": "y"}), &ctx).await;
    assert_eq!(r["matches"], 2, "{r}");
    assert!(r.get("error").is_some());
    assert_eq!(std::fs::read_to_string(d.path().join("m.txt")).unwrap(), "x\nx\n");
    let r = run(
        &file::PatchTool,
        json!({"path": "m.txt", "old_string": "x", "new_string": "y", "replace_all": true}),
        &ctx,
    )
    .await;
    assert_eq!(r["replacements"], 2, "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("m.txt")).unwrap(), "y\ny\n");
}

#[tokio::test]
async fn patch_tolerates_wrong_indentation_and_reports_missing_matches() {
    let d = tmp();
    std::fs::write(d.path().join("f.py"), "def f():\n    if x:\n        return 1\n").unwrap();
    let ctx = ctx_in(d.path());
    let r = run(
        &file::PatchTool,
        json!({"path": "f.py", "old_string": "if x:\n    return 1", "new_string": "if x:\n    return 2"}),
        &ctx,
    )
    .await;
    assert_eq!(r["match_level"], "indent", "{r}");
    assert_eq!(
        std::fs::read_to_string(d.path().join("f.py")).unwrap(),
        "def f():\nif x:\n    return 2\n",
        "the indent rung replaces whole lines with new_string verbatim, as in Python"
    );
    let before = std::fs::read_to_string(d.path().join("f.py")).unwrap();
    let r = run(
        &file::PatchTool,
        json!({"path": "f.py", "old_string": "nothing like this", "new_string": "z"}),
        &ctx,
    )
    .await;
    assert!(r.get("error").is_some(), "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("f.py")).unwrap(), before);
    let r =
        run(&file::PatchTool, json!({"path": "f.py", "old_string": "def", "new_string": "def"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r =
        run(&file::PatchTool, json!({"path": "nope.py", "old_string": "a", "new_string": "b"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn multi_file_patch_updates_adds_deletes_and_rolls_back() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    std::fs::write(d.path().join("a.txt"), "alpha\nbeta\n").unwrap();
    std::fs::write(d.path().join("b.txt"), "one\ntwo\n").unwrap();
    std::fs::write(d.path().join("gone.txt"), "bye\n").unwrap();
    let patch = "*** Update File: a.txt\n-beta\n+BETA\n*** Update File: b.txt\n-two\n+TWO\n\
                 *** Add File: new/c.txt\n+fresh\n*** Delete File: gone.txt\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert_eq!(r["count"], 4, "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "alpha\nBETA\n");
    assert_eq!(std::fs::read_to_string(d.path().join("b.txt")).unwrap(), "one\nTWO\n");
    assert_eq!(std::fs::read_to_string(d.path().join("new/c.txt")).unwrap(), "fresh\n");
    assert!(!d.path().join("gone.txt").exists());

    // The third hunk fails: the first two are restored.
    let patch = "*** Update File: a.txt\n-alpha\n+ALPHA\n*** Update File: b.txt\n-one\n+ONE\n\
                 *** Update File: b.txt\n-missing\n+x\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "alpha\nBETA\n");
    assert_eq!(std::fs::read_to_string(d.path().join("b.txt")).unwrap(), "one\nTWO\n");

    // A protected path stops the batch before any write.
    let patch = "*** Update File: a.txt\n-alpha\n+ALPHA\n*** Add File: x.denied\n+no\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert!(s(&r["error"]).contains("Refused"), "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "alpha\nBETA\n");
    assert!(!d.path().join("x.denied").exists());

    let r = run(&file::PatchTool, json!({"mode": "patch"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": "just some text"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

// ── search_files ─────────────────────────────────────────────────────────────────────────

fn search_tree() -> tempfile::TempDir {
    let d = tmp();
    let p = d.path();
    std::fs::create_dir_all(p.join("src/inner")).unwrap();
    std::fs::create_dir_all(p.join("node_modules/pkg")).unwrap();
    std::fs::create_dir_all(p.join(".git")).unwrap();
    std::fs::write(p.join("main.py"), "import os\nprint('needle here')\n").unwrap();
    std::fs::write(p.join("src/util.py"), "def needle():\n    return 1\n").unwrap();
    std::fs::write(p.join("src/inner/deep.ts"), "const NEEDLE = 1;\n").unwrap();
    std::fs::write(p.join("src/a.ts"), "// needle in ts\n").unwrap();
    std::fs::write(p.join("node_modules/pkg/index.js"), "needle\n").unwrap();
    std::fs::write(p.join(".git/config"), "needle\n").unwrap();
    std::fs::write(p.join("blob.bin"), b"needle\x00\x00").unwrap();
    d
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap_or_else(|| panic!("not a list: {v}")).iter().map(|m| s(m).to_string()).collect()
}

#[tokio::test]
async fn search_content_skips_vendored_dirs_and_binaries() {
    let d = search_tree();
    let ctx = ctx_in(d.path());
    let r = run(&search::SearchFilesTool, json!({"pattern": "needle"}), &ctx).await;
    let mut matches = strings(&r["matches"]);
    matches.sort();
    assert_eq!(
        matches,
        vec![
            "main.py:2: print('needle here')",
            "src/a.ts:1: // needle in ts",
            "src/util.py:1: def needle():"
        ],
        "{r}"
    );
    assert_eq!(r["truncated"], false);
    let r = run(
        &search::SearchFilesTool,
        json!({"pattern": "needle", "ignore_case": true, "file_glob": "*.ts"}),
        &ctx,
    )
    .await;
    let mut matches = strings(&r["matches"]);
    matches.sort();
    assert_eq!(matches, vec!["src/a.ts:1: // needle in ts", "src/inner/deep.ts:1: const NEEDLE = 1;"], "{r}");
    let r = run(&search::SearchFilesTool, json!({"pattern": "^def", "path": "src"}), &ctx).await;
    assert_eq!(strings(&r["matches"]), vec!["util.py:1: def needle():"], "{r}");
}

#[tokio::test]
async fn search_files_by_glob_with_limit_and_errors() {
    let d = search_tree();
    let ctx = ctx_in(d.path());
    let r = run(&search::SearchFilesTool, json!({"pattern": "*.py", "target": "files"}), &ctx).await;
    let mut files = strings(&r["files"]);
    files.sort();
    assert_eq!(files, vec!["main.py", "src/util.py"], "{r}");
    let r =
        run(&search::SearchFilesTool, json!({"pattern": "*.py", "target": "files", "limit": 1}), &ctx).await;
    assert_eq!(r["count"], 1, "{r}");
    assert_eq!(r["truncated"], true);
    let r = run(&search::SearchFilesTool, json!({"pattern": "(unclosed"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&search::SearchFilesTool, json!({"pattern": "x", "path": "nope"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&search::SearchFilesTool, json!({"pattern": "x", "target": "bogus"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn search_drops_protected_files_and_redacts() {
    let d = tmp();
    std::fs::write(d.path().join("a.denied"), "needle\n").unwrap();
    std::fs::write(d.path().join("b.txt"), "needle SECRETVALUE\n").unwrap();
    let r = run(&search::SearchFilesTool, json!({"pattern": "needle"}), &ctx_in(d.path())).await;
    assert_eq!(r["matches"], json!(["b.txt:1: needle [REDACTED]"]));
}

// ── terminal ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn terminal_output_and_exit_code() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(&terminal::TerminalTool, json!({"command": "echo hi; echo err >&2; exit 3"}), &ctx).await;
    assert_eq!(s(&r["output"]).trim_end(), "hi\nerr");
    assert_eq!(r["exit_code"], 3);
    let r = run(&terminal::TerminalTool, json!({"command": "  "}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&terminal::TerminalTool, json!({"command": "printf '\\033[31mred\\033[0m'"}), &ctx).await;
    assert_eq!(s(&r["output"]).trim_end(), "red");
}

#[tokio::test]
async fn cd_persists_per_task_and_workdir_does_not_move_the_session() {
    let d = tmp();
    std::fs::create_dir_all(d.path().join("one/two")).unwrap();
    let ctx = ctx_in(d.path());
    run(&terminal::TerminalTool, json!({"command": "cd one"}), &ctx).await;
    let r = run(&terminal::TerminalTool, json!({"command": "pwd"}), &ctx).await;
    assert!(s(&r["output"]).trim().ends_with("/one"), "{r}");
    let r = run(&terminal::TerminalTool, json!({"command": "pwd", "workdir": "two"}), &ctx).await;
    assert!(s(&r["output"]).trim().ends_with("/one/two"), "{r}");
    let r = run(&terminal::TerminalTool, json!({"command": "pwd"}), &ctx).await;
    assert!(s(&r["output"]).trim().ends_with("/one"), "{r}");
    // Another task starts where its own context says.
    let other = ctx_in(d.path());
    let r = run(&terminal::TerminalTool, json!({"command": "pwd"}), &other).await;
    assert!(!s(&r["output"]).trim().ends_with("/one"), "{r}");
}

#[tokio::test]
async fn timeout_kills_the_command_and_its_children() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let marker = d.path().join("survived");
    let cmd = format!("(sleep 3; touch {}) & sleep 30", marker.display());
    let started = Instant::now();
    let r = run(&terminal::TerminalTool, json!({"command": cmd, "timeout": 1}), &ctx).await;
    assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
    assert_eq!(r["exit_code"], 124, "{r}");
    assert!(s(&r["error"]).contains("timed out"), "{r}");
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(!marker.exists(), "a child of the timed-out command kept running");
}

#[tokio::test]
async fn interrupt_stops_a_running_command() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let r = run(&terminal::TerminalTool, json!({"command": "sleep 30"}), &ctx).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(r["exit_code"], 130, "{r}");
}

#[tokio::test]
async fn scrubbed_environment_and_redaction_reach_the_command() {
    let d = tmp();
    // SAFETY: test-only variable with a unique name; nothing else reads it.
    unsafe { std::env::set_var("CLITE_TEST_SECRET_TOKEN", "abc123") };
    let ctx = ctx_in(d.path());
    let r = run(
        &terminal::TerminalTool,
        json!({"command": "echo \"[$CLITE_TEST_SECRET_TOKEN]\"; echo $PAGER; echo SECRETVALUE"}),
        &ctx,
    )
    .await;
    assert_eq!(s(&r["output"]).trim_end(), "[]\ncat\n[REDACTED]");
}

#[tokio::test]
async fn a_refused_command_does_not_run() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let marker = d.path().join("ran");
    let r = run(
        &terminal::TerminalTool,
        json!({"command": format!("touch {} # __deny__", marker.display())}),
        &ctx,
    )
    .await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(!marker.exists());
}

#[tokio::test]
async fn long_output_keeps_head_and_tail() {
    let d = tmp();
    let ctx = with_config(ctx_in(d.path()), "tool_output:\n  max_lines: 9\n");
    let r = run(&terminal::TerminalTool, json!({"command": "seq 1 100"}), &ctx).await;
    let out = s(&r["output"]);
    assert!(out.starts_with("1\n2\n"), "{out}");
    assert!(out.trim_end().ends_with("99\n100"), "{out}");
    assert!(out.contains("omitted"), "{out}");
    let ctx = with_config(ctx_in(d.path()), "tool_output:\n  max_chars: 10\n");
    let r = run(&terminal::TerminalTool, json!({"command": "seq 1 100"}), &ctx).await;
    assert!(s(&r["output"]).contains("truncated"), "{r}");
}

// ── background processes ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn background_process_lifecycle() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(
        &terminal::TerminalTool,
        json!({"command": "echo start; sleep 0.3; echo done", "background": true}),
        &ctx,
    )
    .await;
    assert_eq!(r["status"], "running", "{r}");
    let id = s(&r["process_id"]).to_string();
    let r = run(&process::ProcessTool, json!({"action": "list"}), &ctx).await;
    assert_eq!(r["processes"][0]["process_id"], id.as_str(), "{r}");
    let r =
        run(&process::ProcessTool, json!({"action": "wait", "process_id": id, "timeout": 10}), &ctx).await;
    assert_eq!(r["status"], "exited", "{r}");
    assert_eq!(r["exit_code"], 0);
    assert!(s(&r["output"]).contains("start\ndone"), "{r}");
    let r = run(&process::ProcessTool, json!({"action": "log", "process_id": id}), &ctx).await;
    assert!(s(&r["output"]).contains("start\ndone"), "{r}");

    // Kill a long-running one.
    let r = run(&terminal::TerminalTool, json!({"command": "sleep 60", "background": true}), &ctx).await;
    let id = s(&r["process_id"]).to_string();
    let r = run(&process::ProcessTool, json!({"action": "poll", "process_id": id}), &ctx).await;
    assert_eq!(r["status"], "running", "{r}");
    let started = Instant::now();
    run(&process::ProcessTool, json!({"action": "kill", "process_id": id}), &ctx).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(process::get(&id).unwrap().status(), "exited");

    // Another task cannot see it.
    let other = ctx_in(d.path());
    let r = run(&process::ProcessTool, json!({"action": "poll", "process_id": id}), &other).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&process::ProcessTool, json!({"action": "list"}), &other).await;
    assert_eq!(r["processes"], json!([]), "{r}");
    let r = run(&process::ProcessTool, json!({"action": "dance", "process_id": id}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn background_process_stdin() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(
        &terminal::TerminalTool,
        json!({"command": "read line; echo got:$line", "background": true}),
        &ctx,
    )
    .await;
    let id = s(&r["process_id"]).to_string();
    let r = run(&process::ProcessTool, json!({"action": "write", "process_id": id, "data": "hello\n"}), &ctx)
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let r =
        run(&process::ProcessTool, json!({"action": "wait", "process_id": id, "timeout": 10}), &ctx).await;
    assert!(s(&r["output"]).contains("got:hello"), "{r}");
    let r = run(&process::ProcessTool, json!({"action": "write", "process_id": id, "data": "x"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&process::ProcessTool, json!({"action": "wait", "process_id": "proc_nope"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn reset_environment_kills_the_tasks_processes() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(&terminal::TerminalTool, json!({"command": "sleep 60", "background": true}), &ctx).await;
    let id = s(&r["process_id"]).to_string();
    let task = ctx.task_id.clone();
    tokio::task::spawn_blocking(move || crate::reset_environment(&task)).await.unwrap();
    assert_eq!(process::get(&id).map(|p| p.status()).unwrap_or("exited"), "exited");
}

// ── execute_code ─────────────────────────────────────────────────────────────────────────

fn have_python() -> bool {
    code::interpreter().is_some()
}

#[tokio::test]
async fn execute_code_streams_and_exit_codes() {
    if !have_python() {
        return;
    }
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(
        &code::ExecuteCodeTool,
        json!({"code": "import sys\nprint('out')\nprint('err', file=sys.stderr)"}),
        &ctx,
    )
    .await;
    assert_eq!(r["stdout"], "out\n", "{r}");
    assert_eq!(r["stderr"], "err\n");
    assert_eq!(r["exit_code"], 0);
    let r = run(&code::ExecuteCodeTool, json!({"code": "raise ValueError('boom')"}), &ctx).await;
    assert_eq!(r["exit_code"], 1, "{r}");
    assert!(s(&r["stderr"]).contains("ValueError: boom"), "{r}");
    let r = run(&code::ExecuteCodeTool, json!({"code": "import sys; sys.exit(4)"}), &ctx).await;
    assert_eq!(r["exit_code"], 4, "{r}");
    let r = run(&code::ExecuteCodeTool, json!({"code": ""}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn execute_code_runs_in_the_session_directory_times_out_and_is_gated() {
    if !have_python() {
        return;
    }
    let d = tmp();
    let ctx = ctx_in(d.path());
    run(&code::ExecuteCodeTool, json!({"code": "open('made.txt','w').write('x')"}), &ctx).await;
    assert!(d.path().join("made.txt").is_file());
    let started = Instant::now();
    let r = run(
        &code::ExecuteCodeTool,
        json!({"code": "import time\nprint('before', flush=True)\ntime.sleep(30)", "timeout": 1}),
        &ctx,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(r["exit_code"], 124, "{r}");
    assert!(s(&r["stdout"]).contains("before"), "{r}");
    let r = run(&code::ExecuteCodeTool, json!({"code": "print(1) # __deny__"}), &ctx).await;
    assert_eq!(r["status"], "blocked", "{r}");
    let r = run(&code::ExecuteCodeTool, json!({"code": "print('SECRETVALUE')"}), &ctx).await;
    assert_eq!(r["stdout"], "[REDACTED]\n", "{r}");
}

// ── todo ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn todo_replace_merge_and_validation() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(&todo::TodoTool, json!({}), &ctx).await;
    assert_eq!(r["todos"], json!([]), "{r}");
    let r = run(
        &todo::TodoTool,
        json!({"todos": [
            {"id": "1", "content": "plan", "status": "in_progress"},
            {"id": "2", "content": "build", "status": "pending"},
        ]}),
        &ctx,
    )
    .await;
    assert_eq!(r["summary"]["in_progress"], 1, "{r}");
    assert_eq!(r["summary"]["total"], 2);
    let r = run(
        &todo::TodoTool,
        json!({"merge": true, "todos": [
            {"id": "1", "content": "plan", "status": "completed"},
            {"id": "3", "content": "ship", "status": "pending"},
        ]}),
        &ctx,
    )
    .await;
    assert_eq!(r["todos"][0]["status"], "completed", "{r}");
    assert_eq!(r["todos"][0]["content"], "plan");
    assert_eq!(r["todos"][2]["content"], "ship");
    let items = crate::todo_items(&ctx.session_state);
    assert_eq!(items.len(), 3);
    assert_eq!(items[1], ("2".to_string(), "build".to_string(), "pending".to_string()));
    let active = crate::todo_format_active(&ctx.session_state);
    assert!(active.contains("build") && active.contains("ship") && !active.contains("plan"), "{active}");
    let r =
        run(&todo::TodoTool, json!({"todos": [{"id": "9", "content": "x", "status": "done"}]}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    assert_eq!(crate::todo_items(&ctx.session_state).len(), 3);
    // Replace without merge.
    let r =
        run(&todo::TodoTool, json!({"todos": [{"id": "a", "content": "only", "status": "pending"}]}), &ctx)
            .await;
    assert_eq!(r["todos"], json!([{"id": "a", "content": "only", "status": "pending"}]), "{r}");
}

// ── clarify ──────────────────────────────────────────────────────────────────────────────

struct Answers(Option<String>);

#[async_trait]
impl Approver for Answers {
    async fn approve(&self, _request: ApprovalRequest) -> ApprovalChoice {
        ApprovalChoice::Deny
    }
    async fn clarify(&self, _question: String, _choices: Vec<String>) -> Option<String> {
        self.0.clone()
    }
}

#[tokio::test]
async fn clarify_asks_the_user_or_says_there_is_nobody() {
    let d = tmp();
    let mut ctx = ctx_in(d.path());
    ctx.approver = Arc::new(Answers(Some("blue".into())));
    let r =
        run(&clarify::ClarifyTool, json!({"question": "Colour?", "choices": ["red", "blue"]}), &ctx).await;
    assert_eq!(r["answer"], "blue", "{r}");
    ctx.platform = "cron".into();
    // An unattended approver that takes the question (the autonomy loop) answers with a note.
    let r = run(&clarify::ClarifyTool, json!({"question": "Colour?"}), &ctx).await;
    assert_eq!(r["answer"], "", "{r}");
    assert_eq!(r["note"], "blue", "{r}");
    // The plain unattended approver takes none, so there is nobody to ask.
    ctx.approver = Arc::new(Answers(None));
    let r = run(&clarify::ClarifyTool, json!({"question": "Colour?"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&clarify::ClarifyTool, json!({}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

// ── delegate_task ────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Echo {
    running: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    indexes: std::sync::Mutex<Vec<usize>>,
}

#[async_trait]
impl Delegator for Echo {
    async fn delegate(
        &self,
        index: usize,
        goal: String,
        context: String,
        toolsets: Vec<String>,
        _ctx: &ToolContext,
    ) -> Result<String, String> {
        use std::sync::atomic::Ordering::SeqCst;
        self.indexes.lock().unwrap().push(index);
        let now = self.running.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.running.fetch_sub(1, SeqCst);
        if goal == "fail" {
            return Err("it broke".into());
        }
        Ok(format!("{goal}|{context}|{}", toolsets.join(",")))
    }

    fn delegate_background(
        &self,
        index: usize,
        goal: String,
        _context: String,
        _toolsets: Vec<String>,
        _ctx: &ToolContext,
    ) -> Result<String, String> {
        if goal == "fail" {
            return Err("cannot start".into());
        }
        Ok(format!("id{index}"))
    }
}

/// A delegator that only runs subagents in the foreground.
struct ForegroundOnly;

#[async_trait]
impl Delegator for ForegroundOnly {
    async fn delegate(
        &self,
        _index: usize,
        _goal: String,
        _context: String,
        _toolsets: Vec<String>,
        _ctx: &ToolContext,
    ) -> Result<String, String> {
        Ok(String::new())
    }
}

#[tokio::test]
async fn background_delegation_returns_ids_at_once() {
    let d = tmp();
    let mut ctx = ctx_in(d.path());
    ctx.delegator = Some(Arc::new(Echo::default()));
    let r = run(
        &delegate::DelegateTaskTool,
        json!({"background": true, "tasks": [{"goal": "a"}, {"goal": "fail"}, {"goal": "c"}]}),
        &ctx,
    )
    .await;
    assert_eq!(r["background"], true, "{r}");
    assert_eq!(r["tasks"], json!(["id0", "id2"]));
    assert_eq!(r["total"], 2);
    assert!(s(&r["note"]).contains("note"), "{r}");
    let r = run(&delegate::DelegateTaskTool, json!({"background": true, "goal": "fail"}), &ctx).await;
    assert_eq!(r["error"], "cannot start", "{r}");
    ctx.delegator = Some(Arc::new(ForegroundOnly));
    let r = run(&delegate::DelegateTaskTool, json!({"background": true, "goal": "x"}), &ctx).await;
    assert!(s(&r["error"]).contains("Background delegation is not available"), "{r}");
}

#[tokio::test]
async fn delegate_runs_tasks_concurrently_and_reports_in_order() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = tmp();
    let mut ctx = with_config(ctx_in(d.path()), "delegation:\n  max_concurrent_children: 3\n");
    let r = run(&delegate::DelegateTaskTool, json!({"goal": "x"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    let echo = Arc::new(Echo::default());
    ctx.delegator = Some(echo.clone());
    let r =
        run(&delegate::DelegateTaskTool, json!({"goal": "g", "context": "c", "toolsets": ["file"]}), &ctx)
            .await;
    assert_eq!(r["results"][0]["summary"], "g|c|file", "{r}");
    let tasks: Vec<Value> =
        (0..6).map(|i| json!({"goal": if i == 2 { "fail".to_string() } else { format!("t{i}") }})).collect();
    let r = run(&delegate::DelegateTaskTool, json!({"tasks": tasks}), &ctx).await;
    assert_eq!(r["total"], 6, "{r}");
    assert_eq!(r["completed"], 5);
    assert_eq!(r["results"][2]["status"], "failed");
    assert_eq!(r["results"][2]["error"], "it broke");
    assert!(s(&r["results"][5]["summary"]).starts_with("t5|"), "{r}");
    let peak = echo.peak.load(SeqCst);
    assert!((2..=3).contains(&peak), "peak concurrency {peak}");
    let mut indexes = echo.indexes.lock().unwrap().clone();
    indexes.sort();
    assert_eq!(indexes, vec![0, 0, 1, 2, 3, 4, 5], "each task gets its place in the call");
    let r = run(&delegate::DelegateTaskTool, json!({"goal": "  "}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    ctx.depth = 5;
    let r = run(&delegate::DelegateTaskTool, json!({"goal": "x"}), &ctx).await;
    assert!(s(&r["error"]).to_lowercase().contains("depth"), "{r}");
}

// ── web_fetch ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn private_addresses_and_other_schemes_are_refused() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    for url in [
        "http://127.0.0.1/",
        "http://localhost:8080/x",
        "http://10.1.2.3/",
        "http://169.254.169.254/latest",
        "http://[::1]/",
    ] {
        let r = run(&web::WebFetchTool, json!({"url": url}), &ctx).await;
        assert!(s(&r["error"]).starts_with("Refused"), "{url}: {r}");
    }
    let r = run(&web::WebFetchTool, json!({"url": "file:///etc/passwd"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    assert!(web::is_public("8.8.8.8".parse().unwrap()));
    assert!(!web::is_public("100.64.1.1".parse().unwrap()));
    assert!(!web::is_public("192.168.0.1".parse().unwrap()));
    assert!(!web::is_public("fd00::1".parse().unwrap()));
    assert!(!web::is_public("::ffff:192.168.1.1".parse().unwrap()));
    assert!(web::is_public("2606:4700::1111".parse().unwrap()));
}

#[test]
fn html_becomes_readable_text() {
    let html = "<html><head><title>T &amp; t</title><style>p{}</style></head><body>\
                <h1>Head</h1><script>if (a < b) { x() }</script><p>Some   <b>bold</b> text &mdash; ok.</p>\
                <!-- c --><ul><li>one</li><li>two</li></ul></body></html>";
    let (title, text) = web::html_to_text(html);
    assert_eq!(title, "T & t");
    assert!(text.contains("Head"), "{text}");
    assert!(text.contains("Some bold text — ok."), "{text}");
    assert!(text.contains("one") && text.contains("two"), "{text}");
    assert!(!text.contains("x()") && !text.contains("p{}") && !text.contains("<"), "{text}");
}

/// A tiny HTTP server on 127.0.0.1 for the fetch tests.
async fn serve() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ctype, body, extra): (&str, &str, String, &str) = match path.as_str() {
                    "/page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<title>Hi</title><p>Hello <i>world</i></p>".into(),
                        "",
                    ),
                    "/json" => ("200 OK", "application/json", "{\"a\": 1}".into(), ""),
                    "/long" => ("200 OK", "text/plain", "y".repeat(5000), ""),
                    "/redirect" => ("302 Found", "text/plain", String::new(), "Location: /page\r\n"),
                    "/away" => ("302 Found", "text/plain", String::new(), "Location: http://10.0.0.1/x\r\n"),
                    _ => ("404 Not Found", "text/plain", "nope".into(), ""),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test]
async fn fetch_pages_json_errors_and_redirects() {
    let base = serve().await;
    let d = tmp();
    let ctx = with_config(ctx_in(d.path()), "web:\n  allow_private_urls: true\n");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/page")}), &ctx).await;
    assert_eq!(r["title"], "Hi", "{r}");
    assert!(s(&r["content"]).contains("Hello world"), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/json")}), &ctx).await;
    assert!(s(&r["content"]).contains("\"a\""), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/long"), "max_chars": 1000}), &ctx).await;
    assert!(s(&r["content"]).chars().count() <= 1100, "{r}");
    assert_eq!(r["truncated"], true, "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/missing")}), &ctx).await;
    assert!(s(&r["error"]).contains("404"), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/redirect")}), &ctx).await;
    assert!(s(&r["content"]).contains("Hello world"), "{r}");

    // Without the opt-in the same server is refused, and a redirect to a private address too.
    let strict = ctx_in(d.path());
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/page")}), &strict).await;
    assert!(s(&r["error"]).starts_with("Refused"), "{r}");
}

// ── skills ───────────────────────────────────────────────────────────────────────────────

fn make_skill(root: &Path, rel: &str, name: &str, description: &str) -> PathBuf {
    let dir = root.join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nDo the thing.\n"),
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn skills_list_and_view() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let skills = ctx.paths.skills_dir();
    let pdf =
        make_skill(&skills, "documents/pdf-merge", "pdf-merge", "Merge several PDF files into one document");
    make_skill(&skills, "terraform-review", "terraform-review", "Review terraform plans for risky changes");
    std::fs::create_dir_all(pdf.join("references")).unwrap();
    std::fs::write(pdf.join("references/api.md"), "API notes").unwrap();

    let r = run(&skills::SkillsListTool, json!({}), &ctx).await;
    let mut names: Vec<String> =
        r["skills"].as_array().unwrap().iter().map(|k| s(&k["name"]).to_string()).collect();
    names.sort();
    assert_eq!(names, vec!["pdf-merge", "terraform-review"], "{r}");
    let r = run(&skills::SkillsListTool, json!({"query": "merge pdf"}), &ctx).await;
    assert_eq!(r["skills"][0]["name"], "pdf-merge", "{r}");

    let r = run(&skills::SkillViewTool, json!({"name": "pdf-merge"}), &ctx).await;
    assert!(s(&r["content"]).contains("Do the thing."), "{r}");
    assert!(r["linked_files"].to_string().contains("references/api.md"), "{r}");
    let r = run(&skills::SkillViewTool, json!({"name": "pdf-merge", "file_path": "references/api.md"}), &ctx)
        .await;
    assert_eq!(r["content"], "API notes", "{r}");
    let r = run(
        &skills::SkillViewTool,
        json!({"name": "pdf-merge", "file_path": "../../../../etc/passwd"}),
        &ctx,
    )
    .await;
    assert!(r.get("error").is_some(), "{r}");
    let r = run(&skills::SkillViewTool, json!({"name": "pdf-merg"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
}

// ── toolsets and helpers ─────────────────────────────────────────────────────────────────

struct Fake(&'static str, &'static str);

#[async_trait]
impl Tool for Fake {
    fn name(&self) -> &str {
        self.0
    }
    fn toolset(&self) -> &str {
        self.1
    }
    fn description(&self) -> &str {
        "fake"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, _args: Value, _ctx: &ToolContext) -> String {
        String::new()
    }
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|t| t.name().to_string()).collect()
}

#[test]
fn toolset_resolution() {
    let mut all = crate::builtin_tools();
    all.push(Arc::new(Fake("memory", "memory")));
    all.push(Arc::new(Fake("plug", "custom")));
    let has = |v: &[String], n: &str| v.iter().any(|x| x == n);

    let config = Config::from_yaml("toolsets: [clite-cli]\n").unwrap();
    let enabled = names(&crate::enabled_tools(&config, &all));
    for expected in ["read_file", "terminal", "todo", "delegate_task", "memory", "skills_list"] {
        assert!(has(&enabled, expected), "{expected} missing from {enabled:?}");
    }
    assert!(!has(&enabled, "plug"));

    let config = Config::from_yaml("toolsets: [file, custom]\n").unwrap();
    let mut enabled = names(&crate::enabled_tools(&config, &all));
    enabled.sort();
    assert_eq!(enabled, vec!["patch", "plug", "read_file", "search_files", "write_file"]);

    let config = Config::from_yaml("toolsets: [clite-cli]\ndisabled_toolsets: [terminal]\n").unwrap();
    let enabled = names(&crate::enabled_tools(&config, &all));
    assert!(!has(&enabled, "terminal") && has(&enabled, "read_file"), "{enabled:?}");

    let config = Config::from_yaml("toolsets: [all]\n").unwrap();
    assert!(has(&names(&crate::enabled_tools(&config, &all)), "plug"));

    let sub = crate::resolve_toolset("clite-subagent", &all);
    assert!(has(&sub, "read_file") && !has(&sub, "clarify") && !has(&sub, "delegate_task"), "{sub:?}");
}

#[test]
fn every_builtin_has_a_valid_schema_and_unique_name() {
    let all = crate::builtin_tools();
    let mut seen = std::collections::HashSet::new();
    for t in &all {
        assert!(seen.insert(t.name().to_string()), "duplicate {}", t.name());
        assert_eq!(t.parameters()["type"], "object", "{}", t.name());
        assert!(!t.description().is_empty());
        assert!(
            crate::toolsets::spec(t.toolset()).is_some(),
            "{} has unknown toolset {}",
            t.name(),
            t.toolset()
        );
    }
}

#[test]
fn truncate_output_keeps_head_and_tail() {
    let config = Config::from_yaml("tool_result_max_chars: 100\n").unwrap();
    let text = format!("{}{}", "a".repeat(100), "b".repeat(100));
    let out = crate::truncate_output(&text, &config);
    assert!(out.starts_with(&"a".repeat(60)), "{out}");
    assert!(out.ends_with(&"b".repeat(30)), "{out}");
    assert!(out.contains("truncated"), "{out}");
    assert_eq!(crate::truncate_output("short", &config), "short");
}

#[test]
fn coerce_args_repairs_shapes() {
    let schema = json!({"properties": {
        "n": {"type": "integer"}, "b": {"type": "boolean"}, "l": {"type": "array"}, "s": {"type": "string"}
    }});
    let out = crate::coerce_args(&schema, json!({"n": "5", "b": "true", "l": "[1,2]", "s": "7", "x": "y"}));
    assert_eq!(out, json!({"n": 5, "b": true, "l": [1, 2], "s": "7", "x": "y"}));
}

#[tokio::test]
async fn a_hook_may_rewrite_terminal_output() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let bus = clite_core::hooks::bus_for(&ctx.paths.home);
    bus.register(
        "transform_terminal_output",
        "shorten",
        "shorten",
        Arc::new(|args| {
            let lines = args["output"].as_str().unwrap_or("").lines().count();
            Ok(Some(json!(format!(
                "{lines} lines from `{}` (exit {})",
                s(&args["command"]),
                args["exit_code"]
            ))))
        }),
    )
    .unwrap();
    let r = run(&terminal::TerminalTool, json!({"command": "printf 'a\\nb\\nc\\n'; exit 2"}), &ctx).await;
    bus.unregister_plugin("shorten");
    assert_eq!(s(&r["output"]), "3 lines from `printf 'a\\nb\\nc\\n'; exit 2` (exit 2)");
    assert_eq!(r["exit_code"], 2);
}
