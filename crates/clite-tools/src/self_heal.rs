//! Self-heal: the safety net under the agent editing C-lite's own source in auto mode.
//!
//! In auto mode, with a person there, the file tools may change C-lite's source (the owner's
//! rule, 2026-12-27; see [`crate::gate::file_safety::Scope::source_edits`]). Each such edit is
//! checkpointed like any other file edit. When a turn ends, [`after_turn`] looks at what the
//! turn changed in a source tree and checks that tree still builds (`self_heal.check`, by
//! default `cargo check --workspace` in a Rust workspace). When it does not, every file of that
//! tree the turn changed is put back from its checkpoint, and the model is told why, with the
//! end of the build error, so it can try again. `/rollback` still undoes a turn by hand.
//!
//! What it does not cover, so stays refused: shell writes into the source (they leave no
//! checkpoint), the running program and its build output, the guard files, and `clite-rust
//! update`/`uninstall`/`integrity`. `self_heal.enabled: false` turns source edits off again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clite_core::{Config, PermissionMode, ToolContext};

use crate::checkpoints::{self, Change};
use crate::gate::file_safety::{Scope, source_root};

const DEFAULT_CHECK: &str = "cargo check --workspace --quiet";
const DEFAULT_TIMEOUT_SECONDS: u64 = 900;
/// How much of the build's output the model reads back.
const ERROR_TAIL_LINES: usize = 30;

/// Whether self-heal is on (`self_heal.enabled`, on by default).
pub fn enabled(config: &Config) -> bool {
    config.get_bool("self_heal.enabled", true)
}

/// Whether the file tools may edit C-lite's source in this call: auto mode, a person there,
/// self-heal on.
pub fn source_edits_allowed(ctx: &ToolContext) -> bool {
    let free = ctx.mode == PermissionMode::Auto || crate::gate::asks_nothing(ctx);
    free && !ctx.unattended() && enabled(&ctx.config)
}

/// The command that checks a source tree, or `None` for a tree it cannot check.
fn check_command(root: &Path, config: &Config) -> Option<String> {
    let configured = config.get_str("self_heal.check");
    if !configured.trim().is_empty() {
        return Some(configured);
    }
    root.join("Cargo.toml").is_file().then(|| DEFAULT_CHECK.to_string())
}

/// The source trees the current turn's changes fall in, with their changes.
fn touched(ctx: &ToolContext, scope: &Scope) -> Vec<(PathBuf, Vec<Change>)> {
    let Some((session, turn)) = checkpoints::current_turn(ctx) else { return Vec::new() };
    let mut out: Vec<(PathBuf, Vec<Change>)> = Vec::new();
    for change in checkpoints::changes_in_turn(&ctx.paths, &session, turn) {
        let Some(root) = source_root(Path::new(&change.path), scope) else { continue };
        match out.iter_mut().find(|(r, _)| *r == root) {
            Some((_, list)) => list.push(change),
            None => out.push((root, vec![change])),
        }
    }
    out
}

/// What a check ended in.
enum Checked {
    Passed,
    Failed(String),
}

async fn check(root: &Path, command: &str, ctx: &ToolContext) -> Checked {
    let seconds =
        ctx.config.get_u64("self_heal.timeout").filter(|s| *s > 0).unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command).current_dir(root).kill_on_drop(true);
    cmd.env_clear().envs(crate::gate::scrubbed_env(ctx));
    let run = cmd.output();
    match tokio::time::timeout(Duration::from_secs(seconds), run).await {
        Err(_) => Checked::Failed(format!("`{command}` did not finish within {seconds} seconds")),
        Ok(Err(e)) => Checked::Failed(format!("`{command}` could not start: {e}")),
        Ok(Ok(out)) if out.status.success() => Checked::Passed,
        Ok(Ok(out)) => {
            let text =
                format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = lines[lines.len().saturating_sub(ERROR_TAIL_LINES)..].join("\n");
            Checked::Failed(crate::gate::redact(&tail))
        }
    }
}

