//! The `autonomy.*` settings the loop follows, read once per tick from the config.
//!
//! Safety settings are clamped to fixed bounds (`core/constitution.py`'s `BOUNDS`): no config
//! value can, say, lift the follow-up depth past 5 or turn the step budget off.

use clite_core::Config;

use crate::guard::Limits;

pub const MODES: &[&str] = &["manual", "auto", "full"];

/// `(key, lowest, highest)` of the safety settings, as in the Python build.
pub const BOUNDS: &[(&str, f64, f64)] = &[
    ("autonomy.tripwire_failures", 1.0, 20.0),
    ("autonomy.tripwire_denials", 1.0, 20.0),
    ("autonomy.run_seconds", 60.0, 4.0 * 3600.0),
    ("autonomy.max_steps_per_task", 5.0, 300.0),
    ("autonomy.max_depth", 1.0, 5.0),
    ("autonomy.max_open_tasks", 1.0, 500.0),
    ("autonomy.max_proposals", 1.0, 100.0),
    ("autonomy.max_tasks_from_tool", 1.0, 50.0),
    ("autonomy.max_tasks_per_tick", 0.0, 10.0),
    ("autonomy.max_concurrent", 1.0, 8.0),
];

/// A safety setting within its bounds; a missing value is `default`, an unreadable one the
/// higher bound (as `bounded` does).
pub fn safety_setting(config: &Config, key: &str, default: f64) -> f64 {
    let (_, low, high) =
        BOUNDS.iter().find(|(k, _, _)| *k == key).copied().unwrap_or((key, f64::MIN, f64::MAX));
    let value = match config.get(key) {
        None => default,
        Some(_) => config.get_f64(key).unwrap_or(high),
    };
    value.clamp(low, high).trunc()
}

fn f64_or(config: &Config, key: &str, default: f64) -> f64 {
    config.get_f64(key).filter(|v| *v != 0.0).unwrap_or(default)
}

/// Whether `target` (a `deliver` or `autonomy.escalate_to`) is a chat something can be sent to.
/// `local` keeps things on disk, and `cli` leaves them for `clite-rust tasks`.
pub fn is_chat(target: &str) -> bool {
    !matches!(target.trim(), "" | "local" | "cli")
}

#[derive(Debug, Clone)]
pub struct AutonomySettings {
    pub enabled: bool,
    /// `autonomy.mode` as configured (see [`AutonomySettings::mode`] for the one in force).
    pub configured_mode: String,
    pub terminal_backend: String,
    pub escalate_to: String,
    pub max_tasks_per_tick: usize,
    pub max_concurrent: usize,
    pub max_depth: i64,
    pub max_open_tasks: usize,
    pub max_proposals: usize,
    pub max_steps_per_task: u32,
    pub run_seconds: f64,
    pub lease_seconds: f64,
    pub retry_base: f64,
    pub retry_cap: f64,
    pub approval_timeout_minutes: f64,
    pub escalation_timeout_hours: f64,
    pub inactivity_timeout: f64,
    pub notify_done: bool,
    pub daily_digest: bool,
    pub morning_brief: bool,
    pub proposals: bool,
    pub proposal_expire_days: f64,
    /// `autonomy.auto_approve` when it is a list.
    pub auto_approve: Option<Vec<String>>,
    pub toolsets: Vec<String>,
    pub discover_cron_failures: bool,
    pub discover_inbox: bool,
    pub quiet_hours: String,
    pub timezone: String,
    /// `judging.ladder`: models from cheapest to strongest.
    pub ladder: Vec<String>,
    pub judging_autonomy: bool,
    pub models_easy: String,
    pub models_medium: String,
    pub models_hard: String,
    pub limits: Limits,
    /// `autonomy.assess`: a cheap model assesses a task before its first run.
    pub assess: bool,
    /// `autonomy.critic`: a cheap model judges whether an answer does the task.
    pub critic: bool,
    /// `autonomy.planning`: a task assessed as needing a plan is planned first.
    pub planning: bool,
    /// `autonomy.clarify_below`: an ambiguous task assessed below this confidence asks first.
    pub clarify_below: f64,
    /// `autonomy.lessons`: write a lesson after a run that needed retries, failed or escalated.
    pub lessons: bool,
    /// `memory.vault_enabled`: lessons are kept and shown.
    pub vault_enabled: bool,
    /// `autonomy.skill_drafts.enabled`: offer a skill for work verified several times.
    pub skill_drafts: bool,
    /// `autonomy.skill_drafts.min_runs`.
    pub skill_draft_min_runs: usize,
    /// `autonomy.ideas.*`: overnight ideas.
    pub ideas: IdeaSettings,
}

