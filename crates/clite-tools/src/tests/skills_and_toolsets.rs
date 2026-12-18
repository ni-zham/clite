use super::*;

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

#[test]
fn conditional_activation() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    let root = ctx.paths.skills_dir();
    let write = |name: &str, extra: &str| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Does {name}.\n{extra}---\n\nBody.\n"),
        )
        .unwrap();
    };
    write("needs-terminal", "metadata:\n  clite:\n    requires_toolsets: [terminal]\n");
    write("manual-search", "metadata:\n  clite:\n    fallback_for_tools: [web_search]\n");
    // hermes-only keys apply, a clite key of the same name wins.
    write(
        "needs-both",
        "metadata:\n  hermes:\n    requires_tools: [read_file, terminal]\n    fallback_for_toolsets: [web]\n  clite:\n    requires_tools: read_file\n",
    );
    write("plain", "");
    let skills = skills::discover_skills(d.path(), &ctx.paths, &ctx.config, false, false);
    let both = skills.iter().find(|s| s.name == "needs-both").unwrap();
    assert_eq!(both.activation.requires_tools, ["read_file"]);
    assert_eq!(both.activation.fallback_for_toolsets, ["web"]);

    let names = |tools: &[&str], toolsets: &[&str]| -> Vec<String> {
        skills::visible_skills(skills.clone(), tools, toolsets).into_iter().map(|s| s.name).collect()
    };
    assert_eq!(names(&[], &[]), ["manual-search", "plain"]);
    assert_eq!(names(&["web_search", "read_file"], &["terminal"]), ["needs-both", "needs-terminal", "plain"]);
    assert_eq!(names(&["read_file"], &["web"]), ["manual-search", "plain"]);
    // A fallback hides only when everything it stands in for is there.
    let partial =
        skills::Activation { fallback_for_tools: vec!["a".into(), "b".into()], ..Default::default() };
    assert!(partial.allows(&["a"], &[] as &[&str]));
    assert!(!partial.allows(&["a", "b"], &[] as &[&str]));
}
