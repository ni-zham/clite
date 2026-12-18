//! Code-level self-improvement: the agent proposes a patch to its own source, a person merges
//! it (port of `evals/evolve_code.py`).
//!
//! The settings-level search ([`crate::evolve`]) cannot fix a weakness that lives in code.
//! This is the next level, kept behind more walls because it is the most dangerous thing an
//! agent can do to itself:
//!
//! * **Off by default** (`evolve.code_enabled`), and only against a git checkout of
//!   clite-rust: the one `evolve.code_repo` names, else the repository the command runs in.
//!   The location of the running binary is never used.
//! * **A separate worktree.** The agent edits a detached `git worktree` of `HEAD` under
//!   `<home>/evolve/worktrees`, never the checkout itself. Its tools there are files and a
//!   terminal, on the headless `cron` platform in normal mode with every approval refused
//!   (so dangerous commands such as `git push`, and edits outside the worktree, are refused:
//!   no one is asked).
//! * **An allow-list of paths** ([`EDITABLE`]) that a patch may touch, and a deny-list that
//!   wins over it ([`PROTECTED`]): the approval rules, the evaluator and this module, tool and
//!   provider code, configuration and the defaults, the tests, packaging and build scripts.
//!   Rust keeps unit tests inside the source files, so the `#[cfg(test)]` part of an editable
//!   file is protected too. A patch that breaks any of this is discarded unrun: an agent must
//!   not grade itself with an evaluator it rewrote, or weaken the rules it runs under.
//! * **Measured on exactly the patch.** The worktree is reset to the base commit and only the
//!   recorded patch is applied (nothing ignored or uncommitted rides along), the evaluator is
//!   restored from the base commit, `cargo test --workspace` must pass, then the eval suite
//!   runs with a binary built from the worktree, scored against the same suite on unpatched
//!   code.
//! * **Handed over, never applied.** `clite-rust evolve export` commits the patch to a local
//!   branch `evolve/<id>` for review (`git diff HEAD...evolve/<id>`). Nothing here merges,
//!   pushes or reloads code.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};

use clite_core::{Config, Paths};

use crate::evals::EvalError;
use crate::evolve::{baseline_for, failures_of, gate, get_entry, save_entry};
use crate::suite::now;

/// Where behaviour is shaped and a mistake is caught by the evals: the system prompt, the turn
/// loop, context handling (compression and message hygiene), recall, and the bundled skills.
pub const EDITABLE: &[&str] = &[
    "crates/clite-agent/src/prompt.rs",
    "crates/clite-agent/src/agent.rs",
    "crates/clite-agent/src/compress.rs",
    "crates/clite-agent/src/messages.rs",
    "crates/clite-agent/src/memory.rs",
    "crates/clite-memory/src/concepts.rs",
    "crates/clite-ext/bundled/skills/*",
];

/// Never, even inside an editable path. Checked first. `*` also matches `/`, like Python's
/// `fnmatch`.
pub const PROTECTED: &[&str] = &[
    // the evaluator: suites, runner, scoring, the archive and gates, this module, the CLI
    "crates/clite-memory/src/evals*",
    "crates/clite-memory/src/suite*",
    "crates/clite-memory/src/evolve*",
    "crates/clite-memory/data/*",
    "crates/clite-cli/*",
    // what the agent is allowed to do, and what it runs on
    "crates/clite-tools/*",
    "crates/clite-cron/*",
    "crates/clite-core/*",
    "crates/clite-providers/*",
    "crates/clite-ext/src/plugins/*",
    "crates/clite-state/*",
    "crates/clite-agent/src/reviewer.rs",
    // tests
    "tests/*",
    "*/tests/*",
    "*/tests.rs",
    "*_tests.rs",
    // packaging and build
    "Cargo.toml",
    "Cargo.lock",
    "*.toml",
    "*.cfg",
    "build.rs",
    "*/build.rs",
    ".cargo/*",
    ".github/*",
    "scripts/*",
];

/// The evaluator, restored from the base commit before anything is measured.
pub const EVALUATOR: &[&str] = &[
    "crates/clite-memory/src/evals.rs",
    "crates/clite-memory/src/suite.rs",
    "crates/clite-memory/src/evolve.rs",
    "crates/clite-memory/src/evolve_code.rs",
    "crates/clite-memory/data",
    "crates/clite-cli/src/evals.rs",
];

/// Seconds the unit tests may take; the patched eval may take twice that.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(1800);
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Where an inline test module starts in a Rust source file.
const TEST_MARKER: &str = "#[cfg(test)]";

