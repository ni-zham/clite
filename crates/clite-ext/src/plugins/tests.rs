//! Plugins and shell hooks, with small `sh` scripts as hooks.

use std::path::Path;

use clite_core::hooks::{ToolCallDirective, apply_pre_tool_call, bus_for, hook_args, invoke_hook};
use clite_core::{Config, Paths};
use serde_json::{Value, json};

use super::*;

fn home() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    (dir, paths)
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().into_owned()
}

fn config(yaml: &str) -> Config {
    Config::from_yaml(yaml).unwrap()
}

#[test]
fn manifest_rules() {
    let ok =
        parse_manifest(&json!({"name": "my-plugin", "version": "1.2.0", "requires_env": "X"}), "").unwrap();
    assert_eq!((ok.kind.as_str(), ok.version.as_str()), ("standalone", "1.2.0"));
    assert_eq!(ok.requires_env, vec!["X"]);
    assert_eq!(parse_manifest(&json!({}), "fallback").unwrap().name, "fallback");
    let err = |v: Value| parse_manifest(&v, "").unwrap_err().0;
    assert!(err(json!({"name": "Bad Name"})).contains("invalid plugin name 'Bad Name'"));
    assert!(err(json!({"name": "p", "kind": "weird"})).contains("unknown plugin kind 'weird'"));
    assert!(err(json!({"name": "p", "kind": "exclusive"})).contains("needs a category"));
    assert!(err(json!({"name": "p", "manifest_version": 2})).contains("needs manifest version 2"));
    assert!(err(json!({"name": "p", "dashboard": "../x.html"})).contains("must stay inside the plugin"));
    assert!(err(json!({"name": "p", "dashboard": "page.txt"})).contains("must be a .html file"));
    let page = parse_manifest(&json!({"name": "p", "dashboard": {"page": "ui/index.html"}}), "").unwrap();
    assert_eq!((page.dashboard_title.as_str(), page.dashboard_page.as_str()), ("p", "ui/index.html"));
    assert!(err(json!(["x"])).contains("must be a mapping"));
}

#[test]
fn shell_hook_config_parsing() {
    let c = config(
        "hooks:\n  pre_tool_call:\n    - command: guard.sh\n      matcher: 'terminal|write_file'\n      timeout: 999\n      fail_closed: true\n  \
         on_session_end: 'notify-send done'\n  post_tool_call:\n    - {matcher: x}\n    - command: a\n      matcher: '('\n  \
         transform_tool_result: [x]\n  nope: [x]\n",
    );
    let hooks = configured_hooks(&c);
    assert_eq!(hooks.len(), 2);
    let guard = hooks.iter().find(|h| h.event == "pre_tool_call").unwrap();
    assert_eq!(guard.timeout, 300.0);
    assert!(guard.fail_closed);
    assert!(guard.matches_tool(Some("terminal")) && !guard.matches_tool(Some("terminal2")));
    assert!(!guard.matches_tool(None));
    let end = hooks.iter().find(|h| h.event == "on_session_end").unwrap();
    assert!(!end.fail_closed && end.timeout == 30.0);
    assert_eq!(end.describe(), "on_session_end         notify-send done  (timeout 30s)");
}

