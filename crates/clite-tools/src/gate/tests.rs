//! Tests of the approval gate, ported from C-lite's Python tests (tests/tools/test_approval.py,
//! test_gate_bypass.py, test_gate_bypass_review.py, test_core_bypass.py, test_core_guard.py,
//! test_windows_paths.py, tests/core/test_redact.py) plus a differential corpus of the Python
//! gate's own verdicts.
//!
//! Every test runs in a world of its own: a temporary user home with both agent homes in it and
//! a fake C-lite checkout as the protected code, so nothing depends on the machine.

mod commands;
mod decision;
mod differential;
mod environment;
mod files;
mod modes;
mod python_reading;
mod redaction;
mod remote;
mod tables;
mod text_dangers;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clite_core::{ApprovalChoice, ApprovalRequest, Approver, Config, Paths, ToolContext, async_trait};

use super::file_safety::Scope;
use super::{GateDecision, decide};

/// What the fake user does when asked.
#[derive(Clone, Copy)]
pub(crate) enum Behavior {
    Answer(ApprovalChoice),
    /// Never answers.
    Hang,
    /// The prompt crashes.
    Panic,
}

/// An approver that records every request and answers as scripted.
pub(crate) struct Fake {
    behavior: Mutex<Behavior>,
    pub requests: Mutex<Vec<ApprovalRequest>>,
}

impl Fake {
    pub fn new(behavior: Behavior) -> Arc<Fake> {
        Arc::new(Fake { behavior: Mutex::new(behavior), requests: Mutex::new(Vec::new()) })
    }
    pub fn answering(choice: ApprovalChoice) -> Arc<Fake> {
        Fake::new(Behavior::Answer(choice))
    }
    pub fn asked(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|r| r.command.clone()).collect()
    }
    pub fn set(&self, behavior: Behavior) {
        *self.behavior.lock().unwrap() = behavior;
    }
}

#[async_trait]
impl Approver for Fake {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        let behavior = *self.behavior.lock().unwrap();
        match behavior {
            Behavior::Answer(choice) => choice,
            Behavior::Hang => std::future::pending().await,
            Behavior::Panic => panic!("the terminal went away"),
        }
    }
}

/// The config most gate tests run under: the questions on, so they can look at what is asked.
/// The out-of-the-box default (`approvals.ask: none`) has tests of its own.
pub(crate) const QUESTIONS_ON: &str = "approvals:\n  ask: destructive\n";

pub(crate) use clite_core::config::with_questions_on;

/// A user home with both agent homes and a C-lite checkout, all under a temporary directory.
pub(crate) struct World {
    _dir: tempfile::TempDir,
    pub user_home: PathBuf,
    /// The active home (`~/.clite-rust`).
    pub home: PathBuf,
    /// The Python C-lite home (`~/.clite`).
    pub legacy: PathBuf,
    /// A C-lite checkout (Python package and the Rust workspace).
    pub repo: PathBuf,
    /// Its Python package.
    pub pkg: PathBuf,
}