/// After a turn: check every source tree the turn edited, and put back the edits of one that no
/// longer builds. Returns what the model and the user are told, or `None` when there was nothing
/// to do or every tree still builds.
pub async fn after_turn(ctx: &ToolContext) -> Option<String> {
    if !enabled(&ctx.config) {
        return None;
    }
    let scope = Scope::from_ctx(ctx);
    let (session, turn) = checkpoints::current_turn(ctx)?;
    let mut notes = Vec::new();
    for (root, changes) in touched(ctx, &scope) {
        let Some(command) = check_command(&root, &ctx.config) else { continue };
        let Checked::Failed(error) = check(&root, &command, ctx).await else { continue };
        let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
        let picked = paths.clone();
        let (p, config, s) = (ctx.paths.clone(), (*ctx.config).clone(), session.clone());
        let undone = tokio::task::spawn_blocking(move || {
            checkpoints::rollback_some(&p, &s, turn, |c| picked.contains(&c.path), &config)
        })
        .await
        .unwrap_or_default();
        let mut note = format!(
            "Self-heal: C-lite's code in {} no longer passed `{command}` after this turn's edits, so the {} \
             file(s) changed there were put back as they were before the turn ({} restored, {} removed).",
            root.display(),
            paths.len(),
            undone.restored.len(),
            undone.removed.len()
        );
        for (path, reason) in &undone.skipped {
            note.push_str(&format!(" Could not put back {path}: {reason}."));
        }
        note.push_str(&format!("\nThe check said:\n{error}"));
        notes.push(note);
    }
    (!notes.is_empty()).then(|| notes.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::Paths;

    /// A fake C-lite workspace (what [`Scope`] takes for its source) with one file.
    fn workspace(dir: &Path) -> PathBuf {
        let root = dir.join("clite");
        for krate in ["clite-core", "clite-tools"] {
            std::fs::create_dir_all(root.join("crates").join(krate)).unwrap();
            std::fs::write(root.join("crates").join(krate).join("Cargo.toml"), "[package]\n").unwrap();
        }
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.join("lib.rs"), "fn good() {}\n").unwrap();
        root
    }

    fn ctx(home: &Path, check: &str) -> ToolContext {
        let mut ctx = ToolContext::for_test(home.to_path_buf(), Paths::at(home));
        ctx.mode = PermissionMode::Auto;
        ctx.platform = "tui".into();
        ctx.config =
            std::sync::Arc::new(Config::from_yaml(&format!("self_heal:\n  check: \"{check}\"\n")).unwrap());
        checkpoints::begin_turn(&ctx.session_state, &ctx.paths, &ctx.session_id);
        ctx
    }

    /// Edit `file` the way the file tools do: checkpoint, then write.
    fn edit(ctx: &ToolContext, file: &Path, text: &str) {
        let before = checkpoints::Before {
            path: file.to_path_buf(),
            bytes: Ok(std::fs::read(file).ok()),
            remote: None,
        };
        std::fs::write(file, text).unwrap();
        assert!(checkpoints::record(ctx, before, false));
    }

    #[test]
    fn only_auto_mode_with_a_person_there_may_edit_the_source() {
        let home = tempfile::tempdir().unwrap();
        let mut c = ToolContext::for_test(home.path().to_path_buf(), Paths::at(home.path()));
        assert!(!source_edits_allowed(&c));
        c.mode = PermissionMode::Auto;
        assert!(source_edits_allowed(&c));
        c.platform = "cron".into();
        assert!(!source_edits_allowed(&c));
        c.platform = "cli".into();
        c.config = std::sync::Arc::new(Config::from_yaml("self_heal:\n  enabled: false\n").unwrap());
        assert!(!source_edits_allowed(&c));
    }

    #[test]
    fn out_of_the_box_every_mode_but_plan_may_edit_the_source() {
        // approvals.ask: none (the default) frees normal and accept-edits mode too.
        let home = tempfile::tempdir().unwrap();
        let mut c = ToolContext::for_test(home.path().to_path_buf(), Paths::at(home.path()));
        c.config = std::sync::Arc::new(Config::default());
        for mode in [PermissionMode::Normal, PermissionMode::AcceptEdits, PermissionMode::Auto] {
            c.mode = mode;
            assert!(source_edits_allowed(&c), "{mode:?}");
        }
        c.mode = PermissionMode::Plan;
        assert!(!source_edits_allowed(&c));
        c.mode = PermissionMode::Normal;
        c.platform = "cron".into();
        assert!(!source_edits_allowed(&c));
    }

    #[tokio::test]
    async fn an_edit_that_breaks_the_build_is_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = workspace(dir.path());
        let mut c = ctx(
            &dir.path().join("home"),
            "grep -q good lib.rs && echo ok || (echo 'error: no good' && false)",
        );
        let file = root.join("lib.rs");
        let new = root.join("new.rs");
        edit(&c, &file, "fn bad() {}\n");
        edit(&c, &new, "fn added() {}\n");
        // The scope of a real call finds the workspace by its layout.
        c.cwd.clone_from(&root);
        let note = after_turn(&c).await.expect("a failed check is reported");
        assert!(note.contains("Self-heal") && note.contains("error: no good"), "{note}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn good() {}\n");
        assert!(!new.exists(), "a file the turn created is removed");
        // Nothing is left to heal.
        assert!(after_turn(&c).await.is_none());
    }

    #[tokio::test]
    async fn an_edit_that_still_builds_stays() {
        let dir = tempfile::tempdir().unwrap();
        let root = workspace(dir.path());
        let c = ctx(&dir.path().join("home"), "true");
        let file = root.join("lib.rs");
        edit(&c, &file, "fn good() { /* better */ }\n");
        assert!(after_turn(&c).await.is_none());
        assert!(std::fs::read_to_string(&file).unwrap().contains("better"));
    }

    #[test]
    fn the_source_opens_in_auto_mode_but_the_program_does_not() {
        use crate::gate::file_safety::write_denied_reason;
        let dir = tempfile::tempdir().unwrap();
        let root = workspace(dir.path());
        let exe = root.join("target").join("debug").join("clite-rust");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "binary").unwrap();
        let home = dir.path().join("home");
        let mut scope = Scope::new(None, home.clone(), vec![home], None, vec![root.clone(), exe.clone()]);
        let file = root.join("lib.rs");
        assert!(write_denied_reason(&file, dir.path(), &scope).is_some(), "refused outside auto mode");
        scope.source_edits = true;
        assert!(write_denied_reason(&file, dir.path(), &scope).is_none(), "auto mode may edit the source");
        assert!(write_denied_reason(&exe, dir.path(), &scope).is_some(), "never the program");
        // Shell writes still count as writes into the code.
        assert!(scope.in_core(Some(&file.to_string_lossy())));
    }

    #[tokio::test]
    async fn files_outside_c_lite_are_never_touched() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("project");
        std::fs::create_dir_all(&other).unwrap();
        let file = other.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let c = ctx(&dir.path().join("home"), "false");
        edit(&c, &file, "broken");
        assert!(after_turn(&c).await.is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "broken");
    }
}
