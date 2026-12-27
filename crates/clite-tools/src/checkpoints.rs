//! Per-session file checkpoints, so the agent's own edits can be rolled back (port of
//! `tools/checkpoints.py`).
//!
//! Before `write_file` or `patch` changes a file, the file's previous bytes are saved under
//! `<home>/checkpoints/<session id>/turn-<n>/`. One directory per user turn holds every file the
//! agent touched in that turn, so `/rollback` undoes the last turn (or the last n) without
//! reasoning about single edits. A `/goal` run is one user turn, and so are the subagents a turn
//! starts: their edits land in the parent's turn.
//!
//! With the SSH backend the file tools work on the remote host, so the previous bytes are read
//! over the same connection and the change remembers the host (`remote`); `/rollback` puts the
//! file back over a fresh connection to that host, built from the current config (a host no
//! longer configured is reported as skipped). A file changed on a Windows machine of the
//! `hosts` inventory remembers the machine's name (`backend: windows`) and goes back over a
//! fresh WinRM or SSH connection to it. Docker bind-mounts the working directory, so its
//! edits are local files and need nothing extra.
//!
//! Only files changed through the file tools are recorded. A `terminal` command writes through
//! the shell and never passes here; that is the documented boundary of the feature.
//!
//! Two guards hold: a file the read tools refuse is never copied into the store (that would move
//! a secret into a place the model can read), and nothing here fails a write: a checkpoint that
//! cannot be saved is reported in the tool's result, never as a failed edit.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clite_core::{CancellationToken, Config, NamedLocks, Paths, SessionState, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::edits::{Files, Here, too_large};
use crate::environments::{Remote, SshEnvironment};

/// The `SessionState` key the agent sets at the start of every user turn:
/// `{"session": <root session id>, "turn": <n>}`.
pub const STATE_KEY: &str = "checkpoint";
pub const MANIFEST_NAME: &str = "manifest.json";
pub const FILES_DIRNAME: &str = "files";
const TURN_PREFIX: &str = "turn-";
/// A saved file larger than this is not copied; its rollback reports it as skipped.
pub const MAX_FILE_BYTES: u64 = 5_000_000;

/// Manifests are read, changed and written back; parallel tool calls of a session must not
/// interleave. By session directory: putting files back on a slow host holds up no other session.
static STORES: NamedLocks<Mutex<()>> = NamedLocks::new();

fn store_name(session_dir: &Path) -> String {
    session_dir.to_string_lossy().into_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// "modified", "created" (rollback removes it) or "deleted" (rollback brings it back).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    /// The remote host the file lives on (`None`: this machine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteRef>,
}

impl Change {
    /// The path as `/checkpoints` and `/rollback` show it: `host:path` for a remote file.
    pub fn shown(&self) -> String {
        match &self.remote {
            Some(r) => format!("{}:{}", r.host, self.path),
            None => self.path.clone(),
        }
    }
}

/// Where a remote file of a checkpoint lives. Only the address is kept; the client, key and
/// options come from the config at rollback time.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RemoteRef {
    /// The backend, `ssh` or `windows`.
    pub backend: String,
    /// `ssh`: `user@host` or an alias, as `terminal.ssh.host` names it; `windows`: the
    /// machine's name in the `hosts` inventory.
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub port: String,
}

impl RemoteRef {
    pub fn ssh(env: &SshEnvironment) -> RemoteRef {
        RemoteRef { backend: "ssh".into(), host: env.settings.host.clone(), port: env.settings.port.clone() }
    }