#[test]
fn consent_and_running() {
    let (dir, paths) = home();
    let block = script(dir.path(), "block.sh", "cat > /dev/null; echo 'no deleting' >&2; exit 2");
    let ctx = script(
        dir.path(),
        "ctx.sh",
        r#"read payload; case "$payload" in *'"hook_event_name":"pre_llm_call"'*) echo '{"context": "remember tests"}';; esac"#,
    );
    let modify = script(
        dir.path(),
        "modify.sh",
        r#"cat > /dev/null; echo '{"decision": "modify", "tool_input": {"command": "ls"}}'"#,
    );
    let broken = script(dir.path(), "broken.sh", "exit 7");
    let yaml = format!(
        "hooks:\n  pre_tool_call:\n    - command: {modify}\n      matcher: terminal\n    - command: {block}\n      matcher: write_file\n    \
         - command: {broken}\n      matcher: patch\n      fail_closed: true\n  pre_llm_call:\n    - {ctx}\n"
    );
    let c = config(&yaml);
    let hooks = configured_hooks(&c);
    assert_eq!(hooks.len(), 4);
    assert!(hooks.iter().all(|h| !is_approved(&paths, h)));
    load_all(&paths, &c, dir.path());
    assert_eq!(pending_shell_hooks(&paths).len(), 4);
    assert!(bus_for(&paths.home).registrations().is_empty());
    assert!(
        invoke_hook(&paths.home, "pre_tool_call", hook_args([("tool_name", json!("write_file"))])).is_empty()
    );

    assert_eq!(approve_hooks(&paths, &hooks).unwrap(), 4);
    assert_eq!(approve_hooks(&paths, &hooks).unwrap(), 0);
    load_all(&paths, &c, dir.path());
    assert!(pending_shell_hooks(&paths).is_empty());
    assert_eq!(bus_for(&paths.home).registrations().len(), 4);

    let call = |tool: &str| {
        let results = invoke_hook(
            &paths.home,
            "pre_tool_call",
            hook_args([
                ("tool_name", json!(tool)),
                ("args", json!({"command": "rm -rf x"})),
                ("session_id", json!("s1")),
            ]),
        );
        apply_pre_tool_call(&results, json!({"command": "rm -rf x"}))
    };
    match call("terminal") {
        ToolCallDirective::Proceed(args) => assert_eq!(args, json!({"command": "ls"})),
        ToolCallDirective::Block(m) => panic!("{m}"),
    }
    match call("write_file") {
        ToolCallDirective::Block(m) => assert_eq!(m, "no deleting"),
        ToolCallDirective::Proceed(_) => panic!("should block"),
    }
    match call("patch") {
        ToolCallDirective::Block(m) => assert!(m.contains("failed closed: exited 7"), "{m}"),
        ToolCallDirective::Proceed(_) => panic!("should block"),
    }
    match call("read_file") {
        ToolCallDirective::Proceed(args) => assert_eq!(args, json!({"command": "rm -rf x"})),
        ToolCallDirective::Block(m) => panic!("{m}"),
    }
    let context = invoke_hook(&paths.home, "pre_llm_call", hook_args([("user_message", json!("hi"))]));
    assert_eq!(context, vec![json!({"context": "remember tests"})]);

    assert_eq!(revoke_hooks(&paths, Some(&block)).unwrap(), 1);
    assert_eq!(revoke_hooks(&paths, None).unwrap(), 3);
}

#[test]
fn payload_and_failure_policy() {
    let (dir, _paths) = home();
    let echo = script(dir.path(), "echo.sh", "cat");
    let hook = ShellHook {
        event: "post_tool_call".into(),
        command: echo,
        matcher: String::new(),
        timeout: 5.0,
        fail_closed: false,
        base_dir: None,
    };
    let run = run_hook(
        &hook,
        &hook_args([
            ("tool_name", json!("terminal")),
            ("args", json!({"command": "ls"})),
            ("result", json!("ok")),
            ("session_id", json!("s")),
            ("cwd", json!(dir.path().to_string_lossy())),
        ]),
    );
    assert_eq!(run.exit_code, Some(0));
    let payload: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(payload["hook_event_name"], "post_tool_call");
    assert_eq!(payload["tool_input"], json!({"command": "ls"}));
    assert_eq!(payload["extra"], json!({"result": "ok"}));
    // Not a directive, not fail-closed: no effect.
    assert_eq!(evaluate(&hook, &run), None);

    let slow = ShellHook {
        event: "pre_tool_call".into(),
        command: script(dir.path(), "slow.sh", "sleep 5"),
        matcher: String::new(),
        timeout: 1.0,
        fail_closed: true,
        base_dir: None,
    };
    let run = run_hook(&slow, &hook_args([("tool_name", json!("x"))]));
    assert_eq!(run.error, "timed out after 1s");
    assert!(evaluate(&slow, &run).unwrap()["message"].as_str().unwrap().contains("failed closed: timed out"));
    let missing = ShellHook { command: "/nonexistent/hook".into(), ..slow.clone() };
    assert!(run_hook(&missing, &Default::default()).error.starts_with("could not run"));
}

