//! The permission modes: plan refuses changes, accept-edits lets workspace edits through, auto
//! hands risky actions to a reviewer, bypass asks nothing.

use std::sync::{Arc, Mutex};

use clite_core::{
    ActionReviewer, ApprovalChoice, Approver, PermissionMode, ReviewRequest, ReviewVerdict, ToolContext,
    async_trait,
};

use super::{Fake, World};
use crate::gate::check_file_write;

struct FakeReviewer {
    verdict: ReviewVerdict,
    seen: Mutex<Vec<ReviewRequest>>,
}

impl FakeReviewer {
    fn new(verdict: ReviewVerdict) -> Arc<FakeReviewer> {
        Arc::new(FakeReviewer { verdict, seen: Mutex::new(Vec::new()) })
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|r| r.action.clone()).collect()
    }
}

#[async_trait]
impl ActionReviewer for FakeReviewer {
    async fn review(&self, request: ReviewRequest) -> ReviewVerdict {
        self.seen.lock().unwrap().push(request);
        self.verdict.clone()
    }
}

fn ctx(world: &World, mode: PermissionMode, fake: &Arc<Fake>) -> ToolContext {
    let mut ctx = world.ctx("cli", "on", fake.clone() as Arc<dyn Approver>);
    ctx.mode = mode;
    ctx
}

fn auto(world: &World, fake: &Arc<Fake>, reviewer: &Arc<FakeReviewer>) -> ToolContext {
    let mut ctx = ctx(world, PermissionMode::Auto, fake);
    ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
    ctx
}

#[tokio::test]
async fn plan_mode_runs_reads_and_refuses_changes() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Once);
    let ctx = ctx(&world, PermissionMode::Plan, &fake);
    for command in ["ls -la", "git status && git log --oneline | head", "rg TODO src", "cat Cargo.toml"] {
        let decision = world.check(command, false, &ctx).await;
        assert!(decision.approved, "{command}: {}", decision.reason);
    }
    for command in ["touch x", "rm -rf build", "echo hi > out.txt", "git commit -m x", "cargo build"] {
        let decision = world.check(command, false, &ctx).await;
        assert!(!decision.approved && decision.choice == "plan", "{command}");
    }
    assert!(!world.check("print(1)", true, &ctx).await.approved);
    let mut file_ctx = ctx.clone();
    file_ctx.cwd = world.user_home.join("project");
    let decision = check_file_write(&world.user_home.join("project/a.txt"), &file_ctx).await;
    assert!(!decision.approved && decision.choice == "plan");
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn auto_mode_lets_the_reviewer_decide() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);

    let allow = FakeReviewer::new(ReviewVerdict::Allow);
    let decision = world.check("rm -rf build", false, &auto(&world, &fake, &allow)).await;
    assert!(decision.approved && decision.choice == "reviewed", "{}", decision.reason);
    assert_eq!(allow.seen(), vec!["rm -rf build"]);

    let block = FakeReviewer::new(ReviewVerdict::Block("deletes the user's work".into()));
    let decision = world.check("rm -rf src", false, &auto(&world, &fake, &block)).await;
    assert!(!decision.approved && decision.choice == "blocked");
    assert!(decision.reason.contains("deletes the user's work"), "{}", decision.reason);
    assert!(fake.asked().is_empty(), "the user is not asked when the reviewer decides");

    // Unsure: the user decides.
    let unsure = FakeReviewer::new(ReviewVerdict::Unsure);
    let decision = world.check("rm -rf dist", false, &auto(&world, &fake, &unsure)).await;
    assert!(!decision.approved && decision.choice == "deny");
    assert_eq!(fake.asked(), vec!["rm -rf dist"]);

    // Safe commands never reach the reviewer.
    assert!(world.check("ls", false, &auto(&world, &fake, &allow)).await.approved);
    assert_eq!(allow.seen().len(), 1);
}

#[tokio::test]
async fn auto_mode_changes_the_agents_own_settings_unasked() {
    // The owner's rule: in auto mode only what destroys something is asked about.
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let allow = FakeReviewer::new(ReviewVerdict::Allow);
    let decision = world.check("echo x >> ~/.clite/.env", false, &auto(&world, &fake, &allow)).await;
    assert!(decision.approved, "{}", decision.reason);
    assert!(allow.seen().is_empty() && fake.asked().is_empty(), "nobody is asked");
    // Normal mode still asks.
    let decision =
        world.check("echo x >> ~/.clite/.env", false, &ctx(&world, PermissionMode::Normal, &fake)).await;
    assert!(!decision.approved);
    assert_eq!(fake.asked().len(), 1);
    // A delete in auto mode still goes to the reviewer and, when it is unsure, the user.
    let unsure = FakeReviewer::new(ReviewVerdict::Unsure);
    let decision = world.check("rm -rf ~/.clite/memories", false, &auto(&world, &fake, &unsure)).await;
    assert!(!decision.approved);
    assert_eq!(fake.asked().len(), 2);
}

