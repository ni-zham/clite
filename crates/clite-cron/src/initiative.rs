//! C-lite opens the conversation: a question about unfinished work.
//!
//! The [`InitiativeLoop`] wakes when something changes, not on a clock: a signal
//! ([`clite_core::signals`]) that a task now needs someone, a file arrived in the inbox, memory
//! learned something, or a session in any process was written to (its journal changed,
//! [`crate::wake`]). A short wait gathers a burst of signals into one look. When the user has
//! been quiet for `initiative.idle_minutes` after talking, it reflects once: the conversation
//! just finished is consolidated into memory right away, so what was left open in it can be
//! asked about. `initiative.check_minutes` (60) remains as a slow fallback.
//!
//! At each wake [`initiative_tick`] gathers the material for a question: tasks that gave up,
//! questions the operator has not answered for hours, proposals waiting for a decision,
//! long-term goals that are blocked or make no progress, facts that a later conversation
//! contradicted, and hits of the user's standing watches ([`crate::watches`]). Each kind
//! weighs something ([`weight`]); together they make the **tension** ([`tension`]), and only
//! above `initiative.tension_threshold` (0.75) is a model asked at all. A side model
//! (`initiative`) then picks at most one topic and writes one short, natural message, or
//! decides that nothing is worth interrupting for.
//!
//! Restraint, all checked before any model is called:
//!
//! * at most `initiative.max_per_day` messages per local day, `initiative.min_gap_hours`
//!   apart, and the gap doubles for every message in a row the user left unanswered;
//! * never in `initiative.quiet_hours` (`"02:00-07:00"`, in `initiative.timezone`);
//! * never while the user is active (a message from them in the last
//!   `initiative.active_grace_minutes`);
//! * a topic is not raised again within a week, or ever after it was raised twice unanswered;
//! * [`InitiativeState::silence`] (`/diam` in the chat, `clite-rust cron initiative --silence 3h`)
//!   holds it back.
//!
//! Topics also come from the memory vault ([`Autonomy::memory`]): open loops, facts relied on
//! that nobody confirmed for long (`initiative.check_stale_facts`), and recent context.
//!
//! What C-lite learned of the user's habits ([`crate::habits`]) shapes the timing: an hour they
//! are rarely around in waits for the next one they usually are (a watch hit does not wait),
//! "active" lasts as long as they usually pause, and a kind of question they usually answer
//! pulls harder than one they leave alone (`initiative.learn_habits`).
//!
//! The gateway's `/diam [duration]` silences it (until `/bicara` when no duration is given), and
//! every message in the operator chat is noted ([`InitiativeState::note_user_message`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clite_core::Paths;
use clite_core::config::Config;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::answers::Autonomy;
use crate::goals::{ACTIVE, GoalStore};
use crate::habits::{HabitStore, Habits};
use crate::reports::{in_quiet_hours, local_time};
use crate::scheduler::{JobRunner, SideModel};
use crate::tasks::{ESCALATED, PROPOSED, Task, clip, num, status, text};

pub const TOPIC_COOLDOWN_SECONDS: f64 = 7.0 * 86400.0;
pub const MAX_UNANSWERED_PER_TOPIC: usize = 2;
/// A reply later than this does not count as an answer.
pub const ANSWER_WINDOW_SECONDS: f64 = 24.0 * 3600.0;
const KEEP: usize = 200;

/// Posts one message into the operator's conversation, with the `ref` its answers are
/// recorded under; `false` when it could not.
#[async_trait]
pub trait Post: Send + Sync {
    async fn post(&self, text: &str, reference: &str) -> bool;
}

/// Posts through the gateway running in this process (`clite_core::messaging`): the message
/// joins the operator chat's conversation, so the user's reply continues from it, and it is
/// linked to its suggestion for reactions and "never again" (port of `runner.post_initiative`).
pub struct GatewayPost;

#[async_trait]
impl Post for GatewayPost {
    async fn post(&self, text: &str, reference: &str) -> bool {
        match clite_core::messaging::active() {
            Some(gateway) => gateway.post_initiative(text, reference).await,
            None => false,
        }
    }
}

/// `initiative.*`.
#[derive(Debug, Clone, PartialEq)]
pub struct InitiativeSettings {
    pub enabled: bool,
    pub quiet_hours: String,
    pub timezone: String,
    pub active_grace_minutes: f64,
    pub max_per_day: usize,
    pub min_gap_hours: f64,
    pub offer_automation: bool,
    pub check_minutes: f64,
    /// `initiative.check_stale_facts`: ask whether facts relied on for long still hold.
    pub check_stale_facts: bool,
    /// `initiative.stale_fact_uses` (3) and `initiative.stale_fact_days` (90).
    pub stale_fact_uses: i64,
    pub stale_fact_days: f64,
    /// `initiative.tension_threshold` (0.75): how much must be waiting before a model is asked.
    pub tension_threshold: f64,
    /// `initiative.idle_minutes` (5; 0 turns it off): quiet time after which the finished
    /// conversation is reflected on.
    pub idle_minutes: f64,
    /// `initiative.wake_seconds` (20): how long to gather a burst of signals before looking.
    pub wake_seconds: f64,
    /// `initiative.learn_habits` (true): time questions by when and to what the user usually
    /// answers ([`crate::habits`]).
    pub learn_habits: bool,
    /// Whether `initiative.active_grace_minutes` was set: a learned pause never overrides it.
    pub active_grace_configured: bool,
    /// Whether `initiative.idle_minutes` was set (likewise).
    pub idle_configured: bool,
}

impl InitiativeSettings {
    pub fn from_config(config: &Config) -> Self {
        let f = |key: &str, default: f64| config.get_f64(key).unwrap_or(default);
        InitiativeSettings {
            enabled: config.get_bool("initiative.enabled", true),
            quiet_hours: if config.get("initiative.quiet_hours").is_some() {
                config.get_str("initiative.quiet_hours")
            } else {
                "02:00-07:00".into()
            },
            timezone: config.get_str("initiative.timezone"),
            active_grace_minutes: f("initiative.active_grace_minutes", 30.0).max(0.0),
            max_per_day: f("initiative.max_per_day", 2.0).max(0.0) as usize,
            min_gap_hours: f("initiative.min_gap_hours", 3.0).max(0.0),
            offer_automation: config.get_bool("initiative.offer_automation", true),
            check_minutes: f("initiative.check_minutes", 60.0),
            check_stale_facts: config.get_bool("initiative.check_stale_facts", true),
            stale_fact_uses: match f("initiative.stale_fact_uses", 3.0) as i64 {
                0 => 3,
                n => n,
            },
            stale_fact_days: Some(f("initiative.stale_fact_days", 90.0))
                .filter(|d| *d != 0.0)
                .unwrap_or(90.0),
            tension_threshold: f("initiative.tension_threshold", 0.75).clamp(0.0, 1.0),
            idle_minutes: f("initiative.idle_minutes", 5.0).max(0.0),
            wake_seconds: f("initiative.wake_seconds", 20.0).clamp(1.0, 600.0),
            learn_habits: config.get_bool("initiative.learn_habits", true),
            active_grace_configured: config.get("initiative.active_grace_minutes").is_some(),
            idle_configured: config.get("initiative.idle_minutes").is_some(),
        }
    }