fn eerr<T>(message: impl Into<String>) -> Result<T, EvalError> {
    Err(EvalError(message.into()))
}

/// Python's `fnmatch` (case-sensitive): `*` any run of characters including `/`, `?` one.
pub fn fnmatch(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Why a patch may not touch `path` (repo-relative), or `None`.
pub fn path_refusal(path: &str) -> Option<String> {
    let mut normalized = path.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    if normalized.starts_with('/') || normalized.split('/').any(|part| part == "..") {
        return Some(format!("{path}: leaves the repository"));
    }
    if PROTECTED.iter().any(|pattern| fnmatch(pattern, &normalized)) {
        return Some(format!("{path} is protected"));
    }
    if !EDITABLE.iter().any(|pattern| fnmatch(pattern, &normalized)) {
        return Some(format!("{path} is outside the editable paths"));
    }
    None
}

/// The inline test part of a Rust source file: from its first `#[cfg(test)]` line to the end.
pub fn test_section(text: &str) -> &str {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim() == TEST_MARKER {
            return &text[offset..];
        }
        offset += line.len();
    }
    ""
}

/// Why a change from `before` to `after` of the Rust file `path` may not be kept: its tests
/// changed, appeared or went away.
pub fn test_refusal(path: &str, before: &str, after: &str) -> Option<String> {
    (path.ends_with(".rs") && test_section(before) != test_section(after))
        .then(|| format!("{path}: changes its tests"))
}

// ── git ──────────────────────────────────────────────────────────────────────────────────

/// Runs `command` with piped output for at most `limit`; `None` when it ran out of time (the
/// whole process group is killed).
pub fn run_limited(mut command: Command, limit: Duration) -> std::io::Result<Option<Output>> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        clite_core::process::CREATE_NEW_PROCESS_GROUP,
    );
    let mut child = command.spawn()?;
    let pipe = |reader: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            if let Some(mut reader) = reader {
                let _ = reader.read_to_end(&mut data);
            }
            data
        })
    };
    let stdout = pipe(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let stderr = pipe(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() > limit {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            // Without this, a grandchild that holds the pipes open keeps the readers waiting.
            #[cfg(windows)]
            clite_core::process::kill_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let (stdout, stderr) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
    Ok(status.map(|status| Output { status, stdout, stderr }))
}

fn git_output(root: &Path, args: &[&str]) -> Result<Output, EvalError> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args).env("GIT_TERMINAL_PROMPT", "0");
    match run_limited(command, GIT_TIMEOUT) {
        Ok(Some(output)) => Ok(output),
        Ok(None) => eerr(format!("git {} timed out", args.join(" "))),
        Err(e) => eerr(format!("git could not run: {e}")),
    }
}