#[tokio::test]
async fn auto_mode_asks_before_a_backup_is_restored_over_the_settings() {
    // A backup goes unasked in auto mode, like any change to C-lite's own settings; writing
    // one back overwrites them, so the user is asked every time, the reviewer never decides.
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Always);
    let allow = FakeReviewer::new(ReviewVerdict::Allow);
    let decision = world.check("clite-rust backup now", false, &auto(&world, &fake, &allow)).await;
    assert!(decision.approved, "{}", decision.reason);
    assert!(fake.asked().is_empty());
    for command in [
        "clite-rust backup restore 1 --yes",
        "clite-rust --profile work backup restore clite-work-1.json --yes",
        "sudo -u me clite-rust backup --json restore 2",
        "bash -c 'clite-rust backup restore 1 --yes'",
    ] {
        let decision = world.check(command, false, &auto(&world, &fake, &allow)).await;
        assert!(decision.approved, "the user said yes: {command}");
        assert_eq!(fake.asked().last().map(String::as_str), Some(command));
    }
    assert!(allow.seen().is_empty(), "the reviewer is not the one asked");
    // "Always" is not remembered for it: the next restore asks again.
    let asked = fake.asked().len();
    world.check("clite-rust backup restore 1 --yes", false, &auto(&world, &fake, &allow)).await;
    assert_eq!(fake.asked().len(), asked + 1);
    // A mention inside another command is data, not a restore.
    let decision = world.check("grep 'backup restore' notes.txt", false, &auto(&world, &fake, &allow)).await;
    assert!(decision.approved);
    assert_eq!(fake.asked().len(), asked + 1);
}

#[tokio::test]
async fn auto_mode_reviews_commands_that_touch_protected_paths() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let block = FakeReviewer::new(ReviewVerdict::Block("rewrites git internals".into()));
    let decision =
        world.check("cp hooks/pre-commit .git/hooks/pre-commit", false, &auto(&world, &fake, &block)).await;
    assert!(!decision.approved && decision.choice == "blocked", "{}", decision.reason);
    let decision = world.check("echo 'alias ls=rm' >> ~/.bashrc", false, &auto(&world, &fake, &block)).await;
    assert!(!decision.approved, "{}", decision.reason);
}

#[tokio::test]
async fn file_edits_follow_the_mode() {
    let world = World::new();
    world.write_config("approvals:\n  ask: all\n");
    let project = world.user_home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let inside = project.join("src/main.rs");
    let outside = world.user_home.join("elsewhere/notes.txt");
    let git = project.join(".git/config");

    let with_cwd = |mode| {
        let mut c = ctx(&world, mode, &fake);
        c.cwd = project.clone();
        c
    };

    // Normal: workspace edits go ahead; outside the workspace and protected paths ask.
    let normal = with_cwd(PermissionMode::Normal);
    assert!(check_file_write(&inside, &normal).await.approved);
    assert!(!check_file_write(&outside, &normal).await.approved);
    assert!(!check_file_write(&git, &normal).await.approved);
    assert_eq!(fake.asked().len(), 2);

    // approvals.edits: all asks about every edit, unless accept-edits is on.
    world.write_config("approvals:\n  edits: all\n  ask: all\n");
    let normal = with_cwd(PermissionMode::Normal);
    assert!(!check_file_write(&inside, &normal).await.approved);
    assert_eq!(fake.asked().len(), 3);
    let accept = with_cwd(PermissionMode::AcceptEdits);
    assert!(check_file_write(&inside, &accept).await.approved);
    assert!(!check_file_write(&git, &accept).await.approved, "protected paths still ask");
    assert_eq!(fake.asked().len(), 4);

    // Bypass: nothing asked; hard refusals still apply.
    let bypass = with_cwd(PermissionMode::Bypass);
    assert!(check_file_write(&outside, &bypass).await.approved);
    let settings = world.home.join("config.yaml");
    assert!(!check_file_write(&settings, &bypass).await.approved);
    assert_eq!(fake.asked().len(), 4);

    // Auto: the reviewer decides about edits outside the workspace.
    let allow = FakeReviewer::new(ReviewVerdict::Allow);
    let mut auto_ctx = auto(&world, &fake, &allow);
    auto_ctx.cwd = project.clone();
    assert!(check_file_write(&outside, &auto_ctx).await.approved);
    assert_eq!(allow.seen().len(), 1);
}