    /// These settings with what was learned of the user's habits in force: how long they count
    /// as still in the conversation, and how long a quiet spell must last before the finished
    /// conversation is reflected on, follow their usual pause, unless configured.
    pub fn with_habits(&self, habits: &Habits) -> InitiativeSettings {
        let mut settings = self.clone();
        let Some(grace) = habits.active_grace_minutes().filter(|_| self.learn_habits) else {
            return settings;
        };
        if !self.active_grace_configured {
            settings.active_grace_minutes = grace;
        }
        // A user who often pauses ten minutes mid-conversation is not done after five.
        if !self.idle_configured && settings.idle_minutes > 0.0 {
            settings.idle_minutes = grace;
        }
        settings
    }
}

/// One thing worth a question.
#[derive(Debug, Clone, PartialEq)]
pub struct Topic {
    /// Stable, so the same topic is not raised again and again.
    pub key: String,
    /// `task`, `proposal` or `goal`.
    pub kind: String,
    /// What the model is told about it.
    pub text: String,
    pub why_now: String,
    /// What it is about, without the framing: compared with what the user declined.
    pub subject: String,
}

impl Topic {
    pub fn about(&self) -> &str {
        if self.subject.is_empty() { &self.text } else { &self.subject }
    }
}

// ── state ────────────────────────────────────────────────────────────────────────────────

/// What was asked when, whether it was answered, and when the user last spoke
/// (`<autonomy>/initiative.json`).
#[derive(Debug, Clone)]
pub struct InitiativeState {
    pub directory: PathBuf,
}

impl InitiativeState {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        InitiativeState { directory: directory.into() }
    }

    pub fn for_home(paths: &Paths) -> Self {
        InitiativeState::new(crate::cron_dir(paths).join("autonomy"))
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join("initiative.json")
    }

    pub fn read(&self) -> Map<String, Value> {
        let mut data = std::fs::read_to_string(self.path())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if !data.get("asked").is_some_and(Value::is_array) {
            data.insert("asked".into(), json!([]));
        }
        data
    }

    fn change<T>(&self, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
        let _ = std::fs::create_dir_all(&self.directory);
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".initiative.lock")).ok()?;
        let mut data = self.read();
        let out = f(&mut data);
        if let Some(asked) = data.get_mut("asked").and_then(Value::as_array_mut) {
            let skip = asked.len().saturating_sub(KEEP);
            asked.drain(..skip);
        }
        let bytes = serde_json::to_vec_pretty(&data).unwrap_or_default();
        if let Err(e) = clite_core::io::atomic_write(&self.path(), &bytes) {
            tracing::warn!("could not write the initiative state: {e}");
        }
        Some(out)
    }

    pub fn record(&self, topic: &Topic, message: &str, now: f64) {
        self.change(|data| {
            data["asked"]
                .as_array_mut()
                .unwrap()
                .push(json!({"at": now, "topic": topic.key, "kind": topic.kind, "text": clip(message, 600)}));
        });
    }

    /// The user said something in the operator chat: they are active, and the latest open
    /// question (if recent) counts as answered.
    pub fn note_user_message(&self, now: f64) {
        clite_core::signals::emit(clite_core::signals::SignalKind::UserMessage, "operator chat");
        let open = |data: &Map<String, Value>| {
            data["asked"].as_array().and_then(|a| a.last()).is_some_and(|last| {
                last.get("answered_at").is_none_or(Value::is_null)
                    && now - last["at"].as_f64().unwrap_or(0.0) < ANSWER_WINDOW_SECONDS
            })
        };
        let data = self.read();
        if !open(&data) && now - data.get("last_user_at").and_then(Value::as_f64).unwrap_or(0.0) < 60.0 {
            return; // nothing changes but a timestamp a minute old: skip the write
        }
        self.change(|data| {
            data.insert("last_user_at".into(), json!(now));
            if open(data) {
                let last = data["asked"].as_array_mut().unwrap().last_mut().unwrap();
                last["answered_at"] = json!(now);
            }
        });
    }

    /// Start no conversation until `until` (`None`: until [`InitiativeState::resume`]).
    pub fn silence(&self, until: Option<f64>) {
        // JSON has no infinity: "forever" is a date far away.
        let until = until.unwrap_or(f64::from(u32::MAX) * 100.0);
        self.change(|data| {
            data.insert("quiet_until".into(), json!(until));
        });
    }

    /// A question is waiting for an hour the user is usually around in; `true` when this is
    /// news (another hour than the wait already noted), so it is audited once.
    pub fn note_wait(&self, until: f64) -> bool {
        self.change(|data| {
            let held = data.get("waiting_until").and_then(Value::as_f64);
            if held == Some(until) {
                return false;
            }
            data.insert("waiting_until".into(), json!(until));
            true
        })
        .unwrap_or(false)
    }

    pub fn resume(&self) {
        self.change(|data| {
            data.remove("quiet_until");
        });
    }
}

static DURATION: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*(\d+(?:\.\d+)?)\s*(m|h|d|menit|jam|hari)?\s*$").unwrap());

/// Seconds in `"30m"`, `"3h"`, `"2d"`, `"3 jam"` (hours when no unit); `None` when it is not one.
pub fn parse_duration(text: &str) -> Option<f64> {
    let c = DURATION.captures(text)?;
    let value: f64 = c[1].parse().ok()?;
    let factor = match c.get(2).map(|m| m.as_str().to_lowercase()).as_deref() {
        Some("m" | "menit") => 60.0,
        Some("d" | "hari") => 86400.0,
        _ => 3600.0,
    };
    Some(value * factor)
}

// ── when ─────────────────────────────────────────────────────────────────────────────────

