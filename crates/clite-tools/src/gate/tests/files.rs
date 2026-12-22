//! What the file tools may write and read (port of tools/file_safety.py's tests).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::World;
use crate::gate::file_safety::{read_denied_reason, write_denied_reason};
use crate::gate::file_write_decision;

fn write_reason(world: &World, path: &Path) -> Option<String> {
    write_denied_reason(path, &world.user_home.join("project"), &world.scope())
}

fn read_reason(world: &World, path: &Path) -> Option<String> {
    read_denied_reason(path, &world.user_home.join("project"), &world.scope())
}

#[test]
fn the_agents_settings_and_credentials_are_never_written_by_a_file_tool() {
    let world = World::new();
    for home in [&world.home, &world.legacy] {
        for tail in [
            ".env",
            "config.yaml",
            "auth.json",
            "tokens.json",
            "shell-hooks-allowlist.json",
            "gateway/pairing.json",
            "a2a/tokens.json",
            "a2a/tasks/0f3c.json",
            "cron/scripts/job.py",
            "integrity.json",
            "cron/autonomy/STOP",
            "profiles/work/.env",
            "profiles/work/config.yaml",
            "CONFIG.YAML",
        ] {
            let path = home.join(tail);
            let reason = write_reason(&world, &path);
            assert!(reason.is_some(), "{}", path.display());
            let decision = file_write_decision(&path, Path::new("/tmp"), &world.scope());
            assert!(!decision.approved && decision.choice == "hardline", "{}", path.display());
        }
        let db = write_reason(&world, &home.join("state.db")).expect("state.db");
        assert!(db.contains("session database"), "{db}");
        assert!(read_reason(&world, &home.join("state.db")).is_none(), "the database may be read");
    }
}

#[test]
fn ordinary_files_in_the_home_and_elsewhere_are_writable() {
    let world = World::new();
    for path in [
        world.legacy.join("skills/demo/SKILL.md"),
        world.home.join("memories/notes.md"),
        world.home.join("config.yaml.bak"),
        world.home.join("a2a/inbox/0f3c/report.csv"),
        world.user_home.join("project/notes.txt"),
        PathBuf::from("/tmp/scratch.txt"),
        PathBuf::from("notes.txt"),
    ] {
        assert_eq!(write_reason(&world, &path), None, "{}", path.display());
    }
}

#[test]
fn credentials_are_never_read_by_a_file_tool() {
    let world = World::new();
    for home in [&world.home, &world.legacy] {
        for tail in [".env", "auth.json", "tokens.json", "profiles/work/.env"] {
            let reason = read_reason(&world, &home.join(tail));
            assert!(reason.is_some_and(|r| r.contains("credentials")), "{tail}");
        }
        assert!(
            read_reason(&world, &home.join("config.yaml")).is_none(),
            "the policy names secrets, holds none"
        );
    }
    for tail in [".ssh/id_rsa", ".aws/credentials", ".netrc", ".docker/config.json"] {
        let path = world.user_home.join(tail);
        assert!(read_reason(&world, &path).is_some(), "{tail}");
        assert!(write_reason(&world, &path).is_some(), "{tail}");
    }
    assert!(read_reason(&world, &world.user_home.join("project/.env")).is_none(), "a project's own .env");
}

#[test]
fn own_code_and_system_files_are_not_written() {
    let world = World::new();
    let core = world.pkg.join("tools/approval.py");
    assert!(write_reason(&world, &core).is_some_and(|r| r.contains("C-lite's own code")));
    assert!(read_reason(&world, &core).is_none(), "reading the code is fine");
    let rust = world.repo.join("clite-rust/crates/clite-tools/src/gate/mod.rs");
    assert!(write_reason(&world, &rust).is_some_and(|r| r.contains("C-lite's own code")));
    for path in ["/etc/passwd", "/usr/bin/env", "/boot/grub/grub.cfg", "/dev/sda"] {
        assert!(write_reason(&world, Path::new(path)).is_some(), "{path}");
    }
}

#[test]
fn a_relative_path_or_a_symlink_is_judged_by_where_it_lands() {
    let world = World::new();
    let scope = world.scope();
    assert!(write_denied_reason(Path::new(".env"), &world.legacy, &scope).is_some());
    assert!(write_denied_reason(Path::new("../.env"), &world.legacy.join("skills"), &scope).is_some());
    assert!(write_denied_reason(Path::new("tools/approval.py"), &world.pkg, &scope).is_some());
    #[cfg(unix)]
    {
        let link = world.user_home.join("project/innocent.txt");
        std::os::unix::fs::symlink(world.home.join(".env"), &link).unwrap();
        assert!(write_denied_reason(&link, Path::new("/tmp"), &scope).is_some());
        assert!(read_denied_reason(&link, Path::new("/tmp"), &scope).is_some());
        let dir_link = world.user_home.join("project/home-link");
        std::os::unix::fs::symlink(&world.legacy, &dir_link).unwrap();
        assert!(read_denied_reason(&dir_link.join(".env"), Path::new("/tmp"), &scope).is_some());
    }
}

#[tokio::test]
async fn the_public_entry_points_resolve_against_the_context() {
    let world = World::new();
    let mut ctx = world.ctx("cli", "off", Arc::new(clite_core::approval::ApproveAll));
    ctx.cwd = world.home.clone();
    // A protected file is refused in every mode, --yolo included.
    let decision = crate::gate::check_file_write(Path::new(".env"), &ctx).await;
    assert!(!decision.approved && decision.choice == "hardline", "{decision:?}");
    assert!(crate::gate::check_file_read(Path::new(".env"), &ctx).is_err());
    assert!(crate::gate::check_file_read(Path::new("config.yaml"), &ctx).is_ok());
    ctx.cwd = world.user_home.join("project");
    assert!(crate::gate::check_file_write(Path::new("notes.txt"), &ctx).await.approved);
}