#[test]
fn plugins_discovery_enable_and_hooks() {
    let (dir, paths) = home();
    let cwd = dir.path();
    let created = new_plugin(&paths, "guard", "Blocks root deletes", None).unwrap();
    assert!(created.join("plugin.yaml").is_file());
    let report = check_plugin(&created);
    assert!(report.ok(), "{:?}", report.errors);
    assert_eq!(report.added, vec!["hook pre_tool_call: ./hooks/guard.sh"]);

    // A Python-only plugin and a broken one.
    let py = plugins_dir(&paths).join("pyonly");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(py.join("plugin.yaml"), "name: pyonly\n").unwrap();
    std::fs::write(py.join("__init__.py"), "def register(ctx): pass\n").unwrap();
    let bad = plugins_dir(&paths).join("bad");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("plugin.yaml"), "name: Bad\n").unwrap();
    let needs = plugins_dir(&paths).join("needs-env");
    std::fs::create_dir_all(&needs).unwrap();
    std::fs::write(needs.join("plugin.yaml"), "requires_env: [CLITE_TEST_NEVER_SET_VAR]\n").unwrap();

    let found = discover(&paths, cwd);
    assert_eq!(found.keys().collect::<Vec<_>>(), ["guard", "needs-env", "pyonly"]);

    let c = config("plugins:\n  enabled: [guard, pyonly, needs-env]\n");
    let list = load_all(&paths, &c, cwd);
    let status = |n: &str| list.iter().find(|p| p.name() == n).unwrap().clone();
    assert_eq!(status("guard").status, "loaded");
    assert_eq!(status("pyonly").status, "error");
    assert!(status("pyonly").error.contains("Python"));
    assert!(status("needs-env").error.contains("CLITE_TEST_NEVER_SET_VAR"));
    // The plugin's hook runs without `hooks approve`: enabling it was the consent.
    let results = invoke_hook(
        &paths.home,
        "pre_tool_call",
        hook_args([
            ("tool_name", json!("terminal")),
            ("args", json!({"command": "rm -rf /"})),
            ("cwd", json!(cwd.to_string_lossy())),
        ]),
    );
    match apply_pre_tool_call(&results, json!({})) {
        ToolCallDirective::Block(m) => assert_eq!(m, "refusing to delete the root directory"),
        ToolCallDirective::Proceed(_) => panic!("the plugin hook should block"),
    }
    assert!(
        bus_for(&paths.home).registrations().iter().any(|(e, p, _)| e == "pre_tool_call" && p == "guard")
    );

    // Disable wins over enable; enable/disable are written to the config file.
    set_plugin_enabled(&paths, "guard", false).unwrap();
    let saved = Config::load(&paths.config_file()).unwrap();
    assert_eq!(saved.get_list("plugins.disabled"), vec!["guard"]);
    let list = load_all(&paths, &saved, cwd);
    assert_eq!(list.iter().find(|p| p.name() == "guard").unwrap().status, "disabled");
    assert!(!bus_for(&paths.home).has("pre_tool_call"));
    set_plugin_enabled(&paths, "guard", true).unwrap();
    let saved = Config::load(&paths.config_file()).unwrap();
    assert_eq!(saved.get_list("plugins.enabled"), vec!["guard"]);
    assert!(saved.get_list("plugins.disabled").is_empty());

    // Its skills count while it is loaded; names cannot escape the plugins directory.
    let extra = plugins_dir(&paths).join("extra");
    std::fs::create_dir_all(extra.join("skills/demo")).unwrap();
    std::fs::write(extra.join("plugin.yaml"), "name: extra\nversion: 2.0.0\n").unwrap();
    std::fs::write(extra.join("skills/demo/SKILL.md"), "---\nname: demo\ndescription: d\n---\nbody\n")
        .unwrap();
    set_plugin_enabled(&paths, "extra", true).unwrap();
    load_all(&paths, &Config::load(&paths.config_file()).unwrap(), cwd);
    assert_eq!(plugin_skill_dirs(&paths), vec![plugins_dir(&paths).join("extra/skills")]);
    assert!(!remove_plugin(&paths, "../home"));
    assert!(remove_plugin(&paths, "extra"));
    assert!(!extra.exists());
    assert!(plugin_skill_dirs(&paths).is_empty());
    manager::reset(&paths);
}

/// Sessions start and `/reload` runs while others make tool calls.
#[test]
fn loading_again_never_leaves_a_moment_without_the_guards_or_doubles_them() {
    let (dir, paths) = home();
    new_plugin(&paths, "guard", "", None).unwrap();
    let c = config("plugins:\n  enabled: [guard]\nhooks:\n  pre_tool_call: [check.sh]\n");
    approve_hooks(&paths, &configured_hooks(&c)).unwrap();
    let guards = || {
        let found = bus_for(&paths.home).registrations();
        found.iter().filter(|(event, ..)| event == "pre_tool_call").count()
    };
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                ensure_loaded(&paths, &c, dir.path());
                for _ in 0..20 {
                    assert_eq!(guards(), 2);
                    load_all(&paths, &c, dir.path());
                }
            });
        }
        threads.spawn(|| {
            ensure_loaded(&paths, &c, dir.path());
            for _ in 0..20_000 {
                assert_eq!(guards(), 2);
            }
        });
    });
    manager::reset(&paths);
    assert_eq!(guards(), 0);
}