/// Why no conversation is started now, or `None` when one may be.
pub fn blocked_reason(now: f64, data: &Map<String, Value>, settings: &InitiativeSettings) -> Option<String> {
    let number = |v: Option<&Value>| v.and_then(Value::as_f64).unwrap_or(0.0);
    if !settings.enabled {
        return Some("initiative.enabled is off".into());
    }
    if number(data.get("quiet_until")) > now {
        return Some("silenced".into());
    }
    if in_quiet_hours(now, &settings.quiet_hours, &settings.timezone) {
        return Some("quiet hours".into());
    }
    if now - number(data.get("last_user_at")) < settings.active_grace_minutes * 60.0 {
        return Some("the user is active".into());
    }
    let asked: Vec<&Value> = data.get("asked").and_then(Value::as_array).into_iter().flatten().collect();
    let day = |at: f64| local_time(at, &settings.timezone).date_naive();
    let today = day(now);
    if asked.iter().filter(|e| day(number(e.get("at"))) == today).count() >= settings.max_per_day {
        return Some("daily limit reached".into());
    }
    if let Some(last) = asked.last() {
        let unanswered =
            asked.iter().rev().take_while(|e| e.get("answered_at").is_none_or(Value::is_null)).count();
        let gap = settings.min_gap_hours * 3600.0 * 2f64.powi(unanswered.saturating_sub(1) as i32);
        if now - number(last.get("at")) < gap.min(48.0 * 3600.0) {
            return Some("too soon after the last message".into());
        }
    }
    None
}

/// When the only thing in the way is that the user is active: the moment that ends, so a wake
/// can be put off until then instead of dropped.
pub fn active_until(now: f64, data: &Map<String, Value>, settings: &InitiativeSettings) -> Option<f64> {
    let last = data.get("last_user_at").and_then(Value::as_f64)?;
    let until = last + settings.active_grace_minutes * 60.0;
    (blocked_reason(now, data, settings).as_deref() == Some("the user is active")).then_some(until)
}

// ── what ─────────────────────────────────────────────────────────────────────────────────

fn age(seconds: f64) -> String {
    let hours = seconds / 3600.0;
    if hours < 48.0 { format!("{hours:.0} hours") } else { format!("{:.0} days", hours / 24.0) }
}

