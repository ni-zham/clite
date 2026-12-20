//! What C-lite learned about when and to what the user answers, for timing the initiative.
//!
//! The initiative used to wait the same way for everyone: a fixed quiet spell after the last
//! message (`initiative.active_grace_minutes`), and the same pull for every kind of topic. The
//! [`Habits`] are learned instead, from two records the home already keeps:
//!
//! * **when the user writes**: every user message of the last [`WINDOW_DAYS`] days in a
//!   conversation (the session database; runs clite started itself do not count), as a share
//!   per local hour, weekdays and weekends apart, newer weeks weighing more
//!   (half-life [`HALF_LIFE_DAYS`]). From the same times: how long they usually pause in the
//!   middle of a conversation.
//! * **what they answer**: the initiative's own questions (`initiative.json`): per kind of topic,
//!   how many were answered within a day and how fast.
//!
//! What the initiative does with them ([`crate::initiative`]), once there is enough to go on
//! ([`Habits::ready`]: [`MIN_MESSAGES`] messages over [`MIN_DAYS`] days):
//!
//! * an hour the user is rarely around in is not a good moment: a question waits for the next
//!   hour they usually are, within [`LOOKAHEAD_HOURS`] ([`Habits::wait_until`]); a watch hit
//!   does not wait;
//! * "still in the conversation" lasts as long as they usually pause, not a fixed 30 minutes
//!   ([`Habits::active_grace_minutes`]), unless `initiative.active_grace_minutes` is set;
//! * a kind of topic they usually answer pulls harder, one they leave unanswered less
//!   ([`Habits::kind_factor`]);
//! * the model writing the question is told how they answer ([`Habits::note`]).
//!
//! The model is kept in `<autonomy>/habits.json` and learned again at most every
//! [`REFRESH_SECONDS`]. `initiative.learn_habits: false` turns all of it off.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Timelike, Weekday};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::reports::local_time;

pub const WINDOW_DAYS: f64 = 60.0;
pub const HALF_LIFE_DAYS: f64 = 21.0;
pub const MIN_MESSAGES: usize = 40;
pub const MIN_DAYS: f64 = 7.0;
pub const REFRESH_SECONDS: f64 = 6.0 * 3600.0;
/// An hour with less than this share of an even spread counts as one the user is rarely around.
pub const RARE_HOUR: f64 = 0.25;
/// How far ahead a question may wait for a usual hour.
pub const LOOKAHEAD_HOURS: u32 = 12;
/// Two messages further apart than this are two conversations, not a pause in one.
pub const CONVERSATION_GAP_MINUTES: f64 = 60.0;
/// Questions of one kind needed before their answers change its pull.
pub const MIN_ASKED_PER_KIND: usize = 3;
const MAX_MESSAGES: usize = 20_000;
pub const FILE: &str = "habits.json";

/// How the user answers one kind of initiative topic.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KindHabit {
    pub asked: usize,
    pub answered: usize,
    /// The middle reply delay, minutes (answered questions only).
    pub reply_minutes: Option<f64>,
}

impl KindHabit {
    pub fn rate(&self) -> f64 {
        if self.asked == 0 { 0.0 } else { self.answered as f64 / self.asked as f64 }
    }
}

/// The learned model (see the module docs).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Habits {
    pub updated_at: f64,
    /// User messages it was learned from, and the days between the first and the last.
    pub messages: usize,
    pub days: f64,
    /// Share of (recency-weighted) activity per local hour, each array summing to 1 (or all 0).
    pub weekday_hours: Vec<f64>,
    pub weekend_hours: Vec<f64>,
    /// How long the user usually pauses inside a conversation (80th percentile), minutes.
    pub pause_minutes: Option<f64>,
    pub kinds: BTreeMap<String, KindHabit>,
}

fn weekend(day: Weekday) -> bool {
    matches!(day, Weekday::Sat | Weekday::Sun)
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    Some(sorted[index.min(sorted.len() - 1)])
}

fn normalized(mut hours: Vec<f64>) -> Vec<f64> {
    let total: f64 = hours.iter().sum();
    if total > 0.0 {
        hours.iter_mut().for_each(|h| *h /= total);
    }
    hours
}