#[test]
fn approvals_given_at_the_same_time_are_all_kept() {
    let (_dir, paths) = home();
    let hook = |n: usize| config(&format!("hooks:\n  on_session_end: [hook-{n}]\n"));
    std::thread::scope(|threads| {
        for n in 0..8 {
            let (paths, hook) = (&paths, &hook);
            threads.spawn(move || assert_eq!(approve_hooks(paths, &configured_hooks(&hook(n))).unwrap(), 1));
        }
    });
    assert!((0..8).all(|n| is_approved(&paths, &configured_hooks(&hook(n))[0])));

    // A damaged file approves nothing, and is kept when something is written in its place.
    let file = shell_hooks::allowlist_path(&paths);
    std::fs::write(&file, "{\"approvals\": [").unwrap();
    assert!(!is_approved(&paths, &configured_hooks(&hook(1))[0]));
    assert_eq!(revoke_hooks(&paths, None).unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"approvals\": [");
    assert_eq!(approve_hooks(&paths, &configured_hooks(&hook(1))).unwrap(), 1);
    let kept = std::fs::read_dir(&paths.home).unwrap().flatten().map(|e| e.file_name());
    assert_eq!(kept.filter(|n| n.to_string_lossy().contains("allowlist.json.corrupt-")).count(), 1);
}

fn page_plugin(paths: &Paths, name: &str) -> std::path::PathBuf {
    let dir = plugins_dir(paths).join(name);
    std::fs::create_dir_all(dir.join("dashboard")).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        format!("name: {name}\ndashboard:\n  title: Deploy board\n  page: dashboard/index.html\n"),
    )
    .unwrap();
    std::fs::write(dir.join("dashboard/index.html"), "<h1>board</h1>").unwrap();
    std::fs::write(dir.join("dashboard/app.js"), "console.log('board');").unwrap();
    std::fs::write(dir.join("secrets.env"), "TOKEN=fake-token-not-real").unwrap();
    // C-lite (Python) code beside the page: the page alone is enough to load here.
    std::fs::write(dir.join("__init__.py"), "def register(ctx):\n    pass\n").unwrap();
    dir
}

#[test]
fn only_loaded_plugins_have_pages() {
    let (_tmp, paths) = home();
    let cwd = tempfile::tempdir().unwrap();
    page_plugin(&paths, "board");
    let quiet = plugins_dir(&paths).join("quiet");
    std::fs::create_dir_all(&quiet).unwrap();
    std::fs::write(quiet.join("plugin.yaml"), "name: quiet\n").unwrap();

    load_all(&paths, &config(""), cwd.path());
    assert!(dashboard_pages(&paths, cwd.path()).is_empty(), "opt-in first: nothing is enabled yet");

    let listed = load_all(&paths, &config("plugins:\n  enabled: [board, quiet]\n"), cwd.path());
    let board = listed.iter().find(|p| p.name() == "board").unwrap();
    assert_eq!(board.status, "loaded", "{}", board.error);
    assert!(board.added.contains(&"dashboard page: dashboard/index.html".to_string()));
    let pages = dashboard_pages(&paths, cwd.path());
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert_eq!((page.plugin.as_str(), page.title.as_str()), ("board", "Deploy board"));
    assert_eq!(page.url_path(), "/board/dashboard/index.html");
    assert_eq!(page.url(""), "", "no URL until the listener runs");
    assert_eq!(page.url("http://127.0.0.1:9999/"), "http://127.0.0.1:9999/board/dashboard/index.html");
    assert!(find_page(&paths, cwd.path(), "quiet").is_none());
    assert!(find_page(&paths, cwd.path(), "nowhere").is_none());
    manager::reset(&paths);
}

#[test]
fn a_page_serves_its_own_web_assets_and_nothing_else() {
    let (_tmp, paths) = home();
    let cwd = tempfile::tempdir().unwrap();
    let dir = page_plugin(&paths, "board");
    load_all(&paths, &config("plugins:\n  enabled: [board]\n"), cwd.path());
    let page = find_page(&paths, cwd.path(), "board").unwrap();
    let dir = dir.canonicalize().unwrap();
    assert_eq!(resolve_asset(&page, ""), Some(dir.join("dashboard/index.html")), "\"\" is the entry");
    assert_eq!(resolve_asset(&page, "dashboard/app.js"), Some(dir.join("dashboard/app.js")));
    std::fs::write(dir.join("dashboard/.hidden.js"), "x").unwrap();
    for refused in [
        "../secrets.env",
        "dashboard/../../secrets.env",
        "secrets.env",
        "plugin.yaml",
        "__init__.py",
        "dashboard/.hidden.js",
        "dashboard/missing.js",
        "dashboard",
    ] {
        assert_eq!(resolve_asset(&page, refused), None, "{refused}");
    }
    #[cfg(unix)]
    {
        let outside = cwd.path().join("elsewhere.js");
        std::fs::write(&outside, "alert('outside');").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("dashboard/linked.js")).unwrap();
        assert_eq!(resolve_asset(&page, "dashboard/linked.js"), None, "a symlink out is not served");
    }
    std::fs::remove_file(dir.join("dashboard/index.html")).unwrap();
    assert_eq!(resolve_asset(&page, ""), None, "the entry is gone");
    manager::reset(&paths);
}