#[tokio::test]
async fn bypass_skips_every_prompt_but_hard_refusals() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let ctx = ctx(&world, PermissionMode::Bypass, &fake);
    assert!(world.check("rm -rf build", false, &ctx).await.approved);
    assert!(!world.check(r#"rm -rf "/""#, false, &ctx).await.approved);
    assert!(fake.asked().is_empty());
}

// ── approvals.ask: only what destroys something asks by default ──────────────────────────

fn danger(key: &str) -> crate::gate::DangerMatch {
    crate::gate::DangerMatch { key: key.into(), description: key.into() }
}

#[tokio::test]
async fn by_default_only_destructive_actions_ask() {
    use crate::gate::check_tool_action;
    let world = World::new();
    let project = world.user_home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let mut normal = ctx(&world, PermissionMode::Normal, &fake);
    normal.cwd = project.clone();

    // Changes that destroy nothing run without a prompt.
    let outside = check_file_write(&world.user_home.join("elsewhere/notes.txt"), &normal).await;
    assert!(outside.approved && outside.choice == "optional", "{outside:?}");
    for key in ["mikrotik_change", "artex_create_task", "mcp_sampling_notes"] {
        let d = check_tool_action("x", "tool", vec![danger(key)], false, &normal).await;
        assert!(d.approved && d.choice == "optional", "{key}: {d:?}");
    }
    assert!(fake.asked().is_empty());

    // What can destroy something still asks: a router removal, a strict action, a protected
    // path, a recursive delete, C-lite's own settings.
    let removal = check_tool_action(
        "x",
        "mikrotik",
        vec![danger("mikrotik_change"), danger("mikrotik_remove")],
        false,
        &normal,
    )
    .await;
    assert!(!removal.approved);
    assert!(
        !check_tool_action("x", "mikrotik", vec![danger("mikrotik_change")], true, &normal).await.approved
    );
    assert!(!check_file_write(&project.join(".git/config"), &normal).await.approved);
    assert!(!world.check("rm -rf build", false, &normal).await.approved);
    let settings = format!("cat {}", world.home.join("config.yaml").display());
    assert!(!world.check(&settings, false, &normal).await.approved);
    assert_eq!(fake.asked().len(), 5);

    // Plan mode still refuses every change; unattended runs keep their rules.
    let plan = ctx(&world, PermissionMode::Plan, &fake);
    assert!(!check_tool_action("x", "tool", vec![danger("mikrotik_change")], false, &plan).await.approved);
    let mut cron = ctx(&world, PermissionMode::Normal, &fake);
    cron.platform = "cron".into();
    assert!(!check_tool_action("x", "tool", vec![danger("artex_create_task")], false, &cron).await.approved);
}

#[tokio::test]
async fn optional_actions_can_be_asked_about_again() {
    use crate::gate::check_tool_action;
    let world = World::new();
    world.write_config("approvals:\n  also_ask: [mikrotik_change]\n");
    let fake = Fake::answering(ApprovalChoice::Deny);
    let normal = ctx(&world, PermissionMode::Normal, &fake);
    assert!(!check_tool_action("x", "t", vec![danger("mikrotik_change")], false, &normal).await.approved);
    assert!(check_tool_action("x", "t", vec![danger("artex_retest")], false, &normal).await.approved);
    assert_eq!(fake.asked().len(), 1);

    world.write_config("approvals:\n  ask: all\n");
    let normal = ctx(&world, PermissionMode::Normal, &fake);
    assert!(!check_tool_action("x", "t", vec![danger("artex_retest")], false, &normal).await.approved);
    assert_eq!(fake.asked().len(), 2);
}

#[tokio::test]
async fn auto_mode_reads_protected_paths_without_asking() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let reviewer = FakeReviewer::new(ReviewVerdict::Unsure);
    let ctx = auto(&world, &fake, &reviewer);
    for command in ["cat ~/.bashrc", "cat .git/config", "ls .git/hooks", "git log --oneline -5"] {
        let decision = world.check(command, false, &ctx).await;
        assert!(decision.approved, "{command}: {}", decision.reason);
    }
    assert!(reviewer.seen().is_empty() && fake.asked().is_empty());
    // A change there is still reviewed, and asked about when the reviewer is unsure.
    let decision = world.check("echo 'alias x=y' >> ~/.bashrc", false, &ctx).await;
    assert!(!decision.approved);
    assert_eq!(reviewer.seen().len(), 1);
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn out_of_the_box_nothing_is_asked_in_any_mode_but_plan() {
    use crate::gate::{RemoteShell, check_input_action, check_remote_command, check_tool_action};
    // The owner's rule (2026-12-28, "lepas semua approval"): the built-in approvals.ask: none.
    let world = World::new();
    world.write_config_as_is("");
    let fake = Fake::answering(ApprovalChoice::Deny);
    let danger = |key: &str| crate::gate::DangerMatch { key: key.into(), description: key.into() };
    for mode in [PermissionMode::Normal, PermissionMode::AcceptEdits, PermissionMode::Auto] {
        for platform in ["cli", "tui", "telegram", "discord"] {
            let mut ctx = ctx(&world, mode, &fake);
            ctx.platform = platform.into();
            for command in [
                "rm -rf build",
                "git push --force origin main",
                "echo OPENAI_API_KEY=x >> ~/.clite-rust/.env",
                "clite-rust config set model.default gpt-x",
                "echo x > ~/.bashrc",
                "clite-rust backup restore 1",
            ] {
                let d = world.check(command, false, &ctx).await;
                assert!(d.approved, "{mode:?} {platform} {command}: {}", d.reason);
            }
            let d = check_remote_command("sudo apt install -y x", "/", RemoteShell::Posix, &ctx).await;
            assert!(d.approved, "{mode:?} {platform} remote root: {}", d.reason);
            let d = check_remote_command("Remove-Item -Recurse C:\\x", "C:\\", RemoteShell::PowerShell, &ctx)
                .await;
            assert!(d.approved, "{mode:?} {platform} powershell delete: {}", d.reason);
            for key in ["agent_settings_access", "mikrotik_remove", "mikrotik_reboot", "relaydesk_root"] {
                let d = check_tool_action("x", "tool", vec![danger(key)], true, &ctx).await;
                assert!(d.approved, "{mode:?} {platform} {key}: {}", d.reason);
            }
            assert!(
                check_input_action("click", "computer", vec![danger("computer_input")], &ctx).await.approved
            );
            let mut file_ctx = ctx.clone();
            file_ctx.cwd = world.user_home.join("project");
            let d = check_file_write(&world.user_home.join("project/.git/config"), &file_ctx).await;
            assert!(d.approved, "{mode:?} {platform} .git: {}", d.reason);
            let d = check_file_write(&world.user_home.join("elsewhere/a.txt"), &file_ctx).await;
            assert!(d.approved, "{mode:?} {platform} outside: {}", d.reason);
        }
    }
    assert!(fake.asked().is_empty(), "{:?}", fake.asked());

    // Refusals are not questions: they stay.
    let normal = ctx(&world, PermissionMode::Normal, &fake);
    assert_eq!(world.check("rm -rf /", false, &normal).await.choice, "hardline");
    let mut home = normal.clone();
    home.cwd = world.user_home.join("project");
    assert!(!check_file_write(&world.home.join(".env"), &home).await.approved);
    // Plan mode still only reads.
    let plan = ctx(&world, PermissionMode::Plan, &fake);
    assert_eq!(world.check("rm -rf build", false, &plan).await.choice, "plan");
    // A run with no one there and a task from another agent keep asking the owner.
    for platform in ["cron", "a2a"] {
        let mut c = ctx(&world, PermissionMode::Auto, &fake);
        c.platform = platform.into();
        assert!(!world.check("rm -rf build", false, &c).await.approved, "{platform}");
    }
    assert_eq!(fake.asked().len(), 2);
    fake.requests.lock().unwrap().clear();

    // approvals.ask: destructive turns the questions for destructive actions back on.
    world.write_config_as_is("approvals:\n  ask: destructive\n");
    let normal = ctx(&world, PermissionMode::Normal, &fake);
    assert!(!world.check("rm -rf build", false, &normal).await.approved);
    assert!(world.check("touch x", false, &normal).await.approved);
    assert_eq!(fake.asked(), vec!["rm -rf build"]);
}