    pub fn windows(env: &crate::environments::windows::WindowsEnvironment) -> RemoteRef {
        RemoteRef { backend: "windows".into(), host: env.name.clone(), port: String::new() }
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnGroup {
    pub turn: u64,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RollbackResult {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<(String, String)>,
    pub restored_groups: Vec<u64>,
    /// Something skipped may work later (its host did not answer) and is still stored.
    pub kept: bool,
}

impl RollbackResult {
    pub fn is_empty(&self) -> bool {
        self.restored_groups.is_empty()
    }
    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "No checkpoints to roll back.".into();
        }
        let mut lines = vec![format!(
            "Rolled back {} turn{}: {} file{} restored, {} file{} removed.",
            self.restored_groups.len(),
            plural(self.restored_groups.len()),
            self.restored.len(),
            plural(self.restored.len()),
            self.removed.len(),
            plural(self.removed.len()),
        )];
        for (path, reason) in &self.skipped {
            lines.push(format!("  skipped {path} ({reason})"));
        }
        if self.kept {
            lines.push("What could not be put back is kept: /rollback tries it again.".into());
        }
        lines.join("\n")
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

// ── layout ───────────────────────────────────────────────────────────────────────────────

pub fn store_root(paths: &Paths) -> PathBuf {
    paths.home.join("checkpoints")
}

fn safe_name(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' })
        .collect();
    if safe.is_empty() || safe.chars().all(|c| c == '.') { "session".into() } else { safe }
}

/// Every checkpoint of `session` lives here (the id is made safe, so it can't escape the store).
pub fn session_dir(paths: &Paths, session: &str) -> PathBuf {
    store_root(paths).join(safe_name(session))
}

fn turn_dir(paths: &Paths, session: &str, turn: u64) -> PathBuf {
    session_dir(paths, session).join(format!("{TURN_PREFIX}{turn:05}"))
}

fn read_manifest(dir: &Path) -> Option<TurnGroup> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_NAME)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_manifest(dir: &Path, group: &TurnGroup) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string_pretty(group).map_err(std::io::Error::other)?;
    clite_core::io::atomic_write(&dir.join(MANIFEST_NAME), text.as_bytes())
}

fn turn_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(TURN_PREFIX)))
        .collect();
    dirs.sort();
    dirs
}

/// Every stored turn group of `session`, oldest first (for `/checkpoints`).
pub fn list(paths: &Paths, session: &str) -> Vec<TurnGroup> {
    turn_dirs(&session_dir(paths, session))
        .iter()
        .filter_map(|d| read_manifest(d))
        .filter(|g| !g.changes.is_empty())
        .collect()
}