impl Default for AutonomySettings {
    fn default() -> Self {
        AutonomySettings::from_config(&Config::default())
    }
}

/// `autonomy.ideas.*`.
#[derive(Debug, Clone, PartialEq)]
pub struct IdeaSettings {
    pub enabled: bool,
    /// How many ideas to ask for (3..=15).
    pub candidates: usize,
    /// How many of them enter the tournament.
    pub tournament: usize,
    /// How many become proposals (1..=5).
    pub keep: usize,
    /// Ideas assessed as less likely to work than this are dropped.
    pub min_confidence: f64,
    /// Queue a read-only feasibility check next to each proposal.
    pub pilot: bool,
}

impl AutonomySettings {
    pub fn from_config(config: &Config) -> Self {
        let list = |key: &str| config.get_list(key);
        let auto_approve = config
            .get("autonomy.auto_approve")
            .filter(|v| v.is_sequence())
            .map(|_| list("autonomy.auto_approve"));
        let toolsets = match list("autonomy.toolsets") {
            l if l.is_empty() => vec!["all".to_string()],
            l => l,
        };
        let quiet = config.get_str("initiative.quiet_hours");
        AutonomySettings {
            enabled: config.get_bool("autonomy.enabled", false),
            configured_mode: config.get_str("autonomy.mode").to_ascii_lowercase(),
            terminal_backend: config.get_str("autonomy.terminal_backend"),
            escalate_to: config.get_str("autonomy.escalate_to").trim().to_string(),
            max_tasks_per_tick: safety_setting(config, "autonomy.max_tasks_per_tick", 2.0) as usize,
            max_concurrent: safety_setting(config, "autonomy.max_concurrent", 2.0) as usize,
            max_depth: safety_setting(config, "autonomy.max_depth", 3.0) as i64,
            max_open_tasks: safety_setting(config, "autonomy.max_open_tasks", 50.0) as usize,
            max_proposals: safety_setting(config, "autonomy.max_proposals", 20.0) as usize,
            max_steps_per_task: safety_setting(config, "autonomy.max_steps_per_task", 60.0) as u32,
            run_seconds: safety_setting(config, "autonomy.run_seconds", 1800.0),
            lease_seconds: f64_or(config, "autonomy.lease_seconds", 1800.0),
            retry_base: f64_or(config, "autonomy.retry_base_seconds", 60.0),
            retry_cap: f64_or(config, "autonomy.retry_max_seconds", 3600.0),
            approval_timeout_minutes: f64_or(config, "autonomy.approval_timeout_minutes", 60.0),
            escalation_timeout_hours: config.get_f64("autonomy.escalation_timeout_hours").unwrap_or(12.0),
            inactivity_timeout: config.get_f64("cron.inactivity_timeout_seconds").unwrap_or(600.0),
            notify_done: config.get_bool("autonomy.notify_done", true),
            daily_digest: config.get_bool("autonomy.daily_digest", true),
            morning_brief: config.get_bool("autonomy.morning_brief", true),
            proposals: config.get_bool("autonomy.proposals", true),
            proposal_expire_days: config.get_f64("autonomy.proposal_expire_days").unwrap_or(7.0),
            auto_approve,
            toolsets,
            discover_cron_failures: config.get_bool("autonomy.discover_cron_failures", true),
            discover_inbox: config.get_bool("autonomy.discover_inbox", true),
            quiet_hours: if config.get("initiative.quiet_hours").is_some() {
                quiet
            } else {
                "02:00-07:00".into()
            },
            timezone: config.get_str("initiative.timezone"),
            ladder: list("judging.ladder")
                .into_iter()
                .map(|e| e.trim().to_string())
                .filter(|e| !e.is_empty())
                .collect(),
            judging_autonomy: config.get_bool("judging.autonomy", true),
            models_easy: config.get_str("autonomy.models.easy"),
            models_medium: config.get_str("autonomy.models.medium"),
            models_hard: config.get_str("autonomy.models.hard"),
            limits: Limits::from_config(config),
            assess: config.get_bool("autonomy.assess", true),
            critic: config.get_bool("autonomy.critic", true),
            planning: config.get_bool("autonomy.planning", true),
            clarify_below: config.get_f64("autonomy.clarify_below").unwrap_or(0.4),
            lessons: config.get_bool("autonomy.lessons", true),
            vault_enabled: config.get_bool("memory.vault_enabled", true),
            skill_drafts: config.get_bool("autonomy.skill_drafts.enabled", true),
            skill_draft_min_runs: f64_or(config, "autonomy.skill_drafts.min_runs", 3.0).max(0.0) as usize,
            ideas: IdeaSettings {
                enabled: config.get_bool("autonomy.ideas.enabled", true),
                candidates: f64_or(config, "autonomy.ideas.candidates", 10.0).clamp(3.0, 15.0) as usize,
                tournament: f64_or(config, "autonomy.ideas.tournament", 6.0).max(2.0) as usize,
                keep: f64_or(config, "autonomy.ideas.keep", 2.0).clamp(1.0, 5.0) as usize,
                min_confidence: f64_or(config, "autonomy.ideas.min_confidence", 0.4).max(0.0),
                pilot: config.get_bool("autonomy.ideas.pilot", false),
            },
        }
    }

