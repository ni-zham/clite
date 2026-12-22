use super::*;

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

#[cfg(unix)]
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

/// Subagents work in parallel: of edits of one file at the same time, none may be lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_of_one_file_at_the_same_time_all_arrive() {
    let d = tmp();
    let before: String = (0..40).map(|n| format!("line {n}\n")).collect();
    std::fs::write(d.path().join("shared.txt"), &before).unwrap();
    let edits = (0..40).map(|n| {
        let ctx = ctx_in(d.path());
        tokio::spawn(async move {
            // The one-file and the many-file form, by turns.
            let args = match n % 2 {
                0 => json!({"path": "shared.txt", "old_string": format!("line {n}\n"), "new_string": format!("edited {n}\n")}),
                _ => json!({"mode": "patch", "patch": format!("*** Update File: shared.txt\n-line {n}\n+edited {n}\n")}),
            };
            run(&file::PatchTool, args, &ctx).await
        })
    });
    for edit in edits.collect::<Vec<_>>() {
        let r = edit.await.unwrap();
        assert!(r.get("error").is_none(), "{r}");
    }
    let after: String = (0..40).map(|n| format!("edited {n}\n")).collect();
    assert_eq!(std::fs::read_to_string(d.path().join("shared.txt")).unwrap(), after);
}

#[tokio::test]
async fn a_patch_does_not_damage_what_is_not_utf8() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    // Latin-1: "café" and a line to change.
    let latin = b"caf\xe9\nold\n".to_vec();
    std::fs::write(d.path().join("latin.txt"), &latin).unwrap();
    let r =
        run(&file::PatchTool, json!({"path": "latin.txt", "old_string": "old", "new_string": "new"}), &ctx)
            .await;
    assert!(s(&r["error"]).contains("not UTF-8"), "{r}");
    // Deleting it is fine, and a patch that fails later leaves every byte in place.
    let patch = "*** Delete File: latin.txt\n*** Update File: missing.txt\n-a\n+b\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert_eq!(r["rolled_back"], true, "{r}");
    assert_eq!(std::fs::read(d.path().join("latin.txt")).unwrap(), latin);
}

#[tokio::test]
async fn a_patch_of_several_files_changes_all_of_them_or_none() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    std::fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
    // Two blocks of one file build on each other; the last file cannot be written, since its
    // directory is a file.
    let patch =
        "*** Update File: a.txt\n-one\n+1\n*** Update File: a.txt\n-two\n+2\n*** Add File: a.txt/b\n+x\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert_eq!(r["rolled_back"], true, "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "one\ntwo\n");
    let patch = "*** Update File: a.txt\n-one\n+1\n*** Update File: a.txt\n-two\n+2\n";
    let r = run(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &ctx).await;
    assert_eq!(r["count"], 2, "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "1\n2\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_keeps_a_link_and_refuses_what_is_no_file() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    std::fs::write(d.path().join("real.txt"), "old").unwrap();
    std::os::unix::fs::symlink(d.path().join("real.txt"), d.path().join("link.txt")).unwrap();
    let r = run(&file::WriteFileTool, json!({"path": "link.txt", "content": "new"}), &ctx).await;
    assert!(r.get("error").is_none(), "{r}");
    assert!(d.path().join("link.txt").is_symlink());
    assert_eq!(std::fs::read_to_string(d.path().join("real.txt")).unwrap(), "new");

    std::fs::create_dir(d.path().join("dir")).unwrap();
    let r = run(&file::WriteFileTool, json!({"path": "dir", "content": "x"}), &ctx).await;
    assert!(s(&r["error"]).contains("it is a directory"), "{r}");
}