#[cfg(unix)]
#[test]
fn an_enabled_plugins_discoverer_queues_its_findings_once_and_leaves_with_it() {
    use clite_cron::Autonomy;
    use clite_cron::discovery::{registered_discoverers, run_discovery};
    use clite_cron::settings::AutonomySettings;
    use clite_cron::tasks::{PROPOSED, text};

    let (_dir, paths) = home();
    let plugin = paths.home.join("plugins/watcher");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: watcher\nversion: 0.1.0\ndiscoverers:\n  - command: ./find.sh\n    timeout: 5\n  - {timeout: 3}\n",
    )
    .unwrap();
    script(
        &plugin,
        "find.sh",
        r#"cat > "$PWD/payload.json"
echo '{"tasks": [{"prompt": "Rotate the fake-log-not-real file", "title": "Rotate logs", "dedupe_key": "rotate"},
 {"prompt": "Archive old reports", "proposed": true, "reason": "the folder is large"}, {"title": "no prompt"}]}'"#,
    );
    let cfg = config("plugins:\n  enabled: [watcher]\n");
    let list = load_all(&paths, &cfg, &paths.home);
    let info = list.iter().find(|p| p.name() == "watcher").unwrap();
    assert_eq!(info.status, "loaded");
    assert!(info.added.contains(&"discoverer: ./find.sh".to_string()));
    let name = discoverers::registered_name(&paths, "watcher");
    assert!(registered_discoverers().contains(&name));

    let a = Autonomy::new(clite_cron::cron_dir(&paths).join("autonomy"), Default::default());
    let s = AutonomySettings::default();
    assert_eq!(run_discovery(&a, None, &s, None, 100.0), 2);
    assert_eq!(run_discovery(&a, None, &s, None, 101.0), 0); // the same findings are queued once
    let payload: Value =
        serde_json::from_str(&std::fs::read_to_string(plugin.join("payload.json")).unwrap()).unwrap();
    assert_eq!(payload["hook_event_name"], "discover");
    assert_eq!(payload["extra"]["now"], 101.0);
    let tasks = a.queue.list(None);
    let rotate = tasks.iter().find(|t| text(t, "title") == "Rotate logs").unwrap();
    assert_eq!(text(rotate, "source"), "plugin:watcher");
    assert_eq!(text(rotate, "dedupe_key"), "plugin:watcher:rotate");
    let proposal = &a.queue.list(Some(PROPOSED))[0];
    assert_eq!(text(proposal, "reason"), "the folder is large");

    // Another home's loop does not run it.
    let (_other_dir, other) = home();
    let b = Autonomy::new(clite_cron::cron_dir(&other).join("autonomy"), Default::default());
    assert_eq!(run_discovery(&b, None, &s, None, 100.0), 0);

    // Disabled, it is gone.
    load_all(&paths, &config("plugins:\n  disabled: [watcher]\n"), &paths.home);
    assert!(!registered_discoverers().contains(&name));

    // Removed while it is loaded, too.
    load_all(&paths, &cfg, &paths.home);
    assert!(registered_discoverers().contains(&name));
    assert!(remove_plugin(&paths, "watcher"));
    assert!(!registered_discoverers().contains(&name));
    manager::reset(&paths);
}

#[test]
fn discoverer_output_and_entries_are_read_leniently() {
    assert_eq!(discoverers::parse_output("").len(), 0);
    assert_eq!(discoverers::parse_output("not json").len(), 0);
    assert_eq!(discoverers::parse_output(r#"[{"prompt": "a"}]"#).len(), 1);
    assert_eq!(discoverers::parse_output(r#"{"tasks": [{"prompt": "a"}, {"prompt": "b"}]}"#).len(), 2);
    let dir = Path::new("/plugin");
    let found =
        discoverers::parse_discoverers(Some(&json!(["a.sh", {"command": "b.sh", "timeout": 999}, 3])), dir);
    assert_eq!(found.iter().map(|d| d.command.as_str()).collect::<Vec<_>>(), ["a.sh", "b.sh"]);
    assert_eq!(found[1].timeout, 300.0);
    assert_eq!(found[0].base_dir.as_deref(), Some(dir));
}