fn escalated_at(task: &Task) -> f64 {
    let at = num(task, "escalated_at");
    if at > 0.0 {
        return at;
    }
    task.get("history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .find(|e| e.get("event").and_then(Value::as_str) == Some("escalated"))
        .and_then(|e| e.get("at").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

/// Escalated tasks (a question, or attempts ran out) waiting 6 h+, proposals waiting 12 h+.
/// Each was already announced once; this is the conversational follow-up.
fn task_topics(home: &Autonomy, now: f64) -> Vec<Topic> {
    let mut topics = Vec::new();
    for task in home.queue.list(None) {
        let id = text(&task, "id");
        let title = clip(&text(&task, "title"), 120);
        match status(&task) {
            ESCALATED => {
                let since = escalated_at(&task);
                if since <= 0.0 || now - since < 6.0 * 3600.0 {
                    continue;
                }
                let what = clip(&text(&task, "escalation"), 300);
                let failed = what.starts_with("failed after") || what.starts_with("Gave up");
                topics.push(Topic {
                    key: format!("task:{id}:{}", if failed { "failed" } else { "question" }),
                    kind: "task".into(),
                    text: if failed {
                        format!("Task {id} '{title}' gave up: {what}")
                    } else {
                        format!("Task {id} '{title}' is waiting for an answer to: {what}")
                    },
                    why_now: format!(
                        "{} for {}",
                        if failed { "stuck" } else { "unanswered" },
                        age(now - since)
                    ),
                    subject: title,
                });
            }
            PROPOSED => {
                let created = task.get("created_at").and_then(Value::as_f64).unwrap_or(now);
                if now - created <= 12.0 * 3600.0 {
                    continue;
                }
                let reason = text(&task, "reason");
                topics.push(Topic {
                    key: format!("task:{id}:proposal"),
                    kind: "proposal".into(),
                    text: format!(
                        "C-lite suggested '{title}' ({}); task id {id}, the user can say 'ya {id}' or 'tidak {id}'",
                        if reason.is_empty() { "suggested" } else { &reason }
                    ),
                    why_now: format!("undecided for {}", age(now - created)),
                    subject: title,
                });
            }
            _ => {}
        }
    }
    topics
}

static BLOCKED: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(blocked|stuck|waiting|terhambat|menunggu|butuh)\b").unwrap());

/// An active goal whose last reviews brought no progress line, or whose latest one says it is
/// blocked: worth asking the user about.
fn watch_topics(home: &Autonomy, now: f64) -> Vec<Topic> {
    crate::watches::WatchStore::for_home(home)
        .recent_hits(now)
        .into_iter()
        .map(|h| Topic {
            key: format!("watch:{}:{}", h.watch_id, h.source),
            kind: "watch".into(),
            text: format!("You asked to be told about \"{}\". New: {}", clip(&h.query, 120), h.passage),
            why_now: format!("matches a standing watch ({:.2})", h.score),
            subject: h.query,
        })
        .collect()
}

fn goal_topics(home: &Autonomy) -> Vec<Topic> {
    let mut topics = Vec::new();
    for goal in GoalStore::new(home.guard.clone()).list(Some(ACTIVE)) {
        let latest = goal.progress.last().map(|p| p.note.clone()).unwrap_or_default();
        let stalled = goal.reviews >= 2 && goal.progress.is_empty();
        let blocked = BLOCKED.is_match(&latest);
        if !(stalled || blocked) {
            continue;
        }
        topics.push(Topic {
            key: format!("goal:{}:{}", goal.id, goal.progress.len()),
            kind: "goal".into(),
            text: format!(
                "Long-term goal '{}': {}",
                goal.title,
                if latest.is_empty() {
                    "reviews have reported no progress".to_string()
                } else {
                    format!("latest review says: {}", clip(&latest, 300))
                }
            ),
            why_now: if blocked {
                "blocked".into()
            } else {
                format!("{} reviews without progress", goal.reviews)
            },
            subject: goal.title.clone(),
        });
    }
    topics
}

/// Open loops, facts relied on that nobody confirmed for long, and what memory learned in
/// the last two weeks.
fn memory_topics(home: &Autonomy, settings: &InitiativeSettings, now: f64) -> Vec<Topic> {
    let Some(memory) = home.memory() else { return Vec::new() };
    let loops = memory.items(&["open_loop"], 20, now);
    let stale = if settings.check_stale_facts {
        memory.stale_facts(settings.stale_fact_uses, settings.stale_fact_days, 3, now)
    } else {
        Vec::new()
    };
    let context: Vec<_> = memory
        .items(&["fact", "episode"], 60, now)
        .into_iter()
        .filter(|i| now - i.changed_at() < 14.0 * 86400.0)
        .take(12)
        .collect();
    let mut topics: Vec<Topic> = loops
        .iter()
        .map(|i| Topic {
            key: format!("loop:{}", i.id),
            kind: "open_loop".into(),
            text: format!("Left open in a conversation: {}", clip(&i.text, 300)),
            why_now: "still open".into(),
            subject: clip(&i.text, 300),
        })
        .collect();
    topics.extend(stale.iter().map(|i| Topic {
        key: format!("stale:{}", i.id),
        kind: "stale_fact".into(),
        text: format!(
            "Something you rely on (used {}x) that nobody confirmed for {}: {}",
            i.use_count,
            age(now - i.changed_at()),
            clip(&i.text, 300)
        ),
        why_now: "may be out of date: ask whether it still holds".into(),
        subject: clip(&i.text, 300),
    }));
    topics.extend(memory.changed_facts(now - 7.0 * 86400.0, 5, now).into_iter().map(|(old, new)| Topic {
        key: format!("changed:{}", old.id),
        kind: "changed_fact".into(),
        text: format!(
            "Memory changed: it used to say \"{}\", a later conversation says \"{}\"",
            clip(&old.text, 200),
            clip(&new.text, 200)
        ),
        why_now: "two conversations disagree: ask which one holds".into(),
        subject: clip(&new.text, 300),
    }));
    topics.extend(context.iter().map(|i| Topic {
        key: format!("memory:{}", i.id),
        kind: "context".into(),
        text: format!("From memory ({}): {}", i.kind, clip(&i.text, 300)),
        why_now: "recent".into(),
        subject: clip(&i.text, 300),
    }));
    topics
}

/// Everything worth a question, minus what was raised recently or ignored twice.
pub fn gather_topics(
    home: &Autonomy,
    settings: &InitiativeSettings,
    now: f64,
    data: &Map<String, Value>,
) -> Vec<Topic> {
    let asked: Vec<&Value> = data.get("asked").and_then(Value::as_array).into_iter().flatten().collect();
    let mut topics = task_topics(home, now);
    topics.extend(goal_topics(home));
    topics.extend(watch_topics(home, now));
    topics.extend(memory_topics(home, settings, now));
    topics
        .into_iter()
        .filter(|topic| {
            let history: Vec<&&Value> =
                asked.iter().filter(|e| e.get("topic").and_then(Value::as_str) == Some(&topic.key)).collect();
            if let Some(last) = history.last()
                && now - last["at"].as_f64().unwrap_or(0.0) < TOPIC_COOLDOWN_SECONDS
            {
                return false;
            }
            let unanswered =
                history.iter().filter(|e| e.get("answered_at").is_none_or(Value::is_null)).count();
            if unanswered >= MAX_UNANSWERED_PER_TOPIC {
                return false;
            }
            // The user said not again, or rarely wants this kind.
            home.feedback.muted(&format!("initiative:{}", topic.kind), topic.about(), now).is_none()
        })
        .collect()
}

/// How much one topic of `kind` presses for a question, 0..1. Recent context only colours a
/// message; it never starts one.
pub fn weight(kind: &str) -> f64 {
    match kind {
        "watch" => 0.85,
        "task" => 0.8,
        "changed_fact" => 0.7,
        "goal" => 0.6,
        "proposal" => 0.5,
        "open_loop" => 0.35,
        "stale_fact" => 0.3,
        _ => 0.0,
    }
}

/// How much is waiting for the user, 0..1: the topics' weights combined so that each adds
/// to the rest without passing 1 (`1 - Π(1 - w)`). One task that gave up is enough; one open
/// loop is not, four are.
pub fn tension(topics: &[Topic]) -> f64 {
    tension_with(topics, &Habits::default())
}

/// [`tension`] with each kind's weight scaled by how often the user answered that kind
/// ([`Habits::kind_factor`]), never past 0.95: a kind they always leave unanswered needs more
/// company before it is worth a question, one they always answer needs less.
pub fn tension_with(topics: &[Topic], habits: &Habits) -> f64 {
    1.0 - topics
        .iter()
        .map(|t| 1.0 - (weight(&t.kind) * habits.kind_factor(&t.kind)).min(0.95))
        .product::<f64>()
}

/// Kinds of topic that do not wait for an hour the user is usually around in.
const URGENT_KINDS: &[&str] = &["watch"];

pub const INITIATIVE_PROMPT: &str = "\
You are C-lite, the user's personal agent. You may start a conversation with them in their \
chat, the way a thoughtful assistant would: one short message, about ONE topic below, that is \
genuinely useful now. Prefer, in order: unfinished work that needs them (failed tasks, \
unanswered questions, undecided proposals, goals that are blocked, things left open), then a \
question that follows from what they are working on, or whether something you rely on still \
holds (a stale_fact: name it and ask; they can confirm or correct it) (a decision they were \
weighing, a date coming up{automation}). If nothing below is worth interrupting them for, do \
not write anything.

Rules: write in the language the user speaks with you (the memory items show it; Indonesian \
if unsure). Be specific: name the thing. Ask one question, at most three sentences, no \
greeting fluff, no lists, no markdown headings. Never invent facts that are not below. Do not \
ask about private matters the items do not mention.

Topics (key | kind | what | why now):
{topics}
{preferences}
Answer with one JSON object only:
{\"ask\": true|false, \"topic\": \"<key from the list>\", \"message\": \"<the message to send>\"}
";

static OBJECT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)\{.*\}").unwrap());

/// The topic and message a side model chose, or `None` when it chose silence.
pub async fn compose(
    topics: &[Topic],
    preferences: &str,
    offer_automation: bool,
    side: &dyn SideModel,
) -> Option<(Topic, String)> {
    let listing: Vec<String> = topics
        .iter()
        .take(30)
        .map(|t| format!("- {} | {} | {} | {}", t.key, t.kind, t.text, t.why_now))
        .collect();
    let automation = if offer_automation {
        ", or something they keep doing by hand that you could automate for them"
    } else {
        ""
    };
    let preferences = if preferences.is_empty() {
        String::new()
    } else {
        format!("\nWhat the user thought of earlier suggestions:\n{preferences}\n")
    };
    let prompt = INITIATIVE_PROMPT
        .replace("{topics}", &listing.join("\n"))
        .replace("{automation}", automation)
        .replace("{preferences}", &preferences);
    let answer = match side.complete("initiative", &prompt, 400, 0.4).await {
        Ok(reply) => reply.text,
        Err(e) => {
            tracing::info!("initiative message could not be composed: {e}");
            return None;
        }
    };
    let data = OBJECT.find(&answer).and_then(|m| serde_json::from_str::<Value>(m.as_str()).ok())?;
    let topic = topics.iter().find(|t| Some(t.key.as_str()) == data.get("topic").and_then(Value::as_str))?;
    let message = data.get("message").and_then(Value::as_str).unwrap_or("").trim();
    if data.get("ask").and_then(Value::as_bool) != Some(true) || message.is_empty() {
        return None;
    }
    Some((topic.clone(), clip(message, 600)))
}

// ── the tick ─────────────────────────────────────────────────────────────────────────────

/// Start a conversation if now is a good moment and something is worth it. Answers what was
/// sent (`{"topic", "kind", "message"}`) or `None`.
pub async fn initiative_tick(
    home: &Autonomy,
    state: &InitiativeState,
    settings: &InitiativeSettings,
    side: Option<&dyn SideModel>,
    post: &dyn Post,
    now: f64,
) -> Option<Value> {
    let data = state.read();
    let habits =
        if settings.learn_habits { HabitStore::new(&state.directory).read() } else { Habits::default() };
    let settings = &settings.with_habits(&habits);
    if let Some(reason) = blocked_reason(now, &data, settings) {
        tracing::debug!("no initiative now: {reason}");
        return None;
    }
    let topics = gather_topics(home, settings, now, &data);
    if topics.is_empty() {
        return None;
    }
    let pressure = tension_with(&topics, &habits);
    if pressure < settings.tension_threshold {
        tracing::debug!("no initiative now: tension {pressure:.2} < {:.2}", settings.tension_threshold);
        return None;
    }
    if !topics.iter().any(|t| URGENT_KINDS.contains(&t.kind.as_str()))
        && let Some(until) = habits.wait_until(now, &settings.timezone)
    {
        tracing::debug!(
            "no initiative now: the user is rarely around at this hour; waiting until {until:.0}"
        );
        if state.note_wait(until) {
            home.guard.audit(
                "initiative_waited",
                now,
                json!({"until": until, "why": "the user is rarely around at this hour",
                       "tension": (pressure * 100.0).round() / 100.0}),
            );
        }
        return None;
    }
    let side = side?;
    let preferences = [home.feedback.preferences_text(8, now), habits.note(now, &settings.timezone)]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let (topic, message) = compose(&topics, &preferences, settings.offer_automation, side).await?;
    let reference = home.feedback.remember(&format!("initiative:{}", topic.kind), topic.about(), None, now);
    if !post.post(&message, &reference).await {
        return None;
    }
    state.record(&topic, &message, now);
    home.guard.audit(
        "initiative_asked",
        now,
        json!({"topic": topic.key, "kind": topic.kind, "message": clip(&message, 300),
               "tension": (pressure * 100.0).round() / 100.0}),
    );
    Some(json!({"topic": topic.key, "kind": topic.kind, "message": message, "tension": pressure}))
}

/// Runs the initiative until stopped: wakes on signals, reflects when the user goes quiet, and
/// looks on a slow clock ([`crate::wake::Plan`]); the config is read again at every wake.
pub struct InitiativeLoop {
    pub paths: Paths,
    pub runner: Arc<dyn JobRunner>,
    pub post: Arc<dyn Post>,
}

impl InitiativeLoop {
    pub async fn run(self, stop: CancellationToken) {
        use crate::wake::{Due, Plan, Why};
        use tokio::sync::broadcast::error::RecvError;
        let mut signals = clite_core::signals::subscribe();
        let state = InitiativeState::for_home(&self.paths);
        let habit_store = HabitStore::new(&state.directory);
        // The settings with the learned habits in force (how long the user counts as active).
        let settings_now = || {
            let config = Config::load(&self.paths.config_file()).unwrap_or_default();
            let settings = InitiativeSettings::from_config(&config);
            (settings.with_habits(&habit_store.read()), config)
        };
        let last_user =
            |s: &InitiativeState| s.read().get("last_user_at").and_then(Value::as_f64).unwrap_or(0.0);
        let mut plan = Plan::new(crate::now(), last_user(&state), &settings_now().0);
        loop {
            let (settings, config) = settings_now();
            let wait = Duration::from_secs_f64((plan.next(&settings) - crate::now()).clamp(0.0, 86_400.0));
            tokio::select! {
                _ = stop.cancelled() => return,
                received = signals.recv() => match received {
                    Ok(signal) => {
                        tracing::debug!("initiative heard {} ({})", signal.kind.as_str(), signal.detail);
                        plan.signal(signal.kind, crate::now(), &settings);
                    }
                    // Missed some: something happened, so look.
                    Err(RecvError::Lagged(_)) => {
                        plan.signal(clite_core::signals::SignalKind::MemoryChanged, crate::now(), &settings)
                    }
                    Err(RecvError::Closed) => return,
                },
                _ = tokio::time::sleep(wait) => {
                    let now = crate::now();
                    match plan.take(now, &settings) {
                        Some(Due::Reflect) => {
                            if let Some(done) = crate::wake::reflect(&self.paths, &config, settings.idle_minutes * 60.0).await {
                                tracing::info!("initiative reflected on the quiet conversation: {done}");
                            }
                        }
                        Some(Due::Look(why)) => {
                            let home = Autonomy::for_home(&self.paths, &config);
                            crate::watches::WatchStore::for_home(&home).scan(&home, now);
                            if crate::spending::lean(&home, now) {
                                continue; // the budget is for the work, not for small talk
                            }
                            let habits = if settings.learn_habits {
                                habit_store.refresh(&self.paths.state_db(), &state.read(), now, &settings.timezone, false)
                            } else {
                                Habits::default()
                            };
                            let settings = settings.with_habits(&habits);
                            let side = self.runner.side_model();
                            let asked =
                                initiative_tick(&home, &state, &settings, side.as_deref(), self.post.as_ref(), now)
                                    .await;
                            if asked.is_none() {
                                if why != Why::Clock
                                    && let Some(until) = active_until(now, &state.read(), &settings)
                                {
                                    plan.defer(until + 1.0);
                                } else if let Some(until) = habits.wait_until(now, &settings.timezone) {
                                    // An hour the user is rarely around in: look again when they
                                    // usually are.
                                    plan.defer(until);
                                }
                            }
                        }
                        None => {}
                    }
                }
            }
        }
    }

    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }
}

/// The state directory of a home's initiative (for the CLI).
pub fn directory(paths: &Paths) -> PathBuf {
    InitiativeState::for_home(paths).directory
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::guard::Limits;
    use crate::tasks::NewTask;
    use crate::testing::Scripted;

    /// 2026-11-25 10:00 UTC, a Wednesday.
    const NOW: f64 = 1_795_600_800.0;
    const HOUR: f64 = 3600.0;

    struct World {
        _dir: tempfile::TempDir,
        home: Autonomy,
        state: InitiativeState,
        settings: InitiativeSettings,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(dir.path().join("autonomy"), Limits::default());
        let state = InitiativeState::new(dir.path().join("autonomy"));
        let settings =
            InitiativeSettings::from_config(&Config::from_yaml("initiative:\n  timezone: UTC\n").unwrap());
        World { _dir: dir, home, state, settings }
    }

    fn stuck_task(w: &World, hours_ago: f64, title: &str) -> String {
        let q = &w.home.queue;
        let task = q.add(NewTask::new(title), NOW - (hours_ago + 1.0) * HOUR).unwrap().unwrap();
        let id = text(&task, "id");
        let claimed = q.claim("w", 1800.0, NOW - (hours_ago + 1.0) * HOUR).unwrap().unwrap();
        assert_eq!(text(&claimed, "id"), id);
        q.escalate(&id, "w", "Which token?", "", "", NOW - hours_ago * HOUR).unwrap();
        assert_eq!(status(&q.get(&id).unwrap()), ESCALATED);
        id
    }

    fn choose(topic: &str) -> Scripted {
        Scripted::new(&[&json!({"ask": true, "topic": topic,
            "message": "Deploy ke staging kemarin berhenti. Mau dilanjutkan?"})
        .to_string()])
    }

    #[derive(Default)]
    struct Posted {
        texts: Mutex<Vec<String>>,
        refuse: bool,
    }

    #[async_trait]
    impl Post for Posted {
        async fn post(&self, text: &str, _: &str) -> bool {
            if self.refuse {
                return false;
            }
            self.texts.lock().unwrap().push(text.to_string());
            true
        }
    }

    fn data(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn quiet_hours_are_local_and_wrap_correctly() {
        let at = |hour: f64| NOW + (hour - 10.0) * HOUR + 1800.0;
        let mut s = world().settings;
        let none = Map::new();
        assert_eq!(blocked_reason(at(3.0), &none, &s).as_deref(), Some("quiet hours"));
        assert_eq!(blocked_reason(at(6.0), &none, &s).as_deref(), Some("quiet hours"));
        assert_eq!(blocked_reason(at(7.0), &none, &s), None);
        assert_eq!(blocked_reason(at(1.0), &none, &s), None);
        s.timezone = "Asia/Jakarta".into(); // UTC+7
        assert_eq!(blocked_reason(at(20.0), &none, &s).as_deref(), Some("quiet hours")); // 03:30 there
    }

    #[test]
    fn limits_per_day_gap_activity_and_silence() {
        let s = world().settings;
        let why = |d: Value, at: f64| blocked_reason(at, &data(d), &s);
        assert_eq!(why(json!({"last_user_at": NOW - 600.0}), NOW).as_deref(), Some("the user is active"));
        assert_eq!(why(json!({"quiet_until": NOW + 60.0}), NOW).as_deref(), Some("silenced"));
        let two = json!({"asked": [{"at": NOW - 5.0 * HOUR, "answered_at": NOW - 4.0 * HOUR},
                                   {"at": NOW - 4.0 * HOUR, "answered_at": NOW}]});
        assert_eq!(why(two, NOW).as_deref(), Some("daily limit reached"));
        let soon = Some("too soon after the last message");
        assert_eq!(why(json!({"asked": [{"at": NOW - 2.0 * HOUR}]}), NOW).as_deref(), soon);
        assert_eq!(why(json!({"asked": [{"at": NOW - 4.0 * HOUR}]}), NOW), None);
        // Two unanswered in a row (22:00, then 07:30 the next day): the 3 h gap doubles to 6 h.
        let ignored = json!({"asked": [{"at": NOW - 36.0 * HOUR}, {"at": NOW - 26.5 * HOUR}]});
        assert_eq!(why(ignored.clone(), NOW - 22.0 * HOUR).as_deref(), soon);
        assert_eq!(why(ignored, NOW - 20.0 * HOUR), None);
    }

    #[test]
    fn topics_come_from_stuck_work_proposals_and_blocked_goals() {
        let w = world();
        let stuck = stuck_task(&w, 7.0, "Deploy staging");
        let fresh = stuck_task(&w, 1.0, "Too new to nag about");
        let goals = GoalStore::new(w.home.guard.clone());
        let goal = goals.add("Ship the shop app", "", 24.0, "test", NOW - 86400.0).unwrap();
        goals.report_review(&goal.id, "PROGRESS: blocked, waiting for the payment provider", NOW - HOUR);
        let keys: Vec<String> =
            gather_topics(&w.home, &w.settings, NOW, &Map::new()).into_iter().map(|t| t.key).collect();
        assert!(keys.contains(&format!("task:{stuck}:question")));
        assert!(keys.iter().any(|k| k.starts_with(&format!("goal:{}", goal.id))));
        assert!(!keys.iter().any(|k| k.contains(&fresh)));
    }

    #[test]
    fn a_topic_rests_for_a_week_and_is_dropped_after_two_unanswered() {
        let w = world();
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        let has = |d: Value| gather_topics(&w.home, &w.settings, NOW, &data(d)).iter().any(|t| t.key == key);
        assert!(!has(json!({"asked": [{"at": NOW - 86400.0, "topic": key}]})));
        let twice = json!({"asked": [{"at": NOW - 20.0 * 86400.0, "topic": key},
                                     {"at": NOW - 10.0 * 86400.0, "topic": key}]});
        assert!(!has(twice));
        let answered = json!({"asked": [{"at": NOW - 10.0 * 86400.0, "topic": key, "answered_at": NOW - 9.0 * 86400.0}]});
        assert!(has(answered));
    }

    #[tokio::test]
    async fn a_tick_posts_one_message_records_it_and_audits_it() {
        let w = world();
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        let posted = Posted::default();
        let side = choose(&key);
        let sent = initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW).await.unwrap();
        assert_eq!(sent["kind"], "task");
        assert_eq!(*posted.texts.lock().unwrap(), [sent["message"].as_str().unwrap()]);
        assert_eq!(w.state.read()["asked"][0]["topic"], json!(key));
        let audit = std::fs::read_to_string(w.home.guard.audit_path()).unwrap();
        assert!(audit.contains("initiative_asked"));
        // The gap now holds the next one back.
        let side = choose(&key);
        assert!(
            initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW + HOUR).await.is_none()
        );
    }

    #[tokio::test]
    async fn silence_or_a_made_up_topic_sends_nothing() {
        for answer in [
            json!({"ask": false, "topic": "", "message": ""}).to_string(),
            json!({"ask": true, "topic": "made-up-topic", "message": "Hi"}).to_string(),
            "not json at all".to_string(),
        ] {
            let w = world();
            stuck_task(&w, 7.0, "Deploy staging");
            let posted = Posted::default();
            let side = Scripted::new(&[&answer]);
            assert!(
                initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW).await.is_none()
            );
            assert!(posted.texts.lock().unwrap().is_empty());
            assert_eq!(w.state.read()["asked"], json!([]));
        }
    }

    #[tokio::test]
    async fn nothing_to_talk_about_calls_no_model() {
        let w = world();
        let side = Scripted::new(&[]);
        assert!(
            initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &Posted::default(), NOW)
                .await
                .is_none()
        );
        assert!(side.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_reply_marks_the_question_answered_and_resets_the_backoff() {
        let w = world();
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        initiative_tick(&w.home, &w.state, &w.settings, Some(&choose(&key)), &Posted::default(), NOW).await;
        w.state.note_user_message(NOW + 600.0);
        let state = w.state.read();
        assert_eq!(state["asked"][0]["answered_at"], json!(NOW + 600.0));
        assert_eq!(state["last_user_at"], json!(NOW + 600.0));
    }

    #[tokio::test]
    async fn not_delivered_is_not_recorded() {
        let w = world();
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        let refused = Posted { refuse: true, ..Default::default() };
        assert!(
            initiative_tick(&w.home, &w.state, &w.settings, Some(&choose(&key)), &refused, NOW)
                .await
                .is_none()
        );
        assert_eq!(w.state.read()["asked"], json!([]));
    }

    #[test]
    fn silence_holds_until_resumed() {
        let w = world();
        w.state.silence(None);
        assert_eq!(blocked_reason(NOW, &w.state.read(), &w.settings).as_deref(), Some("silenced"));
        w.state.resume();
        assert_eq!(blocked_reason(NOW, &w.state.read(), &w.settings), None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30m"), Some(1800.0));
        assert_eq!(parse_duration("3h"), Some(3.0 * HOUR));
        assert_eq!(parse_duration("3 jam"), Some(3.0 * HOUR));
        assert_eq!(parse_duration("2d"), Some(2.0 * 86400.0));
        assert_eq!(parse_duration("3"), Some(3.0 * HOUR));
        assert_eq!(parse_duration("soon"), None);
    }

    #[test]
    fn memory_gives_open_loops_stale_facts_and_recent_context() {
        let w = world();
        let memory = crate::testing::FakeMemory::default();
        let open = memory.push("open_loop", "Send the signed lease back", 0.7, NOW - 86400.0);
        let stale = memory.push("fact", "The router admin is on port 8291", 0.7, NOW - 200.0 * 86400.0);
        memory.items.lock().unwrap()[1].use_count = 5;
        let fresh = memory.push("episode", "They compared two laptops yesterday", 0.7, NOW - 86400.0);
        let home = w.home.clone().with_memory(Some(std::sync::Arc::new(memory)));
        let topics = gather_topics(&home, &w.settings, NOW, &Map::new());
        let find = |key: String| topics.iter().find(|t| t.key == key).cloned().unwrap();
        assert_eq!(
            find(format!("loop:{open}")).text,
            "Left open in a conversation: Send the signed lease back"
        );
        let old = find(format!("stale:{stale}"));
        assert_eq!(old.kind, "stale_fact");
        assert!(old.text.starts_with("Something you rely on (used 5x) that nobody confirmed for 200 days"));
        assert_eq!(find(format!("memory:{fresh}")).kind, "context");
        let quiet = InitiativeSettings { check_stale_facts: false, ..w.settings.clone() };
        assert!(!gather_topics(&home, &quiet, NOW, &Map::new()).iter().any(|t| t.kind == "stale_fact"));
    }

    fn topic(kind: &str) -> Topic {
        Topic {
            key: kind.into(),
            kind: kind.into(),
            text: String::new(),
            why_now: String::new(),
            subject: String::new(),
        }
    }

    #[test]
    fn tension_adds_up_without_passing_one() {
        assert_eq!(tension(&[]), 0.0);
        assert!(tension(&[topic("task")]) >= 0.75, "a task that gave up is enough");
        assert!(tension(&[topic("open_loop")]) < 0.75, "one open loop is not");
        assert!(tension(&vec![topic("open_loop"); 4]) >= 0.75, "four are");
        assert_eq!(tension(&vec![topic("context"); 10]), 0.0, "context never starts a conversation");
        assert!(tension(&vec![topic("watch"); 20]) <= 1.0);
    }

    #[tokio::test]
    async fn below_the_threshold_no_model_is_asked() {
        let w = world();
        let memory = crate::testing::FakeMemory::default();
        memory.push("open_loop", "Send the signed lease back", 0.7, NOW - 86400.0);
        let home = w.home.clone().with_memory(Some(std::sync::Arc::new(memory)));
        let side = Scripted::new(&[]);
        assert!(
            initiative_tick(&home, &w.state, &w.settings, Some(&side), &Posted::default(), NOW)
                .await
                .is_none()
        );
        assert!(side.prompts.lock().unwrap().is_empty());
        let eager = InitiativeSettings { tension_threshold: 0.3, ..w.settings.clone() };
        let side = choose("loop:1");
        let sent =
            initiative_tick(&home, &w.state, &eager, Some(&side), &Posted::default(), NOW).await.unwrap();
        assert!(sent["tension"].as_f64().unwrap() >= 0.3);
    }

    #[test]
    fn a_contradicted_fact_and_a_watch_hit_are_topics() {
        let w = world();
        let memory = crate::testing::FakeMemory::default();
        let old = memory.push("fact", "The warehouse is in Cikarang", 0.9, NOW - 10.0 * 86400.0);
        memory.push("fact", "The warehouse moved to Karawang", 0.7, NOW - 3600.0);
        let items = memory.items.lock().unwrap().clone();
        memory.changed.lock().unwrap().push((items[0].clone(), items[1].clone()));
        let home = w.home.clone().with_memory(Some(std::sync::Arc::new(memory)));
        let watches = crate::watches::WatchStore::for_home(&home);
        watches.add("harga resin PLA", None, NOW - 100.0).unwrap();
        watches.scan(&home, NOW - 90.0);
        let mut t = NewTask::new("Email pemasok");
        t.prompt = "Pemasok: harga resin PLA naik 15 persen mulai Januari.".into();
        home.queue.add(t, NOW - 80.0).unwrap();
        assert_eq!(watches.scan(&home, NOW - 70.0).len(), 1);
        let topics = gather_topics(&home, &w.settings, NOW, &Map::new());
        let changed = topics.iter().find(|t| t.key == format!("changed:{old}")).unwrap();
        assert_eq!(changed.kind, "changed_fact");
        assert!(changed.text.contains("Cikarang") && changed.text.contains("Karawang"));
        let hit = topics.iter().find(|t| t.kind == "watch").unwrap();
        assert!(hit.text.contains("resin"), "{}", hit.text);
        assert!(tension(&topics) >= w.settings.tension_threshold);
    }

    #[test]
    fn a_look_while_the_user_is_active_is_put_off_until_it_ends() {
        let w = world();
        let data = data(json!({"asked": [], "last_user_at": NOW - 600.0}));
        assert_eq!(active_until(NOW, &data, &w.settings), Some(NOW - 600.0 + 1800.0));
        let idle = data_with_last(NOW - 7200.0);
        assert_eq!(active_until(NOW, &idle, &w.settings), None);
    }

    fn data_with_last(at: f64) -> Map<String, Value> {
        data(json!({"asked": [], "last_user_at": at}))
    }

    fn learned_habits(w: &World) {
        let today = NOW - 10.0 * HOUR;
        let mut times = Vec::new();
        for day in 1..=30 {
            for n in 0..3 {
                times.push(today - f64::from(day) * 86400.0 + 20.0 * HOUR + f64::from(n) * 240.0);
            }
        }
        let habits = Habits::learn(&times, &Map::new(), NOW, "UTC");
        assert!(habits.ready());
        let store = HabitStore::new(&w.state.directory);
        std::fs::create_dir_all(&store.directory).unwrap();
        std::fs::write(store.path(), serde_json::to_vec(&habits).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn an_hour_the_user_is_rarely_around_in_waits_for_a_usual_one() {
        let w = world();
        learned_habits(&w); // writes only around 20:00; NOW is 10:00
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        let posted = Posted::default();
        let side = choose(&key);
        assert!(initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW).await.is_none());
        assert!(side.prompts.lock().unwrap().is_empty(), "no model was asked");
        assert_eq!(w.state.read()["waiting_until"], json!(NOW + 10.0 * HOUR));
        let audit = || std::fs::read_to_string(w.home.guard.audit_path()).unwrap_or_default();
        assert_eq!(audit().matches("initiative_waited").count(), 1);
        // A second look in the same hour waits for the same evening: audited once.
        let side = choose(&key);
        assert!(
            initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW + 600.0)
                .await
                .is_none()
        );
        assert_eq!(audit().matches("initiative_waited").count(), 1);
        // At 20:30 it asks, and the model hears how the user answers.
        let side = choose(&key);
        let sent =
            initiative_tick(&w.home, &w.state, &w.settings, Some(&side), &posted, NOW + 10.5 * HOUR).await;
        assert!(sent.is_some());
        assert!(side.prompts.lock().unwrap()[0].1.contains("usually around at 20-21"));
        // Learning switched off: 10:00 is fine again.
        let w = world();
        learned_habits(&w);
        let key = format!("task:{}:question", stuck_task(&w, 7.0, "Deploy staging"));
        let off = InitiativeSettings { learn_habits: false, ..w.settings.clone() };
        let side = choose(&key);
        assert!(initiative_tick(&w.home, &w.state, &off, Some(&side), &posted, NOW).await.is_some());
    }

    #[test]
    fn the_learned_pause_sets_how_long_the_user_counts_as_active() {
        let w = world();
        learned_habits(&w); // pauses of four minutes: active for six
        let habits = HabitStore::new(&w.state.directory).read();
        let learned = w.settings.with_habits(&habits);
        assert_eq!(learned.active_grace_minutes, 6.0);
        assert_eq!(learned.idle_minutes, 6.0, "reflection waits for the usual pause too");
        let last = data_with_last(NOW - 10.0 * 60.0);
        assert_eq!(blocked_reason(NOW, &last, &w.settings).as_deref(), Some("the user is active"));
        assert_ne!(blocked_reason(NOW, &last, &learned).as_deref(), Some("the user is active"));
        // A configured grace stays.
        let config = Config::from_yaml("initiative:\n  active_grace_minutes: 30\n").unwrap();
        let fixed = InitiativeSettings::from_config(&config).with_habits(&habits);
        assert_eq!(fixed.active_grace_minutes, 30.0);
        assert_eq!(fixed.idle_minutes, 6.0);
        let off = Config::from_yaml("initiative:\n  idle_minutes: 0\n").unwrap();
        assert_eq!(InitiativeSettings::from_config(&off).with_habits(&habits).idle_minutes, 0.0);
    }

    #[test]
    fn kinds_the_user_ignores_need_more_company() {
        let mut asked = Vec::new();
        for n in 0..3 {
            asked.push(json!({"at": NOW - f64::from(n + 2) * 86400.0, "kind": "goal"}));
        }
        let habits = Habits::learn(&[], &data(json!({"asked": asked})), NOW, "UTC");
        let goal = Topic {
            key: "goal:g".into(),
            kind: "goal".into(),
            text: String::new(),
            why_now: String::new(),
            subject: String::new(),
        };
        assert!((tension(std::slice::from_ref(&goal)) - 0.6).abs() < 1e-9);
        assert!((tension_with(&[goal], &habits) - 0.3).abs() < 1e-9);
    }
}