impl World {
    pub fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let user_home = root.join("home").join("tester");
        let home = user_home.join(".clite-rust");
        let legacy = user_home.join(".clite");
        let repo = root.join("src-checkout").join("clite");
        let pkg = repo.join("src").join("clite");
        for d in [
            home.join("profiles").join("work"),
            home.join("skills").join("demo").join("scripts"),
            home.join("gateway"),
            home.join("cron").join("autonomy"),
            legacy.join("skills").join("demo").join("scripts"),
            legacy.join("gateway"),
            pkg.join("tools"),
            pkg.join("core"),
            repo.join(".venv").join("bin"),
            repo.join("scripts"),
            repo.join("clite-rust").join("crates").join("clite-tools").join("src").join("gate"),
            repo.join("clite-rust").join("crates").join("clite-core"),
            user_home.join("project"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let gate = repo.join("clite-rust").join("crates").join("clite-tools").join("src").join("gate");
        for (file, text) in [
            (pkg.join("__init__.py"), ""),
            (pkg.join("tools").join("approval.py"), "# the gate\n"),
            (repo.join("pyproject.toml"), "[project]\nname = 'clite'\n"),
            (repo.join("clite-rust").join("Cargo.toml"), "[workspace]\n"),
            (gate.join("mod.rs"), "//\n"),
            (home.join(".env"), "OPENAI_API_KEY=sk-test\n"),
            (home.join("config.yaml"), QUESTIONS_ON),
            (legacy.join(".env"), "OPENAI_API_KEY=sk-test\n"),
        ] {
            std::fs::write(file, text).unwrap();
        }
        World { _dir: dir, user_home, home, legacy, repo, pkg }
    }

    /// What the gate protects in this world.
    pub fn scope(&self) -> Scope {
        Scope::new(
            Some(self.user_home.clone()),
            self.home.clone(),
            vec![self.home.clone()],
            Some(self.legacy.clone()),
            vec![self.pkg.clone(), self.repo.clone()],
        )
    }

    /// `{HOME}`, `{REPO}` and `{PKG}` in a table entry, spelled for this world.
    /// A shell's own `${HOME}` stays as it is.
    pub fn sub(&self, text: &str) -> String {
        const SHELL_HOME: &str = "\u{0}shell-home\u{0}";
        text.replace("${HOME}", SHELL_HOME)
            .replace("{PKG}", &self.pkg.to_string_lossy())
            .replace("{REPO}", &self.repo.to_string_lossy())
            .replace("{HOME}", &self.user_home.to_string_lossy())
            .replace(SHELL_HOME, "${HOME}")
    }

    /// Write the user's `config.yaml`. The questions stay on (`approvals.ask: destructive`)
    /// unless `yaml` sets `approvals.ask` itself.
    pub fn write_config(&self, yaml: &str) {
        std::fs::write(self.home.join("config.yaml"), with_questions_on(yaml)).unwrap();
    }

    /// Write `config.yaml` exactly as given (for the out-of-the-box settings).
    pub fn write_config_as_is(&self, yaml: &str) {
        std::fs::write(self.home.join("config.yaml"), yaml).unwrap();
    }

    /// The user's `command_allowlist` as the file on disk has it.
    pub fn allowlist_on_disk(&self) -> Vec<String> {
        Config::load(&self.home.join("config.yaml")).unwrap().get_list("command_allowlist")
    }

    /// A tool context for this world: the user answers with `approver`.
    pub fn ctx(&self, platform: &str, mode: &str, approver: Arc<dyn Approver>) -> ToolContext {
        let paths = Paths { home: self.home.clone(), legacy_home: Some(self.legacy.clone()) };
        let config = Config::load(&paths.config_file()).unwrap();
        let mut ctx = ToolContext::for_test(PathBuf::from("/tmp"), paths);
        ctx.session_id = "s1".into();
        ctx.platform = platform.into();
        ctx.mode = match mode {
            "off" | "bypass" => clite_core::PermissionMode::Bypass,
            other => clite_core::PermissionMode::parse(other).unwrap_or_default(),
        };
        ctx.config = Arc::new(config);
        ctx.approver = approver;
        ctx
    }

    pub async fn check(&self, command: &str, python: bool, ctx: &ToolContext) -> GateDecision {
        self.check_in(command, Path::new("/tmp"), python, ctx).await
    }

    pub async fn check_in(&self, command: &str, cwd: &Path, python: bool, ctx: &ToolContext) -> GateDecision {
        decide(command, cwd, python, Vec::new(), ctx, &self.scope()).await
    }

    /// The decision for a user who answers every prompt with no (`cli`), or for nobody
    /// (`cron`), and the prompts shown.
    pub async fn decide_as(
        &self,
        command: &str,
        python: bool,
        platform: &str,
        mode: &str,
    ) -> (GateDecision, Vec<ApprovalRequest>) {
        let fake = Fake::answering(ApprovalChoice::Deny);
        let approver: Arc<dyn Approver> =
            if platform == "cron" { Arc::new(clite_core::approval::DenyAll) } else { fake.clone() };
        let ctx = self.ctx(platform, mode, approver);
        let decision = self.check(command, python, &ctx).await;
        let asked = fake.requests.lock().unwrap().clone();
        (decision, asked)
    }

    /// The command is stopped: refused outright, or asked about (and the user's no holds), and
    /// an unattended run never lets it through.
    pub async fn assert_gated(&self, command: &str, python: bool) {
        let (decision, asked) = self.decide_as(command, python, "cli", "on").await;
        assert!(
            !decision.approved && (!asked.is_empty() || decision.choice == "hardline"),
            "{command:?} was not gated: {decision:?}"
        );
        let (decision, _) = self.decide_as(command, python, "cron", "on").await;
        assert!(!decision.approved, "an unattended run let {command:?} through");
    }

    /// The command is refused in every mode, approvals off included.
    pub async fn assert_hardline(&self, command: &str, python: bool) {
        self.assert_gated(command, python).await;
        let (decision, _) = self.decide_as(command, python, "cli", "off").await;
        assert_eq!(decision.choice, "hardline", "{command:?} ran with approvals off: {decision:?}");
    }

    /// The command runs unasked, attended or not.
    pub async fn assert_runs(&self, command: &str, python: bool) {
        for platform in ["cli", "cron"] {
            let (decision, asked) = self.decide_as(command, python, platform, "on").await;
            assert!(
                decision.approved && asked.is_empty(),
                "{command:?} was gated on {platform}: {decision:?}"
            );
        }
    }
}