    /// Whether unattended runs execute in the strict Docker sandbox.
    pub fn sandboxed(&self) -> bool {
        self.terminal_backend == "docker"
    }

    /// The mode in force. `full` (nobody is asked) needs the strict Docker sandbox; without it
    /// the loop runs as `auto`. Fixed in code: no setting lifts this.
    pub fn mode(&self) -> &str {
        match self.configured_mode.as_str() {
            "manual" => "manual",
            "full" if self.sandboxed() => "full",
            _ => "auto",
        }
    }

    /// Where the operator is told things; `None` when that is no chat ([`is_chat`]).
    pub fn operator_target(&self) -> Option<&str> {
        Some(self.escalate_to.as_str()).filter(|target| is_chat(target))
    }

    /// `autonomy.models.<difficulty>` when set.
    pub fn model_for(&self, difficulty: &str) -> Option<String> {
        let model = match difficulty {
            "easy" => &self.models_easy,
            "hard" => &self.models_hard,
            _ => &self.models_medium,
        };
        (!model.is_empty()).then(|| model.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(yaml: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, yaml).unwrap();
        Config::load(&path).unwrap()
    }

    #[test]
    fn safety_settings_are_bounded() {
        let c = config("autonomy:\n  max_depth: 99\n  max_tasks_per_tick: -3\n  run_seconds: lots\n");
        let s = AutonomySettings::from_config(&c);
        assert_eq!((s.max_depth, s.max_tasks_per_tick, s.run_seconds), (5, 0, 14400.0));
        let d = AutonomySettings::default();
        assert_eq!((d.max_depth, d.max_open_tasks, d.max_steps_per_task), (3, 50, 60));
        assert_eq!(d.toolsets, vec!["all"]);
        assert_eq!(d.quiet_hours, "02:00-07:00");
    }

    #[test]
    fn full_mode_needs_the_sandbox() {
        let s = AutonomySettings::from_config(&config("autonomy:\n  mode: full\n"));
        assert_eq!(s.mode(), "auto");
        let s =
            AutonomySettings::from_config(&config("autonomy:\n  mode: full\n  terminal_backend: docker\n"));
        assert_eq!(s.mode(), "full");
        assert_eq!(AutonomySettings::from_config(&config("autonomy:\n  mode: MANUAL\n")).mode(), "manual");
        assert_eq!(AutonomySettings::default().mode(), "auto");
    }
}