impl Habits {
    /// Learn from the times the user wrote (any order) and the initiative's record of what it
    /// asked, as of `now`, in `timezone` ("" = the system's).
    pub fn learn(times: &[f64], initiative: &Map<String, Value>, now: f64, timezone: &str) -> Habits {
        // A second of slack: clocks that round differently must not drop the latest message.
        let mut times: Vec<f64> = times
            .iter()
            .copied()
            .filter(|t| *t > 0.0 && *t <= now + 1.0 && now - t <= WINDOW_DAYS * 86400.0)
            .collect();
        times.sort_by(f64::total_cmp);
        let mut weekday = vec![0.0; 24];
        let mut weekend_hours = vec![0.0; 24];
        for t in &times {
            let local = local_time(*t, timezone);
            let weight = 0.5f64.powf((now - t) / 86400.0 / HALF_LIFE_DAYS);
            let hours = if weekend(local.weekday()) { &mut weekend_hours } else { &mut weekday };
            hours[local.hour() as usize] += weight;
        }
        let mut pauses: Vec<f64> = times
            .windows(2)
            .map(|w| (w[1] - w[0]) / 60.0)
            .filter(|m| *m >= 0.5 && *m <= CONVERSATION_GAP_MINUTES)
            .collect();
        pauses.sort_by(f64::total_cmp);
        let mut kinds: BTreeMap<String, KindHabit> = BTreeMap::new();
        let mut delays: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for entry in initiative.get("asked").and_then(Value::as_array).into_iter().flatten() {
            let at = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
            // A question still inside its answer window says nothing yet.
            let answered = entry.get("answered_at").and_then(Value::as_f64);
            if kind.is_empty() || (answered.is_none() && now - at < crate::initiative::ANSWER_WINDOW_SECONDS)
            {
                continue;
            }
            let habit = kinds.entry(kind.clone()).or_default();
            habit.asked += 1;
            if let Some(answered_at) = answered {
                habit.answered += 1;
                delays.entry(kind).or_default().push(((answered_at - at) / 60.0).max(0.0));
            }
        }
        for (kind, mut list) in delays {
            list.sort_by(f64::total_cmp);
            if let Some(habit) = kinds.get_mut(&kind) {
                habit.reply_minutes = percentile(&list, 0.5).map(|m| m.round());
            }
        }
        Habits {
            updated_at: now,
            messages: times.len(),
            days: match (times.first(), times.last()) {
                (Some(a), Some(b)) => ((b - a) / 86400.0 * 10.0).round() / 10.0,
                _ => 0.0,
            },
            weekday_hours: normalized(weekday),
            weekend_hours: normalized(weekend_hours),
            pause_minutes: percentile(&pauses, 0.8).map(|m| (m * 10.0).round() / 10.0),
            kinds,
        }
    }

    /// Whether there is enough to go on for timing (the answers per kind count on their own).
    pub fn ready(&self) -> bool {
        self.messages >= MIN_MESSAGES && self.days >= MIN_DAYS
    }

    fn hours_for(&self, weekend_day: bool) -> &[f64] {
        let (own, other) = if weekend_day {
            (&self.weekend_hours, &self.weekday_hours)
        } else {
            (&self.weekday_hours, &self.weekend_hours)
        };
        // Too few weekend messages to say anything: the weekdays are the better guess.
        if own.iter().sum::<f64>() > 0.0 { own } else { other }
    }

    /// The share of activity in the local hour of `at` (0..1; an even spread is 1/24).
    pub fn share_at(&self, at: f64, timezone: &str) -> f64 {
        let local = local_time(at, timezone);
        self.hours_for(weekend(local.weekday())).get(local.hour() as usize).copied().unwrap_or(0.0)
    }

    /// Whether `at` falls in an hour the user is rarely around in.
    pub fn rare_hour(&self, at: f64, timezone: &str) -> bool {
        self.ready() && self.share_at(at, timezone) < RARE_HOUR / 24.0
    }

    /// When a question asked at `now` would better wait for: the start of the next hour the
    /// user is usually around in, within [`LOOKAHEAD_HOURS`]. `None` when now is fine, or when
    /// no usual hour comes soon enough (waiting would only put it off).
    pub fn wait_until(&self, now: f64, timezone: &str) -> Option<f64> {
        if !self.rare_hour(now, timezone) {
            return None;
        }
        let local = local_time(now, timezone);
        let hour_start = now - f64::from(local.minute() * 60 + local.second());
        (1..=LOOKAHEAD_HOURS)
            .map(|h| hour_start + f64::from(h) * 3600.0)
            .find(|at| self.share_at(*at + 60.0, timezone) >= 1.0 / 24.0)
    }

    /// How long after their last message the user counts as still in the conversation:
    /// one and a half of their usual pause, between 5 and 90 minutes.
    pub fn active_grace_minutes(&self) -> Option<f64> {
        if !self.ready() {
            return None;
        }
        self.pause_minutes.map(|m| (m * 1.5).clamp(5.0, 90.0).round())
    }

