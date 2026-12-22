use super::*;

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
    async fn clarify(&self, _question: String, _choices: Vec<ClarifyChoice>) -> Option<String> {
        self.0.clone()
    }
}

#[test]
fn clarify_choices_take_strings_or_labels_with_descriptions() {
    let choices = clarify::parse_choices(Some(&json!([
        "main",
        {"label": "dev", "description": "the  work\nbranch"},
        {"description": "no label"},
        "main",
        "  ",
        {"label": "staging"},
        {"label": "prod"},
        "extra",
    ])));
    let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["main", "dev", "staging", "prod"],
        "blank, unlabeled and repeated ones dropped, 4 at most"
    );
    assert_eq!(choices[1].description, "the work branch");
    assert_eq!(choices[0].description, "");
    let long = "x".repeat(200);
    let cut = clarify::parse_choices(Some(&json!([long])));
    assert_eq!(cut[0].label.chars().count(), clarify::MAX_LABEL_CHARS);
    assert!(clarify::parse_choices(Some(&json!("main"))).is_empty());
    assert!(clarify::parse_choices(None).is_empty());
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
async fn a_run_that_ends_with_its_answer_waits_for_its_subagents() {
    let d = tmp();
    let mut ctx = with_config(ctx_in(d.path()), "delegation:\n  max_spawn_depth: 2\n");
    ctx.delegator = Some(Arc::new(Echo::default()));
    let goal = json!({"background": true, "goal": "x"});
    let mut endings = vec![ctx.clone(), ctx.clone(), ctx.clone()];
    endings[0].platform = "cron".into();
    endings[1].platform = "a2a".into();
    endings[2].depth = 1;
    for ctx in endings {
        let r = run(&delegate::DelegateTaskTool, goal.clone(), &ctx).await;
        assert_eq!(r["completed"], 1, "{} {}: {r}", ctx.platform, ctx.depth);
        assert!(r.get("background").is_none());
    }
    assert_eq!(run(&delegate::DelegateTaskTool, goal, &ctx).await["background"], true);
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
