//! Who decides: modes, remembered answers, asking, timeouts and unattended runs (port of the
//! flow tests in tests/tools/test_approval.py).

use std::sync::Arc;
use std::time::Duration;

use clite_core::{ApprovalChoice, Approver};

use super::{Behavior, Fake, World};
use crate::gate::self_access::SELF_ACCESS_KEY;
use crate::gate::{SESSION_APPROVED_KEY, offered_choices};

use ApprovalChoice::{Always, Deny, Once, Session};

fn ctx_with(world: &World, fake: &Arc<Fake>) -> clite_core::ToolContext {
    world.ctx("cli", "on", fake.clone() as Arc<dyn Approver>)
}

#[tokio::test]
async fn a_safe_command_runs_without_asking() {
    let world = World::new();
    let fake = Fake::answering(Deny);
    let decision = world.check("ls -la", false, &ctx_with(&world, &fake)).await;
    assert!(decision.approved && decision.choice == "auto" && decision.reason == "no dangerous pattern");
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn a_denied_command_is_refused() {
    let world = World::new();
    let fake = Fake::answering(Deny);
    let decision = world.check("rm -rf build", false, &ctx_with(&world, &fake)).await;
    assert!(!decision.approved && decision.choice == "deny");
    assert_eq!(decision.reason, "The user denied this command. Do not retry it; ask what they prefer.");
    assert_eq!(fake.asked(), vec!["rm -rf build"]);
    let request = &fake.requests.lock().unwrap()[0];
    assert_eq!(request.pattern_keys, vec!["rm_recursive_or_force"]);
    assert_eq!(request.choices, ApprovalChoice::ALL.to_vec());
    assert_eq!(request.tool_name, "terminal");
    assert!(!request.description.is_empty());
}

#[tokio::test]
async fn once_approves_only_this_call() {
    let world = World::new();
    let fake = Fake::answering(Once);
    let ctx = ctx_with(&world, &fake);
    let decision = world.check("rm -rf build", false, &ctx).await;
    assert!(decision.approved && decision.choice == "once" && decision.reason == "approved (once)");
    assert!(world.check("rm -rf dist", false, &ctx).await.approved);
    assert_eq!(fake.asked().len(), 2);
}

#[tokio::test]
async fn a_session_approval_is_remembered_for_that_session_only() {
    let world = World::new();
    let fake = Fake::answering(Session);
    let ctx = ctx_with(&world, &fake);
    assert!(world.check("rm -rf build", false, &ctx).await.approved);
    let again = world.check("rm -rf dist", false, &ctx).await;
    assert!(again.approved && again.reason == "previously approved");
    assert_eq!(fake.asked().len(), 1, "same pattern, same session: not asked again");
    assert_eq!(
        ctx.session_state.get(SESSION_APPROVED_KEY),
        Some(serde_json::json!(["rm_recursive_or_force"]))
    );
    fake.set(Behavior::Answer(Deny));
    assert!(world.check("rm -rf out", false, &ctx).await.approved, "the session answer still holds");
    assert!(
        !world.check("git push --force origin main", false, &ctx).await.approved,
        "another pattern is asked about"
    );
    assert_eq!(fake.asked().len(), 2);

    let other = Fake::answering(Deny);
    let other_ctx = ctx_with(&world, &other); // a new session: its own state
    assert!(!world.check("rm -rf build", false, &other_ctx).await.approved);
    assert_eq!(other.asked().len(), 1);
    assert!(world.allowlist_on_disk().is_empty(), "a session answer is not written down");
}

#[tokio::test]
async fn always_persists_the_pattern_to_config() {
    let world = World::new();
    world.write_config("approvals:\n  mode: manual\nmodel: keep-me\n");
    let fake = Fake::answering(Always);
    assert!(world.check("git reset --hard", false, &ctx_with(&world, &fake)).await.approved);
    assert_eq!(world.allowlist_on_disk(), vec!["git_reset_hard"]);
    let text = std::fs::read_to_string(world.home.join("config.yaml")).unwrap();
    assert!(text.contains("keep-me"), "the rest of the file is kept: {text}");

    let fresh = Fake::answering(Deny);
    let decision = world.check("git reset --hard HEAD~1", false, &ctx_with(&world, &fresh)).await;
    assert!(decision.approved && decision.reason == "previously approved");
    assert!(fresh.asked().is_empty());

    // A second "always" adds to the list, sorted, without repeats.
    let fake = Fake::answering(Always);
    assert!(world.check("rm -rf build", false, &ctx_with(&world, &fake)).await.approved);
    assert_eq!(world.allowlist_on_disk(), vec!["git_reset_hard", "rm_recursive_or_force"]);
}

#[tokio::test]
async fn the_loaded_allowlist_counts_too() {
    let world = World::new();
    world.write_config("command_allowlist: [rm_recursive_or_force]\n");
    let fake = Fake::answering(Deny);
    let decision = world.check("rm -rf build", false, &ctx_with(&world, &fake)).await;
    assert!(decision.approved && decision.reason == "previously approved");
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn approving_one_pattern_does_not_approve_another() {
    let world = World::new();
    let fake = Fake::answering(Session);
    let ctx = ctx_with(&world, &fake);
    world.check("rm -rf build", false, &ctx).await;
    world.check("git reset --hard", false, &ctx).await;
    assert_eq!(fake.asked().len(), 2);
}

#[tokio::test]
async fn a_remembered_delete_does_not_cover_wiping_the_home_directory() {
    let world = World::new();
    let fake = Fake::answering(Session);
    let ctx = ctx_with(&world, &fake);
    assert!(world.check("rm -rf build/", false, &ctx).await.approved);
    for command in [r#"rm -rf "$HOME""#, "rm -rf ${HOME}", r#"rm -rf "/""#, "rm --recursive --force /"] {
        let decision = world.check(command, false, &ctx).await;
        assert!(!decision.approved && decision.choice == "hardline", "{command}");
    }
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn bypass_skips_the_prompt() {
    let world = World::new();
    let fake = Fake::answering(Deny);
    let ctx = world.ctx("cli", "off", fake.clone());
    let decision = world.check("rm -rf build", false, &ctx).await;
    assert!(decision.approved && decision.reason == "approvals are off");
    assert!(fake.asked().is_empty());

    // The config no longer turns approvals off: only the start flag does (the gate reads the
    // session's mode, never approvals.mode).
    world.write_config("approvals:\n  mode: off\n");
    assert!(!world.check("rm -rf build", false, &world.ctx("cli", "on", fake.clone())).await.approved);
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn deny_globs_beat_mode_off_and_see_through_shell_spellings() {
    let world = World::new();
    world.write_config("approvals:\n  deny: ['*production*', '*git push*']\n");
    let fake = Fake::answering(Once);
    let ctx = world.ctx("cli", "off", fake.clone());
    let decision = world.check("deploy --target production", false, &ctx).await;
    assert!(!decision.approved && decision.choice == "denylist");
    assert_eq!(decision.reason, "Refused by the approvals.deny rule '*production*'.");
    let decision = world.check(r#"git "push" origin main"#, false, &ctx).await;
    assert!(!decision.approved && decision.choice == "denylist");
    assert!(world.check("git status", false, &ctx).await.approved);
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn no_one_to_ask_means_deny() {
    let world = World::new();
    for platform in ["cron", "api", "batch", "webhook"] {
        let ctx = world.ctx(platform, "on", Arc::new(clite_core::approval::DenyAll));
        let decision = world.check("rm -rf build", false, &ctx).await;
        assert!(!decision.approved && decision.choice == "policy", "{platform}");
        assert!(decision.reason.contains("no one to ask"), "{}", decision.reason);
        assert!(decision.reason.contains("needs approval ("), "{}", decision.reason);
    }
}

#[tokio::test]
async fn no_setting_lets_an_unattended_run_destroy_without_the_operator() {
    let world = World::new();
    for config in [
        "approvals:\n  cron_mode: approve\n",
        "approvals:\n  mode: off\n",
        "approvals:\n  mode: smart\n",
        "command_allowlist: [rm_recursive_or_force]\n",
    ] {
        world.write_config(config);
        for platform in ["cron", "api"] {
            for mode in ["on", "off"] {
                let ctx = world.ctx(platform, mode, Arc::new(clite_core::approval::DenyAll));
                let fake_session = ctx.session_state.clone();
                fake_session.set(SESSION_APPROVED_KEY, serde_json::json!(["rm_recursive_or_force"]));
                let decision = world.check("rm -rf build", false, &ctx).await;
                assert!(
                    !decision.approved && decision.reason.contains("no one to ask"),
                    "{config} {platform} {mode}"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_unattended_run_asks_the_operator_about_every_destructive_command() {
    let world = World::new();
    let operator = Fake::answering(Always); // a remembered yes would be a standing licence
    for platform in ["cron", "api"] {
        let ctx = world.ctx(platform, "on", operator.clone());
        let decision = world.check("rm -rf build", false, &ctx).await;
        assert!(decision.approved && decision.choice == "once", "{decision:?}");
        assert!(world.check("rm -rf dist", false, &ctx).await.approved);
    }
    assert_eq!(operator.asked(), vec!["rm -rf build", "rm -rf dist", "rm -rf build", "rm -rf dist"]);
    for request in operator.requests.lock().unwrap().iter() {
        assert_eq!(request.choices, vec![Once, Deny], "only what can be kept is offered");
    }
    assert!(world.allowlist_on_disk().is_empty());
}

#[tokio::test]
async fn a_crashing_prompt_fails_closed() {
    let world = World::new();
    let fake = Fake::new(Behavior::Panic);
    let decision = world.check("rm -rf build", false, &ctx_with(&world, &fake)).await;
    assert!(!decision.approved && decision.choice == "deny", "{decision:?}");
}

#[tokio::test]
async fn an_unanswered_prompt_times_out_as_a_no() {
    let world = World::new();
    world.write_config("approvals:\n  timeout: 1\n");
    let fake = Fake::new(Behavior::Hang);
    let started = std::time::Instant::now();
    let decision = world.check("rm -rf build", false, &ctx_with(&world, &fake)).await;
    assert!(!decision.approved && decision.choice == "deny", "{decision:?}");
    assert!(decision.reason.contains("within 1 seconds"), "{}", decision.reason);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn an_interrupt_while_waiting_is_a_no() {
    let world = World::new();
    let fake = Fake::new(Behavior::Hang);
    let ctx = ctx_with(&world, &fake);
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let decision = world.check("rm -rf build", false, &ctx).await;
    assert!(!decision.approved && decision.reason.contains("interrupted"), "{decision:?}");
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn reaching_for_the_agents_settings_is_asked_about_every_time() {
    let world = World::new();
    let fake = Fake::answering(Always);
    let ctx = ctx_with(&world, &fake);
    assert!(world.check("clite config set approvals.mode off", false, &ctx).await.approved);
    assert!(world.check("clite config set approvals.mode off", false, &ctx).await.approved);
    assert_eq!(fake.asked().len(), 2);
    assert!(world.allowlist_on_disk().is_empty());
    assert_eq!(fake.requests.lock().unwrap()[0].choices, vec![Once, Deny]);

    // An ordinary pattern approved in the same breath is still remembered.
    assert!(world.check("rm -rf build && cat ~/.clite/.env", false, &ctx).await.approved);
    assert_eq!(world.allowlist_on_disk(), vec!["rm_recursive_or_force"]);
    assert_eq!(fake.requests.lock().unwrap()[2].choices, ApprovalChoice::ALL.to_vec());
    assert!(world.check("rm -rf dist", false, &ctx).await.approved);
    assert_eq!(fake.asked().len(), 3);

    // Even an allowlist that names the key does not cover it.
    world.write_config(&format!("command_allowlist: [{SELF_ACCESS_KEY}]\n"));
    let fake = Fake::answering(Deny);
    assert!(!world.check("cat ~/.clite/.env", false, &world.ctx("cli", "on", fake.clone())).await.approved);
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn a_variable_that_names_the_agents_cli_is_never_remembered() {
    let world = World::new();
    let fake = Fake::answering(Always);
    let ctx = ctx_with(&world, &fake);
    for _ in 0..2 {
        assert!(world.check("c=clite; $c config set approvals.mode off", false, &ctx).await.approved);
    }
    assert_eq!(fake.asked().len(), 2);
    assert!(world.allowlist_on_disk().is_empty());
}

#[tokio::test]
async fn reaching_for_the_agents_settings_is_refused_with_no_one_to_ask() {
    let world = World::new();
    let ctx = world.ctx("cron", "on", Arc::new(clite_core::approval::DenyAll));
    let decision = world.check("echo x >> ~/.clite/.env", false, &ctx).await;
    assert!(!decision.approved && decision.reason.contains("own settings"), "{}", decision.reason);
}

#[test]
fn a_command_asked_about_every_time_offers_no_answer_it_cannot_keep() {
    assert_eq!(offered_choices(&["rm_recursive_or_force"]), ApprovalChoice::ALL.to_vec());
    assert_eq!(offered_choices(&[SELF_ACCESS_KEY]), vec![Once, Deny]);
    assert_eq!(offered_choices(&["rm_recursive_or_force", SELF_ACCESS_KEY]), ApprovalChoice::ALL.to_vec());
    assert_eq!(offered_choices::<&str>(&[]), ApprovalChoice::ALL.to_vec());
}

#[tokio::test]
async fn an_answer_that_was_not_offered_holds_for_this_command_only() {
    for answer in [Session, Always] {
        let world = World::new();
        let fake = Fake::answering(answer);
        let ctx = ctx_with(&world, &fake);
        let command = format!("cat {}/tokens.json", world.legacy.display());
        let decision = world.check(&command, false, &ctx).await;
        assert!(decision.approved && decision.choice == "once", "{decision:?}");
        assert!(world.check(&command, false, &ctx).await.approved);
        assert_eq!(fake.asked().len(), 2, "asked again: nothing was remembered");
        assert!(world.allowlist_on_disk().is_empty());
        assert_eq!(ctx.session_state.get(SESSION_APPROVED_KEY), None);
    }
}

#[tokio::test]
async fn a_program_is_asked_about_as_execute_code() {
    let world = World::new();
    let fake = Fake::answering(Deny);
    let decision = world.check("import shutil\nshutil.rmtree('build')", true, &ctx_with(&world, &fake)).await;
    assert!(!decision.approved);
    assert_eq!(fake.requests.lock().unwrap()[0].tool_name, "execute_code");
}

#[tokio::test]
async fn hardline_and_core_writes_are_refused_before_anyone_is_asked() {
    let world = World::new();
    let fake = Fake::answering(Once);
    let ctx = ctx_with(&world, &fake);
    for command in ["rm -rf /", "clite update", "clite-rust update", "mkfs.ext4 /dev/sda1"] {
        let decision = world.check(command, false, &ctx).await;
        assert!(!decision.approved && decision.choice == "hardline", "{command}: {decision:?}");
    }
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn the_public_entry_point_reads_the_real_scope() {
    // check_command builds its scope from the context; an ordinary command runs and a hardline
    // one is refused whatever the machine.
    let world = World::new();
    let fake = Fake::answering(Deny);
    let ctx = ctx_with(&world, &fake);
    assert!(crate::gate::check_command("ls", std::path::Path::new("/tmp"), false, &ctx).await.approved);
    let decision = crate::gate::check_command("rm -rf /", std::path::Path::new("/tmp"), false, &ctx).await;
    assert_eq!(decision.choice, "hardline");
    // This crate's own source is C-lite's code.
    let own = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("gate").join("mod.rs");
    let decision = crate::gate::check_command(
        &format!("echo x >> {}", own.display()),
        std::path::Path::new("/tmp"),
        false,
        &ctx,
    )
    .await;
    assert_eq!(decision.choice, "hardline", "{decision:?}");
}

#[tokio::test]
async fn approval_hooks_see_the_question_and_the_answer() {
    let world = World::new();
    let bus = clite_core::hooks::bus_for(&world.home);
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    for name in ["pre_approval_request", "post_approval_response"] {
        let log = seen.clone();
        bus.register(
            name,
            "approval-watch",
            name,
            Arc::new(move |args| {
                log.lock().unwrap().push((name.to_string(), serde_json::Value::Object(args.clone())));
                Ok(None)
            }),
        )
        .unwrap();
    }
    let fake = Fake::answering(Session);
    let decision = world.check("rm -rf build", false, &ctx_with(&world, &fake)).await;
    bus.unregister_plugin("approval-watch");
    assert!(decision.approved);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let (pre, post) = (&seen[0], &seen[1]);
    assert_eq!((pre.0.as_str(), post.0.as_str()), ("pre_approval_request", "post_approval_response"));
    assert_eq!(pre.1["command"], "rm -rf build");
    assert_eq!(pre.1["pattern_keys"], serde_json::json!(["rm_recursive_or_force"]));
    assert_eq!((pre.1["surface"].as_str(), pre.1["session_key"].as_str()), (Some("cli"), Some("s1")));
    assert!(pre.1.get("choice").is_none());
    assert_eq!(post.1["choice"], "session");
}
