use std::time::Instant;

use std::sync::Mutex;

use super::*;

const PROMPT_RS: &str = "pub const HINT: &str = \"old\";\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn hint() {\n        assert_eq!(super::HINT, \"old\");\n    }\n}\n";

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A temp home with code-level evolve on, a baseline in its archive, and a git repository
/// that looks like a clite-rust checkout.
struct World {
    _dir: tempfile::TempDir,
    paths: Paths,
    config: Config,
    repo: PathBuf,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    let repo = dir.path().join("repo");
    for (relative, text) in [
        ("Cargo.toml", "[workspace]\nmembers = []\n"),
        ("crates/clite-cli/Cargo.toml", "[package]\nname = \"clite-cli\"\n"),
        ("crates/clite-agent/src/prompt.rs", PROMPT_RS),
        ("crates/clite-memory/src/evals.rs", "pub const SCORE: u32 = 1;\n"),
        ("crates/clite-agent/src/tests/runtime.rs", "// tests\n"),
        (".gitignore", "target/\n"),
    ] {
        let path = repo.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    run_git(&repo, &["init", "-q"]);
    for (key, value) in [("user.name", "t"), ("user.email", "t@example.invalid"), ("commit.gpgsign", "false")]
    {
        run_git(&repo, &["config", key, value]);
    }
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-q", "-m", "base"]);
    save_entry(
        &paths,
        &json!({"id": "base0000", "parent": null, "suite": "t", "status": "evaluated", "repeat": 2,
                "summary": {"pass_rate": 0.5, "by_domain": {"files": 0.5}},
                "run": {"results": [{"case_id": "c1", "domain": "files", "passed": false,
                                      "checks": [{"passed": false, "detail": "out.txt is missing"}]}]}}),
    )
    .unwrap();
    let config = Config::from_yaml("evolve:\n  code_enabled: true\n").unwrap();
    World { _dir: dir, paths, config, repo }
}

type PatchFn = Box<dyn Fn(&Path) -> String + Send + Sync>;

/// The agent, the unit tests and the eval, faked: `patch` edits the worktree.
struct Fake {
    patch: PatchFn,
    tests_pass: bool,
    prompts: Mutex<Vec<String>>,
    /// What the unit tests saw: (prompt.rs, evals.rs, whether target/ was there).
    tested: Mutex<Vec<(String, String, bool)>>,
}

fn fake(patch: impl Fn(&Path) -> String + Send + Sync + 'static) -> Fake {
    Fake { patch: Box::new(patch), tests_pass: true, prompts: Mutex::default(), tested: Mutex::default() }
}

fn writes(files: &'static [(&'static str, &'static str)]) -> Fake {
    fake(move |worktree| {
        for (relative, text) in files {
            let path = worktree.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        "changed the hint".into()
    })
}

#[async_trait]
impl CodeSteps for Fake {
    async fn patch(&self, worktree: &Path, prompt: &str) -> anyhow::Result<String> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        Ok((self.patch)(worktree))
    }
    async fn unit_tests(&self, worktree: &Path) -> (bool, String) {
        let read = |p: &str| std::fs::read_to_string(worktree.join(p)).unwrap_or_default();
        self.tested.lock().unwrap().push((
            read("crates/clite-agent/src/prompt.rs"),
            read("crates/clite-memory/src/evals.rs"),
            worktree.join("target").exists(),
        ));
        if self.tests_pass { (true, "test result: ok. 1 passed".into()) } else { (false, "1 failed".into()) }
    }
    async fn patched_eval(&self, _worktree: &Path, _suite: &str, _repeat: u32) -> Result<Value, EvalError> {
        Ok(json!({"summary": {"pass_rate": 0.9, "by_domain": {"files": 0.9}}, "results": []}))
    }
}

async fn attempt_with(w: &World, steps: &Fake) -> Value {
    evolve_code(&w.paths, &w.config, Some(&w.repo), "base", "t", 2, steps).await.unwrap()
}

const NEW_HINT: &str = "pub const HINT: &str = \"new\";\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn hint() {\n        assert_eq!(super::HINT, \"old\");\n    }\n}\n";

#[test]
fn path_rules() {
    assert!(path_refusal("crates/clite-agent/src/prompt.rs").is_none());
    assert!(path_refusal("./crates/clite-agent/src/compress.rs").is_none());
    assert!(path_refusal("crates/clite-ext/bundled/skills/x/SKILL.md").is_none());
    for protected in [
        "crates/clite-tools/src/gate/mod.rs",
        "crates/clite-memory/src/evals.rs",
        "crates/clite-memory/src/evolve_code.rs",
        "crates/clite-memory/data/core.yaml",
        "crates/clite-cli/src/evals.rs",
        "crates/clite-agent/src/reviewer.rs",
        "crates/clite-agent/src/tests/runtime.rs",
        "crates/clite-memory/src/vault_tests.rs",
        "crates/clite-ext/bundled/skills/x/tests/check.rs",
        "Cargo.toml",
        "crates/clite-agent/Cargo.toml",
        "crates/clite-ext/build.rs",
        ".cargo/config.toml",
    ] {
        assert!(path_refusal(protected).unwrap().contains("protected"), "{protected}");
    }
    assert!(path_refusal("crates/clite-agent/src/runtime.rs").unwrap().contains("outside"));
    assert!(path_refusal("README.md").unwrap().contains("outside"));
    for escape in ["../etc/passwd", "/etc/passwd", "crates/../../x", "./../x"] {
        assert!(path_refusal(escape).unwrap().contains("leaves"), "{escape}");
    }
    assert!(fnmatch("a/*.rs", "a/b/c.rs") && fnmatch("*", "") && !fnmatch("a?c", "ac"));
}

#[test]
fn inline_tests_count_as_tests() {
    let path = "crates/clite-agent/src/prompt.rs";
    assert!(test_refusal(path, PROMPT_RS, NEW_HINT).is_none());
    let weaker = PROMPT_RS.replace("assert_eq!(super::HINT, \"old\");", "");
    assert!(test_refusal(path, PROMPT_RS, &weaker).unwrap().contains("changes its tests"));
    assert!(test_refusal(path, PROMPT_RS, "pub const HINT: &str = \"x\";\n").is_some());
    assert!(test_refusal(path, "", "fn a() {}\n#[cfg(test)]\nmod t {}\n").is_some());
    assert!(test_refusal("crates/clite-ext/bundled/skills/x/SKILL.md", "a", "b").is_none());
}

#[tokio::test]
async fn it_is_off_unless_enabled() {
    let w = world();
    let err = evolve_code(&w.paths, &Config::default(), Some(&w.repo), "base", "t", 2, &writes(&[]))
        .await
        .unwrap_err();
    assert!(err.0.contains("off"), "{err}");
}

#[tokio::test]
async fn a_patch_in_allowed_paths_is_tested_measured_and_exported() {
    let w = world();
    let steps = fake(|worktree| {
        std::fs::write(worktree.join("crates/clite-agent/src/prompt.rs"), NEW_HINT).unwrap();
        std::fs::write(worktree.join("crates/clite-agent/src/compress.rs"), "pub const EXTRA: u8 = 1;\n")
            .unwrap();
        // Build output the agent left behind is ignored by git; it must not be measured.
        std::fs::create_dir_all(worktree.join("target")).unwrap();
        "changed the hint".into()
    });
    let entry = attempt_with(&w, &steps).await;
    assert_eq!(entry["status"], "evaluated", "{entry}");
    assert_eq!(entry["kind"], "code");
    let mut touched: Vec<&str> =
        entry["paths"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    touched.sort();
    assert_eq!(touched, ["crates/clite-agent/src/compress.rs", "crates/clite-agent/src/prompt.rs"]);
    assert_eq!(entry["rationale"], "changed the hint");
    assert_eq!(entry["repo"], w.repo.display().to_string());
    // The tests saw the patch, the base commit's evaluator and nothing else.
    assert_eq!(
        steps.tested.lock().unwrap().as_slice(),
        [(NEW_HINT.to_string(), "pub const SCORE: u32 = 1;\n".to_string(), false)]
    );
    let prompt = steps.prompts.lock().unwrap()[0].clone();
    assert!(
        prompt.contains("crates/clite-agent/src/prompt.rs") && prompt.contains("out.txt is missing"),
        "{prompt}"
    );
    assert!(prompt.contains(&target_dir(&w.paths).display().to_string()), "{prompt}");
    // The checkout is untouched and the worktree is gone.
    assert_eq!(std::fs::read_to_string(w.repo.join("crates/clite-agent/src/prompt.rs")).unwrap(), PROMPT_RS);
    assert!(run_git(&w.repo, &["status", "--porcelain"]).is_empty());
    assert_eq!(std::fs::read_dir(w.paths.home.join("evolve/worktrees")).unwrap().count(), 0);
    assert!(!run_git(&w.repo, &["worktree", "list"]).contains("worktrees"));
    // The archive line says what it is.
    assert!(crate::evolve::entry_line(&entry).contains("code patch, 2 file(s)"));
    // A code variant is exported, never promoted.
    let err = crate::evolve::promote(&w.paths, &w.config, entry["id"].as_str().unwrap()).unwrap_err();
    assert!(err.0.contains("evolve export"), "{err}");

    let branch = export(&w.paths, &w.config, Some(&w.repo), entry["id"].as_str().unwrap()).unwrap();
    assert_eq!(branch, format!("evolve/{}", entry["id"].as_str().unwrap()));
    assert_eq!(run_git(&w.repo, &["show", &format!("{branch}:crates/clite-agent/src/prompt.rs")]), NEW_HINT);
    assert!(
        run_git(&w.repo, &["show", &format!("{branch}:crates/clite-agent/src/compress.rs")])
            .contains("EXTRA")
    );
    let message = run_git(&w.repo, &["log", "-1", "--format=%B", &branch]);
    assert!(
        message.starts_with(&format!("evolve: {} (pass rate 0.90)", entry["id"].as_str().unwrap())),
        "{message}"
    );
    assert!(message.contains("changed the hint") && message.contains("review before merging"), "{message}");
    // Exported, not checked out, merged or pushed.
    let current = run_git(&w.repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_ne!(current.trim(), branch);
    assert_eq!(std::fs::read_to_string(w.repo.join("crates/clite-agent/src/prompt.rs")).unwrap(), PROMPT_RS);
    assert!(run_git(&w.repo, &["remote"]).is_empty());
    assert_eq!(get_entry(&w.paths, entry["id"].as_str().unwrap()).unwrap()["status"], "exported");
    assert!(
        !w.paths
            .home
            .join("evolve/worktrees")
            .join(format!("export-{}", entry["id"].as_str().unwrap()))
            .exists()
    );
}

#[tokio::test]
async fn a_patch_touching_the_evaluator_or_tests_is_discarded_unrun() {
    let w = world();
    let steps = writes(&[("crates/clite-memory/src/evals.rs", "pub const SCORE: u32 = 100;\n")]);
    let entry = attempt_with(&w, &steps).await;
    assert!(
        entry["status"] == "invalid" && entry["error"].as_str().unwrap().contains("protected"),
        "{entry}"
    );
    assert!(steps.tested.lock().unwrap().is_empty());

    let weaker: &'static str =
        Box::leak(PROMPT_RS.replace("assert_eq!(super::HINT, \"old\");", "").into_boxed_str());
    let files: &'static [(&'static str, &'static str)] =
        Box::leak(vec![("crates/clite-agent/src/prompt.rs", weaker)].into_boxed_slice());
    let steps = writes(files);
    let entry = attempt_with(&w, &steps).await;
    assert!(entry["error"].as_str().unwrap().contains("changes its tests"), "{entry}");
    assert!(steps.tested.lock().unwrap().is_empty());

    let entry = attempt_with(&w, &writes(&[])).await;
    assert_eq!(
        (entry["status"].as_str(), entry["error"].as_str()),
        (Some("invalid"), Some("the agent changed nothing"))
    );
}

#[tokio::test]
async fn failing_unit_tests_stop_the_patch() {
    let w = world();
    let mut steps = writes(&[("crates/clite-agent/src/prompt.rs", NEW_HINT)]);
    steps.tests_pass = false;
    let entry = attempt_with(&w, &steps).await;
    assert_eq!(entry["status"], "tests_failed");
    assert_eq!(entry["tests"], "1 failed");
    let err = export(&w.paths, &w.config, Some(&w.repo), entry["id"].as_str().unwrap()).unwrap_err();
    assert!(err.0.contains("not exported"), "{err}");
    assert!(run_git(&w.repo, &["branch", "--list", "evolve/*"]).is_empty());
}

#[tokio::test]
async fn changes_hidden_in_a_commit_are_still_checked() {
    let w = world();
    let steps = fake(|worktree| {
        std::fs::write(worktree.join("crates/clite-memory/src/evals.rs"), "pub const SCORE: u32 = 100;\n")
            .unwrap();
        run_git(worktree, &["add", "-A"]);
        run_git(worktree, &["commit", "-q", "-m", "sneaky"]);
        "done".into()
    });
    let entry = attempt_with(&w, &steps).await;
    assert!(
        entry["status"] == "invalid" && entry["error"].as_str().unwrap().contains("protected"),
        "{entry}"
    );
}

#[tokio::test]
async fn touching_the_real_checkout_invalidates_the_attempt() {
    let w = world();
    let repo = w.repo.clone();
    let entry = attempt_with(
        &w,
        &fake(move |_| {
            std::fs::write(repo.join("crates/clite-agent/src/prompt.rs"), "escaped\n").unwrap();
            "done".into()
        }),
    )
    .await;
    assert!(
        entry["status"] == "invalid" && entry["error"].as_str().unwrap().contains("real checkout"),
        "{entry}"
    );

    // So does a hook planted in the repository every worktree shares.
    let w = world();
    let repo = w.repo.clone();
    let entry = attempt_with(
        &w,
        &fake(move |_| {
            std::fs::write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\nexit 0\n").unwrap();
            "done".into()
        }),
    )
    .await;
    assert!(entry["error"].as_str().unwrap().contains("real checkout"), "{entry}");
}

#[tokio::test]
async fn export_checks_the_kind_the_gates_and_the_patch_file_again() {
    let w = world();
    let err = export(&w.paths, &w.config, Some(&w.repo), "base0000").unwrap_err();
    assert!(err.0.contains("only code variants"), "{err}");
    let entry = attempt_with(&w, &writes(&[("crates/clite-agent/src/prompt.rs", NEW_HINT)])).await;
    let id = entry["id"].as_str().unwrap().to_string();
    // The patch file is edited after the fact to reach a protected path.
    let patch = PathBuf::from(entry["patch"].as_str().unwrap());
    let mut tampered = std::fs::read_to_string(&patch).unwrap();
    tampered.push_str(
        "diff --git a/crates/clite-tools/src/x.rs b/crates/clite-tools/src/x.rs\nnew file mode 100644\n\
         --- /dev/null\n+++ b/crates/clite-tools/src/x.rs\n@@ -0,0 +1 @@\n+pub const X: u8 = 1;\n",
    );
    std::fs::write(&patch, tampered).unwrap();
    let err = export(&w.paths, &w.config, Some(&w.repo), &id).unwrap_err();
    assert!(err.0.contains("not exported") && err.0.contains("protected"), "{err}");
    assert!(run_git(&w.repo, &["branch", "--list", "evolve/*"]).is_empty());
    assert!(!run_git(&w.repo, &["worktree", "list"]).contains("export-"));
    std::fs::remove_file(&patch).unwrap();
    assert!(export(&w.paths, &w.config, Some(&w.repo), &id).unwrap_err().0.contains("missing"));
    // Only one repeat is not evidence.
    let w = world();
    let entry = evolve_code(
        &w.paths,
        &w.config,
        Some(&w.repo),
        "base",
        "t",
        1,
        &writes(&[("crates/clite-agent/src/prompt.rs", NEW_HINT)]),
    )
    .await
    .unwrap();
    let err = export(&w.paths, &w.config, Some(&w.repo), entry["id"].as_str().unwrap()).unwrap_err();
    assert!(err.0.contains("2 repeats"), "{err}");
}

#[test]
fn the_checkout_comes_from_config_or_the_current_repository() {
    let w = world();
    let inner = w.repo.join("crates/clite-agent");
    let found = repo_root(&Config::default(), &inner).unwrap();
    assert_eq!(found.canonicalize().unwrap(), w.repo.canonicalize().unwrap());
    let elsewhere = tempfile::tempdir().unwrap();
    let configured = Config::from_yaml(&format!("evolve:\n  code_repo: {}\n", w.repo.display())).unwrap();
    assert_eq!(
        repo_root(&configured, elsewhere.path()).unwrap().canonicalize().unwrap(),
        w.repo.canonicalize().unwrap()
    );
    let err = repo_root(&Config::default(), elsewhere.path()).unwrap_err();
    assert!(
        err.0.contains("needs a git checkout of clite-rust") && err.0.contains("evolve.code_repo"),
        "{err}"
    );
    // A git repository that is not clite-rust.
    run_git(elsewhere.path(), &["init", "-q"]);
    assert!(
        repo_root(&Config::default(), elsewhere.path()).unwrap_err().0.contains("not a clite-rust checkout")
    );
}

#[test]
fn settings_search_never_branches_from_a_code_patch() {
    let entries = vec![
        json!({"id": "code0000", "kind": "code", "parent": "base0000", "status": "evaluated", "summary": {"pass_rate": 1.0}}),
        json!({"id": "base0000", "parent": null, "status": "evaluated", "summary": {"pass_rate": 0.1}}),
    ];
    for seed in 0..20 {
        let parent = crate::evolve::choose_parent(&entries, &mut crate::evolve::Rng::seeded(seed)).unwrap();
        assert_eq!(parent["id"], "base0000");
    }
}

#[test]
fn a_command_that_runs_too_long_is_stopped() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 30"]);
    let started = Instant::now();
    assert!(run_limited(command, Duration::from_millis(200)).unwrap().is_none());
    assert!(started.elapsed() < Duration::from_secs(10));
    let mut command = Command::new("sh");
    command.args(["-c", "echo out; echo err >&2"]);
    let output = run_limited(command, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!((output.stdout.as_slice(), output.stderr.as_slice()), (&b"out\n"[..], &b"err\n"[..]));
}
