//! The curator (port of `skills/curator.py` and the curator step of
//! `runtime/maintenance.py`): keep the agent's own skill library from growing without bound.
//!
//! Rules it never breaks:
//!
//! * It only touches skills the agent created (`created_by: agent` in the usage sidecar,
//!   `<home>/skills/.usage.json`). Bundled skills and skills the user wrote or installed are
//!   never candidates.
//! * It archives; it never deletes. An archived skill moves to `<home>/skills/.archive/` and
//!   can be restored by moving it back (`skills restore`).

use std::path::{Path, PathBuf};

use anyhow::bail;
use clite_core::{Config, Paths};
use clite_tools::tools::skill_usage::load_usage;
use clite_tools::tools::skills::discover_skills;
use serde_json::{Map, Value, json};

pub const DEFAULT_STALE_DAYS: i64 = 30;
/// How often the automatic pass may run, by default (`curator.interval_hours`).
pub const DEFAULT_INTERVAL_HOURS: f64 = 24.0 * 7.0;
const DAY: f64 = 86_400.0;

pub fn archive_dir(paths: &Paths) -> PathBuf {
    paths.skills_dir().join(".archive")
}

fn state_path(paths: &Paths) -> PathBuf {
    paths.skills_dir().join(".hub").join("curator.json")
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn number(entry: &Map<String, Value>, key: &str) -> f64 {
    entry.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// A local skill the curator may act on.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub directory: PathBuf,
    pub use_count: i64,
    pub last_used_at: Option<f64>,
    pub successes: i64,
    pub failures: i64,
}

impl Candidate {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "use_count": self.use_count,
            "last_used_at": self.last_used_at,
            "successes": self.successes,
            "failures": self.failures,
        })
    }
}

/// Agent-created skills in the local tier, with their usage entry.
fn agent_skills(paths: &Paths, config: &Config, cwd: &Path) -> Vec<(Candidate, Map<String, Value>)> {
    let usage = load_usage(paths);
    discover_skills(cwd, paths, config, true, true)
        .into_iter()
        .filter(|s| s.tier == "local")
        .filter_map(|s| {
            let entry = usage.get(&s.name)?.as_object()?.clone();
            if entry.get("created_by").and_then(Value::as_str) != Some("agent") {
                return None;
            }
            let count = |k: &str| number(&entry, k) as i64;
            let candidate = Candidate {
                name: s.name.clone(),
                directory: s.directory.clone(),
                use_count: count("use_count"),
                last_used_at: entry.get("last_used_at").and_then(Value::as_f64),
                successes: count("successes"),
                failures: count("failures"),
            };
            Some((candidate, entry))
        })
        .collect()
}

/// Agent-created local skills not used for `stale_days` (never used: counted from creation).
pub fn find_stale(
    paths: &Paths,
    config: &Config,
    cwd: &Path,
    stale_days: i64,
    at: Option<f64>,
) -> Vec<Candidate> {
    let cutoff = at.unwrap_or_else(now) - stale_days as f64 * DAY;
    agent_skills(paths, config, cwd)
        .into_iter()
        .filter(|(_, entry)| {
            let last = entry
                .get("last_used_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| number(entry, "created_at"));
            last < cutoff
        })
        .map(|(c, _)| c)
        .collect()
}

/// Agent-created local skills that the runs using them mostly failed (verified outcomes).
pub fn find_ineffective(
    paths: &Paths,
    config: &Config,
    cwd: &Path,
    min_outcomes: i64,
    max_failure_rate: f64,
) -> Vec<Candidate> {
    agent_skills(paths, config, cwd)
        .into_iter()
        .map(|(c, _)| c)
        .filter(|c| {
            let total = c.successes + c.failures;
            total >= min_outcomes && total > 0 && c.failures as f64 / total as f64 >= max_failure_rate
        })
        .collect()
}

/// The failing agent-made skills of `paths` as the autonomous loop asks for them (its
/// failing-skills discoverer offers to repair each one).
pub fn failing_skills(
    paths: &Paths,
    min_outcomes: i64,
    max_failure_rate: f64,
) -> Vec<clite_cron::discovery::FailingSkill> {
    let config = Config::load(&paths.config_file()).unwrap_or_default();
    find_ineffective(paths, &config, &paths.home, min_outcomes, max_failure_rate)
        .into_iter()
        .map(|c| clite_cron::discovery::FailingSkill {
            name: c.name,
            successes: c.successes,
            failures: c.failures,
        })
        .collect()
}

/// Let the autonomous loop reach the curator (once per process, at start).
pub fn install_for_loop() {
    clite_cron::discovery::install_skill_curator(std::sync::Arc::new(failing_skills));
}

/// Move a local skill into `.archive/<name>-<YYYYmmdd-HHMMSS>`. Any local skill can be
/// archived by hand; the automatic pass only picks agent-created ones.
pub fn archive_skill(paths: &Paths, config: &Config, cwd: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let Some(skill) = discover_skills(cwd, paths, config, true, true).into_iter().find(|s| s.name == name)
    else {
        bail!("{name:?} is not a local skill");
    };
    if skill.tier != "local" {
        bail!("{name:?} is not a local skill");
    }
    super::hub::safe_local_path(&paths.skills_dir(), &skill.directory)?;
    let archive = archive_dir(paths);
    std::fs::create_dir_all(&archive)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut destination = archive.join(format!("{name}-{stamp}"));
    let mut n = 1;
    while destination.exists() {
        // Two archives within the same second keep both copies.
        destination = archive.join(format!("{name}-{stamp}{n}"));
        n += 1;
    }
    std::fs::rename(&skill.directory, &destination)?;
    Ok(destination)
}

/// The archived skills, by directory name, newest name last.
pub fn list_archived(paths: &Paths) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(archive_dir(paths)) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// The skill name inside an archive name: everything before the last two `-` parts.
pub fn archived_skill_name(archived: &str) -> String {
    let parts: Vec<&str> = archived.rsplitn(3, '-').collect();
    if parts.len() == 3 { parts[2].to_string() } else { archived.to_string() }
}

/// Move an archived skill back into the local tier (`<home>/skills/<name>`).
pub fn restore_skill(paths: &Paths, archived: &str) -> anyhow::Result<PathBuf> {
    if archived.is_empty() || archived.contains('/') || archived.contains('\\') || archived.starts_with('.') {
        bail!("no archived skill named {archived:?}");
    }
    let source = archive_dir(paths).join(archived);
    if !source.is_dir() || source.is_symlink() {
        bail!("no archived skill named {archived:?}");
    }
    let name = archived_skill_name(archived);
    let destination = paths.skills_dir().join(&name);
    if destination.exists() {
        bail!("a skill named {name:?} already exists");
    }
    std::fs::rename(&source, &destination)?;
    Ok(destination)
}

/// What one curator pass found and did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CuratorReport {
    pub stale: Vec<Candidate>,
    pub ineffective: Vec<Candidate>,
    pub archived: Vec<PathBuf>,
    pub dry_run: bool,
}