/// The highest turn number stored for `session` (0 when none), so a resumed session never
/// writes over an older group.
pub fn highest_turn(paths: &Paths, session: &str) -> u64 {
    turn_dirs(&session_dir(paths, session))
        .iter()
        .filter_map(|d| d.file_name()?.to_str()?.strip_prefix(TURN_PREFIX)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

// ── turns ────────────────────────────────────────────────────────────────────────────────

/// Start a new checkpoint turn for `session` (called by the agent for each user message).
/// Returns the turn number.
pub fn begin_turn(state: &SessionState, paths: &Paths, session: &str) -> u64 {
    let previous = state
        .get(STATE_KEY)
        .filter(|v| v["session"].as_str() == Some(session))
        .and_then(|v| v["turn"].as_u64())
        .unwrap_or_else(|| highest_turn(paths, session));
    let turn = previous + 1;
    state.set(STATE_KEY, json!({"session": session, "turn": turn}));
    turn
}

/// The checkpoint turn a tool call belongs to: `(session, turn)`. None outside an agent turn.
pub fn current_turn(ctx: &ToolContext) -> Option<(String, u64)> {
    let value: Value = ctx.session_state.get(STATE_KEY)?;
    Some((value["session"].as_str()?.to_string(), value["turn"].as_u64()?))
}

// ── recording ────────────────────────────────────────────────────────────────────────────

/// The previous state of a file, captured before a tool changes it.
pub struct Before {
    pub path: PathBuf,
    /// The whole content (`None`: there was no file), or why it was not read.
    pub bytes: Result<Option<Vec<u8>>, String>,
    /// The remote host the file lives on (`None`: this machine).
    pub remote: Option<RemoteRef>,
}

impl Before {
    pub fn existed(&self) -> bool {
        !matches!(self.bytes, Ok(None))
    }
}

/// Record a change the tool just made (after the write succeeded). Returns whether the
/// previous state is safely kept (false when nothing was recorded or the copy was skipped).
pub fn record(ctx: &ToolContext, before: Before, deleted: bool) -> bool {
    let Some((session, turn)) = current_turn(ctx) else { return false };
    if crate::gate::check_file_read(&before.path, ctx).is_err() {
        // Never let the store hold what the model may not read.
        return false;
    }
    match record_change(&ctx.paths, &session, turn, before, deleted) {
        Some(change) => change.skipped_reason.is_none(),
        None => false,
    }
}

/// Save the previous state of a file into `turn` of `session`. The first change to a path in a
/// turn wins: rollback restores the state from before the turn began.
pub fn record_change(
    paths: &Paths,
    session: &str,
    turn: u64,
    before: Before,
    deleted: bool,
) -> Option<Change> {
    let store = STORES.of(&store_name(&session_dir(paths, session)));
    let _held = store.lock().unwrap_or_else(|e| e.into_inner());
    let dir = turn_dir(paths, session, turn);
    let mut group = read_manifest(&dir).unwrap_or(TurnGroup { turn, created_at: now(), changes: Vec::new() });
    let path = before.path.to_string_lossy().to_string();
    if let Some(existing) = group.changes.iter().find(|c| c.path == path && c.remote == before.remote) {
        return Some(existing.clone());
    }
    let kind = if !before.existed() {
        "created"
    } else if deleted {
        "deleted"
    } else {
        "modified"
    };
    let mut change = Change {
        path: path.clone(),
        kind: kind.into(),
        saved: None,
        size: 0,
        skipped_reason: None,
        remote: before.remote.clone(),
    };
    match before.bytes {
        Ok(None) => {}
        Ok(Some(bytes)) if bytes.len() as u64 > MAX_FILE_BYTES => {
            change.skipped_reason = Some(too_large(bytes.len() as u64, MAX_FILE_BYTES));
        }
        Ok(Some(bytes)) => {
            change.size = bytes.len() as u64;
            let name = before.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let saved = format!("{:04}-{}", group.changes.len(), safe_name(&name));
            match clite_core::io::atomic_write(&dir.join(FILES_DIRNAME).join(&saved), &bytes) {
                Ok(()) => change.saved = Some(saved),
                Err(e) => change.skipped_reason = Some(format!("could not save the previous content: {e}")),
            }
        }
        Err(reason) => change.skipped_reason = Some(reason),
    }
    group.changes.push(change.clone());
    if let Err(e) = write_manifest(&dir, &group) {
        tracing::warn!("could not write the checkpoint manifest for {session}: {e}");
        return None;
    }
    Some(change)
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ── rollback ─────────────────────────────────────────────────────────────────────────────

/// Restore the last `turns` turn groups of `session` and drop them, newest first, so a file
/// edited in two turns ends at its oldest saved state. `config` names the hosts remote files
/// are put back on. What could not be put back stays stored, for another try. Blocks for as
/// long as those hosts take.
pub fn rollback(paths: &Paths, session: &str, turns: usize, config: &Config) -> RollbackResult {
    let store = STORES.of(&store_name(&session_dir(paths, session)));
    let _held = store.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = RollbackResult::default();
    let groups = list(paths, session);
    let take = turns.max(1).min(groups.len());
    let mut hosts = Hosts { config, home: &paths.home, open: Vec::new() };
    for group in groups[groups.len() - take..].iter().rev() {
        let dir = turn_dir(paths, session, group.turn);
        let left = rollback_group(&dir, group, &mut hosts, &mut result);
        if left.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            result.kept = true;
            if let Err(e) = write_manifest(&dir, &TurnGroup { changes: left, ..group.clone() }) {
                tracing::warn!("could not write the checkpoint manifest for {session}: {e}");
            }
        }
        result.restored_groups.push(group.turn);
    }
    hosts.close();
    result.restored_groups.reverse();
    result
}

/// The local changes of `turn` of `session` (no remote files), for [`crate::self_heal`].
pub fn changes_in_turn(paths: &Paths, session: &str, turn: u64) -> Vec<Change> {
    read_manifest(&turn_dir(paths, session, turn))
        .map(|g| g.changes.into_iter().filter(|c| c.remote.is_none()).collect())
        .unwrap_or_default()
}

/// Put back, from `turn` of `session`, the local files `pick` chooses, and drop them from the
/// turn's checkpoint (the rest of the turn stays for `/rollback`).
pub fn rollback_some(
    paths: &Paths,
    session: &str,
    turn: u64,
    pick: impl Fn(&Change) -> bool,
    config: &Config,
) -> RollbackResult {
    let store = STORES.of(&store_name(&session_dir(paths, session)));
    let _held = store.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = RollbackResult::default();
    let dir = turn_dir(paths, session, turn);
    let Some(group) = read_manifest(&dir) else { return result };
    let (chosen, rest): (Vec<Change>, Vec<Change>) =
        group.changes.iter().cloned().partition(|c| c.remote.is_none() && pick(c));
    if chosen.is_empty() {
        return result;
    }
    let mut hosts = Hosts { config, home: &paths.home, open: Vec::new() };
    let left = rollback_group(&dir, &TurnGroup { changes: chosen, ..group.clone() }, &mut hosts, &mut result);
    hosts.close();
    result.kept = !left.is_empty();
    let mut changes = rest;
    changes.extend(left);
    let kept = TurnGroup { changes, ..group.clone() };
    if let Err(e) = write_manifest(&dir, &kept) {
        tracing::warn!("could not write the checkpoint manifest for {session}: {e}");
    }
    result.restored_groups.push(turn);
    result
}

/// The remote hosts a rollback reaches, connected once each.
struct Hosts<'a> {
    config: &'a Config,
    home: &'a Path,
    open: Vec<(RemoteRef, Result<Remote, String>)>,
}

impl Hosts<'_> {
    fn get(&mut self, remote: &RemoteRef) -> Result<&dyn Files, String> {
        if !self.open.iter().any(|(r, _)| r == remote) {
            let env = match remote.backend.as_str() {
                "ssh" => match crate::environments::ssh_for_checkpoint(
                    self.config,
                    &remote.host,
                    &remote.port,
                    self.home,
                ) {
                    None => Err(format!("the SSH host {} is no longer configured", remote.host)),
                    Some(env) => env.start(&CancellationToken::new()).map(|()| Remote::Ssh(env)),
                },
                "windows" => {
                    crate::environments::windows_for_checkpoint(self.config, &remote.host, self.home)
                        .map(Remote::Windows)
                }
                other => Err(format!("unknown backend {other}")),
            };
            self.open.push((remote.clone(), env));
        }
        let (_, env) = self.open.iter().find(|(r, _)| r == remote).expect("just added");
        match env {
            Ok(Remote::Ssh(ssh)) => Ok(ssh),
            Ok(Remote::Windows(windows)) => Ok(windows),
            Ok(other) => Err(format!("unknown backend {}", other.name())),
            Err(e) => Err(e.clone()),
        }
    }

    fn close(self) {
        for (_, env) in self.open {
            if let Ok(env) = env {
                env.cleanup();
            }
        }
    }
}

