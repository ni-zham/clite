use super::*;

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

/// A program a command leaves running keeps its output: it is not ended by its next word.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_a_command_leaves_running_goes_on() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let done = d.path().join("done");
    let command = format!("(sleep 2.5; echo word; echo word; touch {}) & echo started", done.display());
    let r = run(&terminal::TerminalTool, json!({"command": command}), &ctx).await;
    assert_eq!(s(&r["output"]).trim_end(), "started", "{r}");
    for _ in 0..100 {
        if done.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the program left running was ended");
}

/// Nobody waits any more (the tool's future is dropped): the command does not run on alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_command_nobody_waits_for_is_ended() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let ran = d.path().join("ran");
    let command = format!("sleep 1; touch {}", ran.display());
    let call = terminal::TerminalTool.call(json!({"command": command}), &ctx);
    assert!(tokio::time::timeout(Duration::from_millis(300), call).await.is_err());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!ran.exists(), "the command ran on");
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

async fn start(command: &str, ctx: &ToolContext) -> String {
    let r = run(&terminal::TerminalTool, json!({"command": command, "background": true}), ctx).await;
    s(&r["process_id"]).to_string()
}

/// A process that does not read its input holds up neither the tool nor anybody else.
#[tokio::test]
async fn writing_to_a_process_that_does_not_read_gives_up_waiting() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let id = start("sleep 60", &ctx).await;
    let started = Instant::now();
    let args = json!({"action": "write", "process_id": id, "data": "x".repeat(1_000_000)});
    let r = run(&process::ProcessTool, args, &ctx).await;
    assert_eq!(r["written"], false, "{r}");
    assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
    run(&process::ProcessTool, json!({"action": "kill", "process_id": id}), &ctx).await;
    assert_eq!(process::get(&id).unwrap().status(), "exited");
}

/// A leader that ends when asked can leave a child behind that does not.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn kill_reaches_a_child_that_ignores_the_request() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let survived = d.path().join("survived");
    let command = format!(
        "(trap '' TERM; echo ready; sleep 4; touch {}) & trap 'exit 0' TERM; wait",
        survived.display()
    );
    let id = start(&command, &ctx).await;
    for _ in 0..100 {
        let r = run(&process::ProcessTool, json!({"action": "poll", "process_id": id}), &ctx).await;
        if s(&r["output"]).contains("ready") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    run(&process::ProcessTool, json!({"action": "kill", "process_id": id}), &ctx).await;
    tokio::time::sleep(Duration::from_millis(4200)).await;
    assert!(!survived.exists(), "the child went on");
}

#[tokio::test]
async fn reset_environment_kills_the_tasks_processes() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let r = run(&terminal::TerminalTool, json!({"command": "sleep 60", "background": true}), &ctx).await;
    let id = s(&r["process_id"]).to_string();
    let task = ctx.task_id.clone();
    tokio::task::spawn_blocking(move || crate::reset_environment(&task)).await.unwrap();
    assert!(process::get(&id).is_none(), "an ended task's processes are forgotten");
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
