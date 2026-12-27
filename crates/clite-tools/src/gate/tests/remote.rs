//! Commands for another machine: root is asked about every time, Windows shells are read by
//! their own reader, and auto mode leaves both to the user.

use std::sync::Arc;

use clite_core::{
    ActionReviewer, ApprovalChoice, Approver, PermissionMode, ReviewRequest, ReviewVerdict, async_trait,
};

use super::{Fake, World};
use crate::gate::{
    REMOTE_ROOT_KEY, RemoteShell, check_remote_command, remote_root_matches, windows_path_self_access,
};

struct AllowAll;

#[async_trait]
impl ActionReviewer for AllowAll {
    async fn review(&self, _request: ReviewRequest) -> ReviewVerdict {
        ReviewVerdict::Allow
    }
}

#[test]
fn root_is_found_at_command_positions() {
    for command in [
        "sudo systemctl restart nginx",
        "cd /srv && sudo -u postgres psql",
        "env FOO=1 sudo ls",
        "/usr/bin/sudo id",
        "su -c 'id' root",
        "doas reboot",
        "pkexec bash",
        "ls; run0 id",
    ] {
        assert_eq!(remote_root_matches(command).len(), 1, "{command}");
        assert_eq!(remote_root_matches(command)[0].key, REMOTE_ROOT_KEY);
    }
    for command in ["echo sudo", "grep -r sudo /etc", "ls /etc/sudoers.d", "cat su.txt", "uptime"] {
        assert!(remote_root_matches(command).is_empty(), "{command}");
    }
}

#[test]
fn windows_paths_into_the_agent_home() {
    assert!(windows_path_self_access(r"C:\Users\me\.clite-rust\config.yaml").is_some());
    assert!(windows_path_self_access("C:/Users/me/.CLITE/.env").is_some());
    assert!(windows_path_self_access(r"C:\work\clite-rust-notes.txt").is_none());
}

#[tokio::test]
async fn root_on_another_machine_is_asked_every_time_even_in_auto_mode() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Session);
    let mut ctx = world.ctx("cli", "on", fake.clone() as Arc<dyn Approver>);
    for _ in 0..2 {
        let decision = check_remote_command("sudo apt-get update", "/srv", RemoteShell::Posix, &ctx).await;
        assert!(decision.approved);
    }
    assert_eq!(fake.asked().len(), 2, "a yes to root is never remembered");
    ctx.mode = PermissionMode::Auto;
    ctx.reviewer = Some(Arc::new(AllowAll) as Arc<dyn ActionReviewer>);
    check_remote_command("sudo apt-get update", "/srv", RemoteShell::Posix, &ctx).await;
    assert_eq!(fake.asked().len(), 3, "the reviewer does not answer for root");
    // An ordinary command, and a delete, follow the local rules.
    let decision = check_remote_command("uptime", "/srv", RemoteShell::Posix, &ctx).await;
    assert!(decision.approved && decision.choice == "auto");
    let decision = check_remote_command("rm -rf /srv/old", "/srv", RemoteShell::Posix, &ctx).await;
    assert_eq!(decision.choice, "reviewed", "{decision:?}");
}

#[tokio::test]
async fn powershell_commands_are_read_by_their_own_reader() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let ctx = world.ctx("cli", "on", fake.clone() as Arc<dyn Approver>);
    let ok = check_remote_command(
        "Get-ChildItem C:\\work | Select -First 3",
        "C:\\work",
        RemoteShell::PowerShell,
        &ctx,
    )
    .await;
    assert!(ok.approved, "{ok:?}");
    for (command, shell) in [
        ("Remove-Item C:\\work\\x -Recurse -Force", RemoteShell::PowerShell),
        ("Set-Content C:\\work\\a.txt 'x'", RemoteShell::PowerShell),
        ("powershell -enc ZQBjAGgAbwA=", RemoteShell::PowerShell),
        ("rd /s /q C:\\work\\old", RemoteShell::Cmd),
        ("format d: /q", RemoteShell::Cmd),
    ] {
        let decision = check_remote_command(command, "C:\\work", shell, &ctx).await;
        assert!(!decision.approved, "{command}: {decision:?}");
    }
    assert_eq!(fake.asked().len(), 5);

    let mut plan = world.ctx("cli", "plan", fake.clone() as Arc<dyn Approver>);
    plan.mode = PermissionMode::Plan;
    assert!(check_remote_command("Get-Process", ".", RemoteShell::PowerShell, &plan).await.approved);
    let refused = check_remote_command("New-Item x.txt", ".", RemoteShell::PowerShell, &plan).await;
    assert_eq!(refused.choice, "plan");

    let long = format!("Write-Output '{}'", "a".repeat(30_000));
    assert_eq!(check_remote_command(&long, ".", RemoteShell::PowerShell, &ctx).await.choice, "too_complex");
}