/// Put the files of one turn back as they were, the last change first. Returns the changes that
/// failed for a reason that can pass.
fn rollback_group(
    dir: &Path,
    group: &TurnGroup,
    hosts: &mut Hosts<'_>,
    result: &mut RollbackResult,
) -> Vec<Change> {
    let mut left = Vec::new();
    for change in group.changes.iter().rev() {
        let shown = change.shown();
        let created = change.kind == "created";
        if let (false, None) = (created, &change.saved) {
            let reason = change.skipped_reason.clone();
            let reason = reason.unwrap_or_else(|| "no saved copy of the previous content".into());
            result.skipped.push((shown, reason));
            continue;
        }
        match put_back(dir, change, hosts) {
            Ok(()) if created => result.removed.push(shown),
            Ok(()) => result.restored.push(shown),
            Err(reason) => {
                result.skipped.push((shown, reason));
                left.push(change.clone());
            }
        }
    }
    left.reverse();
    left
}

fn put_back(dir: &Path, change: &Change, hosts: &mut Hosts<'_>) -> Result<(), String> {
    let files: &dyn Files = match &change.remote {
        None => &Here,
        Some(remote) => hosts.get(remote)?,
    };
    let path = Path::new(&change.path);
    match &change.saved {
        None => files.remove(path).map_err(|e| format!("could not remove: {e}")),
        Some(saved) => {
            let bytes = std::fs::read(dir.join(FILES_DIRNAME).join(saved))
                .map_err(|e| format!("could not read the saved copy: {e}"))?;
            files.write(path, &bytes).map_err(|e| format!("could not restore: {e}"))
        }
    }
}