impl CuratorReport {
    pub fn to_json(&self) -> Value {
        json!({
            "stale": self.stale.iter().map(Candidate::to_json).collect::<Vec<_>>(),
            "ineffective": self.ineffective.iter().map(Candidate::to_json).collect::<Vec<_>>(),
            "archived": self.archived.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
            "dry_run": self.dry_run,
        })
    }
}

/// Archive stale and ineffective agent-created skills. `dry_run` only reports.
pub fn run_curator(
    paths: &Paths,
    config: &Config,
    cwd: &Path,
    stale_days: i64,
    dry_run: bool,
    at: Option<f64>,
) -> CuratorReport {
    let stale = find_stale(paths, config, cwd, stale_days, at);
    let ineffective: Vec<Candidate> = find_ineffective(paths, config, cwd, 5, 0.6)
        .into_iter()
        .filter(|c| !stale.iter().any(|s| s.name == c.name))
        .collect();
    let mut archived = Vec::new();
    if !dry_run {
        for candidate in stale.iter().chain(&ineffective) {
            match archive_skill(paths, config, cwd, &candidate.name) {
                Ok(path) => archived.push(path),
                Err(e) => tracing::warn!("curator could not archive {}: {e}", candidate.name),
            }
        }
    }
    CuratorReport { stale, ineffective, archived, dry_run }
}

/// The automatic pass: at most once per `curator.interval_hours` (default a week), when
/// `curator.enabled` (default on). Returns the report when it ran. Never fails: a broken
/// curator is a logged note, not a failed session.
pub fn run_maintenance(paths: &Paths, config: &Config, cwd: &Path, at: Option<f64>) -> Option<CuratorReport> {
    let enabled = config.get_json("curator.enabled").map(|v| crate::truthy(&v)).unwrap_or(true);
    if !enabled {
        return None;
    }
    let interval =
        config.get_json("curator.interval_hours").and_then(|v| v.as_f64()).unwrap_or(DEFAULT_INTERVAL_HOURS)
            * 3600.0;
    if interval <= 0.0 {
        return None;
    }
    let moment = at.unwrap_or_else(now);
    let state = state_path(paths);
    let last = std::fs::read_to_string(&state)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("last_run").and_then(Value::as_f64))
        .unwrap_or(0.0);
    if moment - last < interval {
        return None;
    }
    // Claimed first, so a second process starting at the same moment skips.
    if let Some(dir) = state.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return None;
    }
    if clite_core::io::atomic_write(&state, json!({"last_run": moment}).to_string().as_bytes()).is_err() {
        return None;
    }
    let days = config.get_json("curator.stale_days").and_then(|v| v.as_i64()).unwrap_or(DEFAULT_STALE_DAYS);
    let report = run_curator(paths, config, cwd, days, false, Some(moment));
    if !report.archived.is_empty() {
        tracing::info!("curator archived {} skill(s)", report.archived.len());
    }
    Some(report)
}