    /// How much more (or less) a kind of topic pulls, from how often its questions were
    /// answered: 0.5 when none were, 1.5 when all were, 1 until [`MIN_ASKED_PER_KIND`].
    pub fn kind_factor(&self, kind: &str) -> f64 {
        match self.kinds.get(kind) {
            Some(h) if h.asked >= MIN_ASKED_PER_KIND => 0.5 + h.rate(),
            _ => 1.0,
        }
    }

    /// A few lines for the model that writes the question; empty when nothing is known.
    pub fn note(&self, now: f64, timezone: &str) -> String {
        let mut lines = Vec::new();
        for (kind, h) in &self.kinds {
            if h.asked < MIN_ASKED_PER_KIND {
                continue;
            }
            let speed = match h.reply_minutes {
                Some(m) if h.answered > 0 => format!(", usually within {}", minutes_text(m)),
                _ => String::new(),
            };
            lines.push(format!("- {kind}: answered {} of {}{speed}", h.answered, h.asked));
        }
        if self.ready() {
            let usual = self.usual_hours(now, timezone);
            if !usual.is_empty() {
                lines.push(format!("- usually around at {}", usual));
            }
        }
        if lines.is_empty() {
            return String::new();
        }
        format!("How the user answered earlier questions, by kind:\n{}", lines.join("\n"))
    }

    /// The hours holding most of today's kind of day's activity, as `08-10, 19-22`.
    pub fn usual_hours(&self, now: f64, timezone: &str) -> String {
        let hours = self.hours_for(weekend(local_time(now, timezone).weekday()));
        let busy: Vec<usize> = (0..24).filter(|h| hours.get(*h).is_some_and(|s| *s >= 1.5 / 24.0)).collect();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for h in busy {
            match spans.last_mut() {
                Some((_, end)) if *end + 1 == h => *end = h,
                _ => spans.push((h, h)),
            }
        }
        spans.iter().map(|(a, b)| format!("{a:02}-{:02}", b + 1)).collect::<Vec<_>>().join(", ")
    }

    /// What `cron initiative` prints.
    pub fn summary(&self, now: f64, timezone: &str) -> Vec<String> {
        let mut lines = vec![format!(
            "Habits from {} message(s) over {} day(s){}",
            self.messages,
            self.days,
            if self.ready() { "" } else { " (not enough yet to time questions)" }
        )];
        if self.ready() {
            lines.push(format!("  usually around: {}", self.usual_hours(now, timezone)));
            if let Some(grace) = self.active_grace_minutes() {
                lines.push(format!("  still in a conversation for {grace:.0} min after their last message"));
            }
        }
        for (kind, h) in &self.kinds {
            lines.push(format!(
                "  {kind}: {} of {} answered{}",
                h.answered,
                h.asked,
                h.reply_minutes.map(|m| format!(", middle reply {}", minutes_text(m))).unwrap_or_default()
            ));
        }
        lines
    }
}

fn minutes_text(minutes: f64) -> String {
    if minutes < 90.0 { format!("{minutes:.0} min") } else { format!("{:.0} h", minutes / 60.0) }
}

/// Where a home keeps its habits: `<autonomy>/habits.json`.
#[derive(Debug, Clone)]
pub struct HabitStore {
    pub directory: PathBuf,
}

impl HabitStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        HabitStore { directory: directory.into() }
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join(FILE)
    }

    /// The model last learned; empty when there is none.
    pub fn read(&self) -> Habits {
        std::fs::read_to_string(self.path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Learn again from `state_db` and the initiative record when the model is older than
    /// [`REFRESH_SECONDS`] (or `force`); answers the model in force.
    pub fn refresh(
        &self,
        state_db: &Path,
        initiative: &Map<String, Value>,
        now: f64,
        timezone: &str,
        force: bool,
    ) -> Habits {
        let held = self.read();
        if !force && held.updated_at > 0.0 && now - held.updated_at < REFRESH_SECONDS {
            return held;
        }
        let times = if state_db.is_file() {
            clite_state::SessionDb::open(state_db)
                .and_then(|db| db.user_message_times(now - WINDOW_DAYS * 86400.0, MAX_MESSAGES))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let habits = Habits::learn(&times, initiative, now, timezone);
        let _ = std::fs::create_dir_all(&self.directory);
        let bytes = serde_json::to_vec_pretty(&habits).unwrap_or_default();
        if let Err(e) = clite_core::io::atomic_write(&self.path(), &bytes) {
            tracing::warn!("could not write the habits: {e}");
        }
        habits
    }
}

#[cfg(test)]
#[path = "habits_tests.rs"]
mod tests;