// ── pruning ──────────────────────────────────────────────────────────────────────────────

/// Trim the store: drop groups older than `retention_days` (0 = keep), then the oldest groups
/// of any session whose store is over `max_bytes` (0 = no cap). Best effort.
pub fn prune(paths: &Paths, retention_days: f64, max_bytes: u64) {
    let Ok(sessions) = std::fs::read_dir(store_root(paths)) else { return };
    let cutoff = (retention_days > 0.0).then(|| now() - retention_days * 86400.0);
    for session in sessions.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let store = STORES.of(&store_name(&session));
        // One that is in use is trimmed another time.
        let Ok(_held) = store.try_lock() else { continue };
        for dir in turn_dirs(&session) {
            let old = match (cutoff, read_manifest(&dir)) {
                (Some(cutoff), Some(g)) => g.created_at > 0.0 && g.created_at < cutoff,
                _ => false,
            };
            if old {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        if max_bytes > 0 {
            for dir in turn_dirs(&session) {
                if dir_size(&session) <= max_bytes {
                    break;
                }
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        if turn_dirs(&session).is_empty() {
            // Only an empty one goes: another process may be saving something in it right now.
            let _ = std::fs::remove_dir(&session);
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() { dir_size(&p) } else { e.metadata().map(|m| m.len()).unwrap_or(0) }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(path: &Path) -> Before {
        Here.look(path, MAX_FILE_BYTES).unwrap()
    }

    fn paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        (dir, paths)
    }

    #[test]
    fn records_and_rolls_back_a_turn() {
        let (dir, paths) = paths();
        let edited = dir.path().join("a.txt");
        let made = dir.path().join("new.txt");
        std::fs::write(&edited, "one").unwrap();
        let state = SessionState::default();
        assert_eq!(begin_turn(&state, &paths, "s1"), 1);
        // Two edits of one file in a turn keep the state from before the turn.
        let b = look(&edited);
        std::fs::write(&edited, "two").unwrap();
        record_change(&paths, "s1", 1, b, false).unwrap();
        let b = look(&edited);
        std::fs::write(&edited, "three").unwrap();
        record_change(&paths, "s1", 1, b, false).unwrap();
        let b = look(&made);
        std::fs::write(&made, "x").unwrap();
        assert_eq!(record_change(&paths, "s1", 1, b, false).unwrap().kind, "created");
        let groups = list(&paths, "s1");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].changes.len(), 2);

        assert_eq!(begin_turn(&state, &paths, "s1"), 2);
        let b = look(&edited);
        std::fs::write(&edited, "four").unwrap();
        record_change(&paths, "s1", 2, b, false).unwrap();

        let r = rollback(&paths, "s1", 1, &Config::default());
        assert_eq!(r.restored_groups, vec![2]);
        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "three");
        let r = rollback(&paths, "s1", 5, &Config::default());
        assert_eq!(r.restored_groups, vec![1]);
        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "one");
        assert!(!made.exists());
        assert_eq!(r.summary(), "Rolled back 1 turn: 1 file restored, 1 file removed.");
        assert!(rollback(&paths, "s1", 1, &Config::default()).is_empty());
    }

    #[test]
    fn deleted_files_come_back_and_turns_continue_after_resume() {
        let (dir, paths) = paths();
        let gone = dir.path().join("gone.txt");
        std::fs::write(&gone, "keep me").unwrap();
        let b = look(&gone);
        std::fs::remove_file(&gone).unwrap();
        assert_eq!(record_change(&paths, "s", 7, b, true).unwrap().kind, "deleted");
        // A fresh session state (a resumed session) continues above the stored turns.
        assert_eq!(begin_turn(&SessionState::default(), &paths, "s"), 8);
        rollback(&paths, "s", 1, &Config::default());
        assert_eq!(std::fs::read_to_string(&gone).unwrap(), "keep me");
    }

    #[test]
    fn a_directory_is_never_removed_and_what_failed_can_be_tried_again() {
        let (dir, paths) = paths();
        let made = dir.path().join("made");
        record_change(&paths, "s", 1, look(&made), false).unwrap();
        // The agent made a file; since then somebody put a directory in its place.
        std::fs::create_dir(&made).unwrap();
        std::fs::write(made.join("precious.txt"), "x").unwrap();
        let r = rollback(&paths, "s", 1, &Config::default());
        assert!(r.removed.is_empty() && r.kept, "{r:?}");
        assert!(r.summary().contains("tries it again"), "{}", r.summary());
        assert!(made.join("precious.txt").exists());

        std::fs::remove_dir_all(&made).unwrap();
        std::fs::write(&made, "x").unwrap();
        let r = rollback(&paths, "s", 1, &Config::default());
        assert!(!r.kept && r.removed.len() == 1, "{r:?}");
        assert!(!made.exists() && list(&paths, "s").is_empty());
    }

    #[test]
    fn a_file_that_is_too_large_is_reported_and_not_kept() {
        let (dir, paths) = paths();
        let big = dir.path().join("big");
        let before = Before {
            path: big.clone(),
            bytes: Ok(Some(vec![b'x'; MAX_FILE_BYTES as usize + 1])),
            remote: None,
        };
        let change = record_change(&paths, "s", 1, before, false).unwrap();
        assert!(change.saved.is_none() && change.skipped_reason.unwrap().contains("more than the"));
        let r = rollback(&paths, "s", 1, &Config::default());
        assert_eq!((r.skipped.len(), r.kept), (1, false));
        assert!(list(&paths, "s").is_empty());
    }

    #[test]
    fn crafted_session_ids_stay_inside_the_store() {
        let (_dir, paths) = paths();
        let d = session_dir(&paths, "../../etc");
        assert!(d.starts_with(store_root(&paths)));
        assert_eq!(session_dir(&paths, ".."), store_root(&paths).join("session"));
    }

    #[test]
    fn prune_drops_old_and_oversized_groups() {
        let (dir, paths) = paths();
        let f = dir.path().join("f.txt");
        for turn in 1..=3 {
            std::fs::write(&f, "x".repeat(1000)).unwrap();
            record_change(&paths, "s", turn, look(&f), false).unwrap();
        }
        prune(&paths, 0.0, 2700);
        let left: Vec<u64> = list(&paths, "s").iter().map(|g| g.turn).collect();
        assert_eq!(left, vec![2, 3]);
        prune(&paths, 0.0, 1);
        assert!(!session_dir(&paths, "s").exists());
    }
}