/// `git -C root <args>` with arguments built here, never from model text.
pub fn git(root: &Path, args: &[&str]) -> Result<String, EvalError> {
    let output = git_output(root, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(300).collect();
        return eerr(format!("git {} failed: {detail}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The same, with failures ignored (cleanup).
fn git_quiet(root: &Path, args: &[&str]) {
    let _ = git_output(root, args);
}

/// The clite-rust checkout to patch: the repository `evolve.code_repo` names, else the one
/// `cwd` is in. [`EvalError`] when that is not a git checkout of clite-rust.
pub fn repo_root(config: &Config, cwd: &Path) -> Result<PathBuf, EvalError> {
    let configured = config.get_str("evolve.code_repo");
    let configured = configured.trim();
    let (start, source) = if configured.is_empty() {
        (cwd.to_path_buf(), "the current directory")
    } else {
        let path = match (configured.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(configured),
        };
        (if path.is_absolute() { path } else { cwd.join(path) }, "evolve.code_repo")
    };
    let top = git(&start, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        EvalError(format!(
            "code-level evolve needs a git checkout of clite-rust: {} ({source}) is not one; \
             run from the checkout or set evolve.code_repo",
            start.display()
        ))
    })?;
    let root = PathBuf::from(top.trim());
    let cli = std::fs::read_to_string(root.join("crates/clite-cli/Cargo.toml")).unwrap_or_default();
    let workspace = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    if !workspace.contains("[workspace]") || !cli.contains("name = \"clite-cli\"") {
        return eerr(format!("{} is not a clite-rust checkout", root.display()));
    }
    Ok(root)
}

/// The checkout's HEAD, branches, working-tree status, and the repository's own config,
/// excludes and hooks (which every worktree shares), to notice changes made from outside.
fn checkout_state(root: &Path) -> Result<String, EvalError> {
    let mut state = vec![
        git(root, &["rev-parse", "HEAD"])?,
        git(root, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags"])?,
        git(root, &["status", "--porcelain", "-z", "--untracked-files=all"])?,
    ];
    let common =
        PathBuf::from(git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?.trim());
    for file in ["config", "info/exclude"] {
        state.push(std::fs::read_to_string(common.join(file)).unwrap_or_default());
    }
    let mut hooks: Vec<PathBuf> = std::fs::read_dir(common.join("hooks"))
        .map(|dir| dir.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    hooks.sort();
    for hook in hooks {
        state.push(format!("{}\n{:?}", hook.display(), std::fs::read(&hook).ok()));
    }
    Ok(state.join("\0"))
}

/// Every path changed, added or removed in the worktree.
pub fn changed_paths(worktree: &Path) -> Result<Vec<String>, EvalError> {
    let out = git(worktree, &["status", "--porcelain", "-z", "--untracked-files=all"])?;
    let mut paths = Vec::new();
    let mut fields = out.split('\0');
    while let Some(field) = fields.next() {
        if field.len() < 4 {
            continue;
        }
        let (code, path) = field.split_at(3);
        paths.push(path.to_string());
        // A rename or copy touches both sides: the source follows as its own field.
        if code.starts_with(['R', 'C'])
            && let Some(source) = fields.next()
        {
            paths.push(source.to_string());
        }
    }
    Ok(paths)
}

/// The text of `path` at `commit` ("" when it does not exist there).
fn file_at(repo: &Path, commit: &str, path: &str) -> String {
    git(repo, &["show", &format!("{commit}:{path}")]).unwrap_or_default()
}

/// Every reason the worktree's changes against `base` may not be kept.
fn refusals(worktree: &Path, base: &str, paths: &[String]) -> Vec<String> {
    let mut reasons: Vec<String> = paths.iter().filter_map(|p| path_refusal(p)).collect();
    if reasons.is_empty() {
        for path in paths {
            let after = std::fs::read_to_string(worktree.join(path)).unwrap_or_default();
            reasons.extend(test_refusal(path, &file_at(worktree, base, path), &after));
        }
    }
    reasons
}

// ── one attempt ──────────────────────────────────────────────────────────────────────────

/// The work an attempt hands out: the patching agent, the unit tests and the patched eval.
/// The CLI drives a real agent and `cargo`; tests use fakes.
#[async_trait]
pub trait CodeSteps: Send + Sync {
    /// Let the agent patch `worktree`, guided by `prompt`; its closing summary.
    async fn patch(&self, worktree: &Path, prompt: &str) -> anyhow::Result<String>;
    /// The unit tests in `worktree`: passed, and the tail of their output.
    async fn unit_tests(&self, worktree: &Path) -> (bool, String);
    /// The eval suite on the patched code: `{"summary": ..., "results": [...]}`.
    async fn patched_eval(&self, worktree: &Path, suite: &str, repeat: u32) -> Result<Value, EvalError>;
}

/// Where cargo builds for code-level evolve: one directory, shared by every attempt.
pub fn target_dir(paths: &Paths) -> PathBuf {
    paths.home.join("evolve").join("target")
}

fn worktrees_dir(paths: &Paths) -> Result<PathBuf, EvalError> {
    let dir = paths.home.join("evolve").join("worktrees");
    std::fs::create_dir_all(&dir).map_err(|e| EvalError(format!("{}: {e}", dir.display())))?;
    Ok(dir)
}

/// The request the patching agent gets.
pub fn patch_prompt(baseline: &Value, target: &Path) -> String {
    let summary = &baseline["summary"];
    format!(
        "You are improving your own source code. This directory is a separate copy of the
clite-rust repository. Make ONE focused change that should fix the failures below, then stop.

Rules (a patch that breaks one is thrown away unrun):
- You may only edit: {editable}
- Never edit: {protected}
- Never change a test, including the `#[cfg(test)]` part of a file you edit.
- Keep the change small and readable; do not reformat unrelated code.
- Run the unit tests for what you touched (`cargo test -p <crate>`), with
  CARGO_TARGET_DIR={target}, and make them pass.
- Do not commit, push, or change anything outside this directory.
- Finish with a short summary: what you changed and why it should help.

Current evaluation: pass rate {pass_rate}, by domain {by_domain}.
Failed checks:
{failures}
",
        editable = EDITABLE.join(", "),
        protected = PROTECTED.join(", "),
        target = target.display(),
        pass_rate = summary["pass_rate"],
        by_domain = summary["by_domain"],
        failures = failures_of(&baseline["run"], 12),
    )
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect()
}

fn cut(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// One code patch: propose it in a worktree, check its paths, test it, measure it, archive
/// it. `root` is the checkout ([`repo_root`] when `None`).
pub async fn evolve_code(
    paths: &Paths,
    config: &Config,
    root: Option<&Path>,
    baseline_id: &str,
    suite: &str,
    repeat: u32,
    steps: &dyn CodeSteps,
) -> Result<Value, EvalError> {
    if !config.get_bool("evolve.code_enabled", false) {
        return eerr("code-level evolve is off; enable it with evolve.code_enabled: true");
    }
    let baseline = get_entry(paths, baseline_id)?;
    if baseline["summary"].as_object().is_none_or(|s| s.is_empty()) {
        return eerr("the baseline has no evaluation; run `clite-rust evolve run` first");
    }
    let root = match root {
        Some(root) => root.to_path_buf(),
        None => repo_root(config, &std::env::current_dir().unwrap_or_default())?,
    };
    let base = git(&root, &["rev-parse", "HEAD"])?.trim().to_string();
    let mut entry = json!({
        "id": new_id(),
        "kind": "code",
        "parent": baseline["id"],
        "suite": suite,
        "repeat": repeat,
        "status": "patching",
        "created_at": now(),
        "base_commit": base,
        "repo": root.display().to_string(),
    });
    save_entry(paths, &entry)?;
    let worktree = worktrees_dir(paths)?.join(entry["id"].as_str().expect("an id"));
    let worktree_arg = worktree.display().to_string();
    let attempt = async {
        git(&root, &["worktree", "add", "--detach", &worktree_arg, "HEAD"])?;
        attempt(paths, &root, &worktree, &baseline, &mut entry, suite, repeat, steps).await
    };
    if let Err(e) = attempt.await {
        tracing::warn!("code evolve {} failed: {e}", entry["id"]);
        entry["status"] = json!("error");
        entry["error"] = json!(cut(&e.0, 1000));
    }
    save_entry(paths, &entry)?;
    git_quiet(&root, &["worktree", "remove", "--force", &worktree_arg]);
    let _ = std::fs::remove_dir_all(&worktree);
    git_quiet(&root, &["worktree", "prune"]);
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
async fn attempt(
    paths: &Paths,
    root: &Path,
    worktree: &Path,
    baseline: &Value,
    entry: &mut Value,
    suite: &str,
    repeat: u32,
    steps: &dyn CodeSteps,
) -> Result<(), EvalError> {
    let base = entry["base_commit"].as_str().unwrap_or_default().to_string();
    let before = checkout_state(root)?;
    let prompt = patch_prompt(baseline, &target_dir(paths));
    let rationale = steps.patch(worktree, &prompt).await.map_err(|e| EvalError(format!("{e:#}")))?;
    entry["rationale"] = json!(cut(rationale.trim(), 2000));
    if checkout_state(root)? != before {
        // The agent reached outside its worktree (it has a terminal). Nothing it did there is
        // trusted or kept here; the person must look at the checkout.
        entry["status"] = json!("invalid");
        entry["error"] = json!("the agent changed the real checkout; inspect `git status` there");
        return Ok(());
    }
    // A commit made inside the worktree would hide its changes from `git status`: count
    // everything against the commit the attempt started from.
    if git(worktree, &["rev-parse", "HEAD"])?.trim() != base {
        git(worktree, &["reset", "-q", "--soft", &base])?;
    }
    let changed = changed_paths(worktree)?;
    entry["paths"] = json!(changed);
    if changed.is_empty() {
        entry["status"] = json!("invalid");
        entry["error"] = json!("the agent changed nothing");
        return Ok(());
    }
    let reasons = refusals(worktree, &base, &changed);
    if !reasons.is_empty() {
        entry["status"] = json!("invalid");
        entry["error"] = json!(cut(&reasons.join("; "), 1000));
        return Ok(());
    }
    // New files are recorded as intended additions so the diff carries them too.
    git(worktree, &["add", "--intent-to-add", "--all"])?;
    let patch = git(worktree, &["diff", "--binary", "HEAD"])?;
    let patches = paths.home.join("evolve").join("patches");
    std::fs::create_dir_all(&patches).map_err(|e| EvalError(format!("{}: {e}", patches.display())))?;
    let patch_file = patches.join(format!("{}.patch", entry["id"].as_str().unwrap_or("?")));
    std::fs::write(&patch_file, &patch).map_err(|e| EvalError(format!("{}: {e}", patch_file.display())))?;
    entry["patch"] = json!(patch_file.display().to_string());
    // Measure exactly the recorded patch on the base commit, whatever else the agent left
    // behind (ignored files, build output), with the evaluator as the base commit has it.
    git(worktree, &["reset", "-q", "--hard", &base])?;
    git(worktree, &["clean", "-q", "-ffdx"])?;
    git(worktree, &["apply", "--index", &patch_file.display().to_string()])?;
    let mut restore = vec!["checkout", base.as_str(), "--"];
    restore.extend(EVALUATOR.iter().filter(|p| exists_at(root, &base, p)));
    if restore.len() > 3 {
        git(worktree, &restore)?;
    }
    let (ok, tail) = steps.unit_tests(worktree).await;
    entry["tests"] = json!(tail);
    if !ok {
        entry["status"] = json!("tests_failed");
        return Ok(());
    }
    let data = steps.patched_eval(worktree, suite, repeat).await?;
    entry["status"] = json!("evaluated");
    entry["summary"] = data["summary"].clone();
    entry["run"] = json!({"results": data["results"]});
    Ok(())
}

fn exists_at(repo: &Path, commit: &str, path: &str) -> bool {
    git(repo, &["cat-file", "-e", &format!("{commit}:{path}")]).is_ok()
}

/// Commit an evaluated, gate-passing patch to a local branch `evolve/<id>` for review; the
/// branch name. `root` is the checkout ([`repo_root`] when `None`).
pub fn export(
    paths: &Paths,
    config: &Config,
    root: Option<&Path>,
    variant_id: &str,
) -> Result<String, EvalError> {
    let mut entry = get_entry(paths, variant_id)?;
    if entry["kind"] != "code" {
        return eerr("only code variants are exported; settings variants use `clite-rust evolve promote`");
    }
    let problems = gate(&entry, &baseline_for(paths, &entry)?, config);
    if !problems.is_empty() {
        return eerr(format!("not exported: {}", problems.join("; ")));
    }
    let patch = PathBuf::from(entry["patch"].as_str().unwrap_or_default());
    if !patch.is_file() {
        return eerr("the patch file is missing");
    }
    let root = match root {
        Some(root) => root.to_path_buf(),
        None => repo_root(config, &std::env::current_dir().unwrap_or_default())?,
    };
    let id = entry["id"].as_str().unwrap_or("?").to_string();
    let base = entry["base_commit"].as_str().unwrap_or_default().to_string();
    let branch = format!("evolve/{id}");
    let worktree = worktrees_dir(paths)?.join(format!("export-{id}"));
    let worktree_arg = worktree.display().to_string();
    git(&root, &["worktree", "add", "-q", "-b", &branch, &worktree_arg, &base])?;
    let committed = (|| {
        git(&worktree, &["apply", "--index", &patch.display().to_string()])?;
        // The patch file is outside the archive's control: check it again.
        let changed = changed_paths(&worktree)?;
        if let Some(reason) = refusals(&worktree, &base, &changed).into_iter().next() {
            return eerr(format!("not exported: {reason}"));
        }
        let rate = entry["summary"]["pass_rate"].as_f64().unwrap_or(0.0);
        let message = format!(
            "evolve: {id} (pass rate {rate:.2})\n\n{}\n\nProposed and measured by clite-rust evolve; review before merging.",
            entry["rationale"].as_str().unwrap_or("")
        );
        // No hook runs: nothing the patch or the agent left behind gets to execute here.
        git(&worktree, &["-c", "core.hooksPath=/dev/null", "commit", "-q", "--no-verify", "-m", &message])
    })();
    git_quiet(&root, &["worktree", "remove", "--force", &worktree_arg]);
    let _ = std::fs::remove_dir_all(&worktree);
    if let Err(e) = committed {
        git_quiet(&root, &["branch", "-D", &branch]);
        return Err(e);
    }
    entry["status"] = json!("exported");
    entry["branch"] = json!(branch);
    entry["exported_at"] = json!(now());
    save_entry(paths, &entry)?;
    Ok(branch)
}

#[cfg(test)]
#[path = "evolve_code_tests.rs"]
mod tests;
