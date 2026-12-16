//! Schedules: parsing what the user wrote and computing the next run time (port of
//! `cron/schedule.py`).
//!
//! Three kinds:
//!
//! * `once`: `30m`, `2h`, `1d` (that long from now) or an ISO timestamp;
//! * `interval`: `every 30m`, `every 2h`, `every 1d`;
//! * `cron`: a five-field expression, minute hour day-of-month month day-of-week.
//!
//! The cron parser is small and standard: `*`, lists (`1,15`), ranges (`1-5`), steps (`*/15`,
//! `10-40/10`) and month/weekday names. When both day-of-month and day-of-week are restricted,
//! a day matching either one runs, as in classic cron. Times are wall-clock times in the
//! configured `timezone` (an IANA name), else the system's.

use std::collections::BTreeSet;
use std::fmt;

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone,
    Timelike,
};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

pub const KIND_ONCE: &str = "once";
pub const KIND_INTERVAL: &str = "interval";
pub const KIND_CRON: &str = "cron";
pub const MIN_INTERVAL_SECONDS: i64 = 60;
const SEARCH_LIMIT_DAYS: i64 = 366 * 5;

static DURATION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(\d+)\s*(s|sec|secs|m|min|mins|h|hr|hrs|hour|hours|d|day|days|w|week|weeks)$").unwrap()
});
static DATE_START: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}").unwrap());

const MONTHS: &[(&str, u32)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];
const WEEKDAYS: &[(&str, u32)] =
    &[("sun", 0), ("mon", 1), ("tue", 2), ("wed", 3), ("thu", 4), ("fri", 5), ("sat", 6)];

/// The schedule text could not be understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleError(pub String);

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScheduleError {}

fn err<T>(message: impl Into<String>) -> Result<T, ScheduleError> {
    Err(ScheduleError(message.into()))
}

/// A parsed schedule, stored in `jobs.json` exactly as the Python build stores it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub kind: String,
    #[serde(default)]
    pub display: String,
    #[serde(default)]
    pub run_at: Option<f64>,
    #[serde(default)]
    pub interval_seconds: Option<i64>,
    #[serde(default)]
    pub expr: Option<String>,
}

impl Schedule {
    fn once(display: String, run_at: f64) -> Self {
        Schedule { kind: KIND_ONCE.into(), display, run_at: Some(run_at), interval_seconds: None, expr: None }
    }
}

/// The zone schedules are evaluated in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zone {
    /// The system's local time.
    Local,
    Named(chrono_tz::Tz),
}

impl Zone {
    /// The configured IANA name, else the system's zone (`""`).
    pub fn parse(name: &str) -> Result<Zone, ScheduleError> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(Zone::Local);
        }
        match name.parse::<chrono_tz::Tz>() {
            Ok(tz) => Ok(Zone::Named(tz)),
            Err(_) => err(format!("unknown timezone {name:?}")),
        }
    }

    /// The wall-clock time at `ts` (Unix seconds).
    pub fn wall(&self, ts: f64) -> NaiveDateTime {
        let utc = DateTime::from_timestamp_millis((ts * 1000.0).floor() as i64).unwrap_or_default();
        match self {
            Zone::Local => utc.with_timezone(&Local).naive_local(),
            Zone::Named(tz) => utc.with_timezone(tz).naive_local(),
        }
    }

    fn resolve<Z: TimeZone>(zone: &Z, wall: NaiveDateTime) -> Option<f64> {
        match zone.from_local_datetime(&wall) {
            LocalResult::Single(t) => Some(t.timestamp() as f64),
            LocalResult::Ambiguous(a, _) => Some(a.timestamp() as f64),
            LocalResult::None => None,
        }
    }

    /// The instant of wall-clock time `wall`: the earlier one when a clock change repeats it,
    /// and, inside a gap, the time the clock would have shown with the offset before the
    /// change (as Python's `datetime.timestamp()` does).
    pub fn timestamp(&self, wall: NaiveDateTime) -> f64 {
        let attempt = |w: NaiveDateTime| match self {
            Zone::Local => Self::resolve(&Local, w),
            Zone::Named(tz) => Self::resolve(tz, w),
        };
        if let Some(ts) = attempt(wall) {
            return ts;
        }
        if let Some(ts) = attempt(wall + Duration::hours(1)) {
            return ts;
        }
        wall.and_utc().timestamp() as f64
    }

    /// The zone's offset at `ts`, for displaying a time.
    fn offset_at(&self, ts: f64) -> FixedOffset {
        let utc = DateTime::from_timestamp(ts as i64, 0).unwrap_or_default();
        match self {
            Zone::Local => *utc.with_timezone(&Local).offset(),
            Zone::Named(tz) => utc.with_timezone(tz).fixed_offset().offset().to_owned(),
        }
    }
}

/// Seconds in `30m`, `2h`, `1d`, `1w`.
pub fn parse_duration(text: &str) -> Result<i64, ScheduleError> {
    let Some(caps) = DURATION.captures(text.trim()) else {
        return err(format!("cannot read duration {text:?}; use forms like 30m, 2h, 1d"));
    };
    let count: i64 = caps[1].parse().map_err(|_| ScheduleError(format!("cannot read duration {text:?}")))?;
    let unit = match caps[2].chars().next().unwrap().to_ascii_lowercase() {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => 604800,
    };
    Ok(count.saturating_mul(unit))
}

// ── cron expressions ─────────────────────────────────────────────────────────────────────

fn parse_field(
    field: &str,
    low: u32,
    high: u32,
    names: &[(&str, u32)],
) -> Result<BTreeSet<u32>, ScheduleError> {
    let mut values = BTreeSet::new();
    for raw in field.split(',') {
        let part = raw.trim().to_lowercase();
        if part.is_empty() {
            return err("empty value in cron field");
        }
        let (base, step_text) = match part.split_once('/') {
            Some((b, s)) => (b.to_string(), Some(s.to_string())),
            None => (part.clone(), None),
        };
        let step: u32 = match &step_text {
            Some(s) => {
                s.parse().map_err(|_| ScheduleError(format!("invalid step in cron field {part:?}")))?
            }
            None => 1,
        };
        if step < 1 {
            return err(format!("invalid step in cron field {part:?}"));
        }
        let number = |token: &str| -> Result<u32, ScheduleError> {
            if let Some((_, v)) = names.iter().find(|(n, _)| *n == token) {
                return Ok(*v);
            }
            if token.is_empty() || !token.chars().all(|c| c.is_ascii_digit()) {
                return err(format!("invalid value {token:?} in cron field"));
            }
            token.parse().map_err(|_| ScheduleError(format!("invalid value {token:?} in cron field")))
        };
        let (start, end) = if base == "*" {
            (low, high)
        } else if let Some((left, right)) = base.split_once('-') {
            (number(left)?, number(right)?)
        } else {
            let start = number(&base)?;
            (start, if step_text.is_some() { high } else { start })
        };
        if start < low || end > high || start > end {
            return err(format!("cron value out of range in {part:?} (allowed {low}-{high})"));
        }
        values.extend((start..=end).step_by(step as usize));
    }
    Ok(values)
}

/// A parsed five-field cron expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CronExpression {
    pub minutes: BTreeSet<u32>,
    pub hours: BTreeSet<u32>,
    pub days: BTreeSet<u32>,
    pub months: BTreeSet<u32>,
    /// 0 = Sunday.
    pub weekdays: BTreeSet<u32>,
    pub day_restricted: bool,
    pub weekday_restricted: bool,
}

impl CronExpression {
    pub fn parse(expression: &str) -> Result<Self, ScheduleError> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return err("a cron expression has five fields: minute hour day-of-month month day-of-week");
        }
        Ok(CronExpression {
            minutes: parse_field(fields[0], 0, 59, &[])?,
            hours: parse_field(fields[1], 0, 23, &[])?,
            days: parse_field(fields[2], 1, 31, &[])?,
            months: parse_field(fields[3], 1, 12, MONTHS)?,
            // 7 is another spelling of Sunday.
            weekdays: parse_field(fields[4], 0, 7, WEEKDAYS)?
                .into_iter()
                .map(|v| if v == 7 { 0 } else { v })
                .collect(),
            day_restricted: fields[2] != "*",
            weekday_restricted: fields[4] != "*",
        })
    }

    fn day_matches(&self, moment: &NaiveDateTime) -> bool {
        let in_days = self.days.contains(&moment.day());
        let in_weekdays = self.weekdays.contains(&moment.weekday().num_days_from_sunday());
        if self.day_restricted && self.weekday_restricted {
            in_days || in_weekdays
        } else {
            in_days && in_weekdays
        }
    }

    /// The first matching minute strictly after `moment` (wall-clock time).
    pub fn next_after(&self, moment: NaiveDateTime) -> Result<NaiveDateTime, ScheduleError> {
        let truncated = moment.with_second(0).and_then(|m| m.with_nanosecond(0)).unwrap_or(moment);
        let mut candidate = truncated + Duration::minutes(1);
        let limit = candidate + Duration::days(SEARCH_LIMIT_DAYS);
        let midnight = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap();
        while candidate < limit {
            if !self.months.contains(&candidate.month()) {
                let (year, month) = if candidate.month() == 12 {
                    (candidate.year() + 1, 1)
                } else {
                    (candidate.year(), candidate.month() + 1)
                };
                candidate = midnight(NaiveDate::from_ymd_opt(year, month, 1).unwrap());
            } else if !self.day_matches(&candidate) {
                candidate = midnight(candidate.date() + Duration::days(1));
            } else if !self.hours.contains(&candidate.hour()) {
                candidate = (candidate + Duration::hours(1)).with_minute(0).unwrap();
            } else if !self.minutes.contains(&candidate.minute()) {
                candidate += Duration::minutes(1);
            } else {
                return Ok(candidate);
            }
        }
        err("this cron expression never matches a real date")
    }
}

// ── parsing and next-run ─────────────────────────────────────────────────────────────────

const TIMESTAMP_FORMATS: &[&str] =
    &["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%dT%H"];

/// An ISO timestamp as Python's `datetime.fromisoformat` reads it: the instant, and the
/// offset it was written in when it had one.
fn parse_timestamp(text: &str, zone: Zone) -> Option<(f64, Option<FixedOffset>)> {
    let mut t = text.to_string();
    if t.ends_with('Z') || t.ends_with('z') {
        t.pop();
        t.push_str("+00:00");
    }
    // A trailing offset: +07:00, -0500, +07.
    static OFFSET: Lazy<Regex> = Lazy::new(|| Regex::new(r"([+-])(\d{2}):?(\d{2})?$").unwrap());
    let mut offset = None;
    if t.len() > 10
        && let Some(caps) = OFFSET.captures(&t[10..])
    {
        let sign = if &caps[1] == "-" { -1 } else { 1 };
        let hours: i32 = caps[2].parse().ok()?;
        let minutes: i32 = caps.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?;
        offset = Some(FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))?);
        let cut = 10 + caps.get(0).unwrap().start();
        t.truncate(cut);
    }
    let naive = if t.len() == 10 {
        NaiveDate::parse_from_str(&t, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0)?
    } else {
        TIMESTAMP_FORMATS.iter().find_map(|f| NaiveDateTime::parse_from_str(&t, f).ok())?
    };
    match offset {
        Some(off) => {
            let instant = off.from_local_datetime(&naive).single()?;
            let ts = instant.timestamp() as f64 + f64::from(instant.timestamp_subsec_millis()) / 1000.0;
            Some((ts, Some(off)))
        }
        None => {
            let ts = zone.timestamp(naive) + f64::from(naive.and_utc().timestamp_subsec_millis()) / 1000.0;
            Some((ts, None))
        }
    }
}

/// Turn the user's schedule text into a [`Schedule`].
pub fn parse_schedule(text: &str, now: f64, zone: Zone) -> Result<Schedule, ScheduleError> {
    let raw = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if raw.is_empty() {
        return err("a schedule is required, for example '30m', 'every 2h' or '0 9 * * 1-5'");
    }
    let lowered = raw.to_lowercase();
    if let Some(rest) = lowered.strip_prefix("every ") {
        let seconds = parse_duration(rest)?;
        if seconds < MIN_INTERVAL_SECONDS {
            return err(format!("the shortest interval is {MIN_INTERVAL_SECONDS} seconds"));
        }
        return Ok(Schedule {
            kind: KIND_INTERVAL.into(),
            display: format!("every {}", rest.trim()),
            run_at: None,
            interval_seconds: Some(seconds),
            expr: None,
        });
    }
    if DURATION.is_match(&lowered) {
        let seconds = parse_duration(&lowered)?;
        return Ok(Schedule::once(format!("once in {lowered}"), now + seconds as f64));
    }
    if raw.split(' ').count() == 5 && !DATE_START.is_match(&raw) {
        CronExpression::parse(&raw)?.next_after(zone.wall(now))?; // validates
        return Ok(Schedule {
            kind: KIND_CRON.into(),
            display: raw.clone(),
            run_at: None,
            interval_seconds: None,
            expr: Some(raw),
        });
    }
    let Some((ts, offset)) = parse_timestamp(&raw.replacen(' ', "T", 1), zone) else {
        return err(format!(
            "cannot read schedule {raw:?}. Use a delay (30m), an interval (every 2h), a cron expression \
             (0 9 * * *) or a timestamp (2026-01-31T09:00)."
        ));
    };
    if ts <= now {
        return err(format!("{raw} is in the past"));
    }
    let off = offset.unwrap_or_else(|| zone.offset_at(ts));
    let shown = DateTime::from_timestamp(ts as i64, 0).unwrap_or_default().with_timezone(&off);
    Ok(Schedule::once(format!("once at {}", shown.format("%Y-%m-%d %H:%M")), ts))
}

/// When `schedule` next fires after `after`; `None` when it never will.
pub fn next_run(schedule: &Schedule, after: f64, zone: Zone) -> Result<Option<f64>, ScheduleError> {
    match schedule.kind.as_str() {
        KIND_ONCE => Ok(schedule.run_at.filter(|at| *at > after)),
        KIND_INTERVAL => Ok(Some(after + schedule.interval_seconds.unwrap_or(0) as f64)),
        KIND_CRON => {
            let expr = CronExpression::parse(schedule.expr.as_deref().unwrap_or(""))?;
            Ok(Some(zone.timestamp(expr.next_after(zone.wall(after))?)))
        }
        other => err(format!("unknown schedule kind {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc() -> Zone {
        Zone::parse("UTC").unwrap()
    }

    fn ts(text: &str) -> f64 {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap().and_utc().timestamp() as f64
    }

    fn wall(z: Zone, t: f64) -> String {
        z.wall(t).format("%Y-%m-%d %H:%M %a").to_string()
    }

    #[test]
    fn durations_and_delays() {
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration("2 hours").unwrap(), 7200);
        assert_eq!(parse_duration("1W").unwrap(), 604800);
        assert!(parse_duration("soon").is_err());
        let now = ts("2026-01-01 10:00");
        let s = parse_schedule("30m", now, utc()).unwrap();
        assert_eq!(s.kind, KIND_ONCE);
        assert_eq!(s.display, "once in 30m");
        assert_eq!(s.run_at, Some(now + 1800.0));
        assert_eq!(next_run(&s, now, utc()).unwrap(), Some(now + 1800.0));
        assert_eq!(next_run(&s, now + 1800.0, utc()).unwrap(), None);
    }

    #[test]
    fn intervals() {
        let now = ts("2026-01-01 10:00");
        let s = parse_schedule("Every  2h", now, utc()).unwrap();
        assert_eq!(
            (s.kind.as_str(), s.display.as_str(), s.interval_seconds),
            (KIND_INTERVAL, "every 2h", Some(7200))
        );
        assert_eq!(next_run(&s, now, utc()).unwrap(), Some(now + 7200.0));
        assert!(parse_schedule("every 30s", now, utc()).unwrap_err().0.contains("shortest interval"));
    }

    #[test]
    fn cron_fields() {
        let e = CronExpression::parse("*/15 9-17 * jan,DEC mon-fri").unwrap();
        assert_eq!(e.minutes.iter().copied().collect::<Vec<_>>(), vec![0, 15, 30, 45]);
        assert_eq!(e.hours.len(), 9);
        assert_eq!(e.months.iter().copied().collect::<Vec<_>>(), vec![1, 12]);
        assert_eq!(e.weekdays.iter().copied().collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        assert_eq!(
            CronExpression::parse("0 0 * * 7").unwrap().weekdays.into_iter().collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(
            CronExpression::parse("10/20 * * * *").unwrap().minutes.into_iter().collect::<Vec<_>>(),
            vec![10, 30, 50]
        );
        for bad in ["* * * *", "60 * * * *", "* * * * mon-xyz", "*/0 * * * *", "5-1 * * * *", "1,,2 * * * *"]
        {
            assert!(CronExpression::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cron_next_runs() {
        let z = utc();
        let now = ts("2026-01-02 08:30"); // a Friday
        let s = parse_schedule("0 9 * * 1-5", now, z).unwrap();
        assert_eq!((s.kind.as_str(), s.expr.as_deref()), (KIND_CRON, Some("0 9 * * 1-5")));
        let first = next_run(&s, now, z).unwrap().unwrap();
        assert_eq!(wall(z, first), "2026-01-02 09:00 Fri");
        let second = next_run(&s, first, z).unwrap().unwrap();
        assert_eq!(wall(z, second), "2026-01-05 09:00 Mon");
        // Day-of-month or day-of-week when both are restricted.
        let either = parse_schedule("0 0 13 * 5", now, z).unwrap();
        assert_eq!(wall(z, next_run(&either, now, z).unwrap().unwrap()), "2026-01-09 00:00 Fri");
        // Never matches.
        assert!(parse_schedule("0 0 31 2 *", now, z).unwrap_err().0.contains("never matches"));
        // Leap day.
        let leap = parse_schedule("0 12 29 2 *", now, z).unwrap();
        assert_eq!(wall(z, next_run(&leap, now, z).unwrap().unwrap()), "2028-02-29 12:00 Tue");
    }

    #[test]
    fn cron_in_a_named_zone() {
        let jakarta = Zone::parse("Asia/Jakarta").unwrap();
        let now = ts("2026-01-01 00:00");
        let s = parse_schedule("0 9 * * *", now, jakarta).unwrap();
        // 09:00 in Jakarta (UTC+7) is 02:00 UTC.
        assert_eq!(next_run(&s, now, jakarta).unwrap(), Some(ts("2026-01-01 02:00")));
        assert!(Zone::parse("Mars/Olympus").is_err());
    }

    #[test]
    fn daylight_saving_gap_and_repeat() {
        let ny = Zone::parse("America/New_York").unwrap();
        // 2026-03-08: 02:00 does not exist; 2:30 is read with the offset before the change.
        let s = parse_schedule("30 2 * * *", ts("2026-03-07 12:00"), ny).unwrap();
        let at = next_run(&s, ts("2026-03-08 05:00"), ny).unwrap().unwrap();
        assert_eq!(at, ts("2026-03-08 07:30"));
        // 2026-11-01: 01:30 happens twice; the first one is used.
        let s = parse_schedule("30 1 * * *", ts("2026-10-31 12:00"), ny).unwrap();
        let at = next_run(&s, ts("2026-11-01 04:00"), ny).unwrap().unwrap();
        assert_eq!(at, ts("2026-11-01 05:30"));
    }

    #[test]
    fn timestamps() {
        let z = utc();
        let now = ts("2026-01-01 00:00");
        let s = parse_schedule("2026-01-31T09:00", now, z).unwrap();
        assert_eq!(
            (s.display.as_str(), s.run_at),
            ("once at 2026-01-31 09:00", Some(ts("2026-01-31 09:00")))
        );
        let s = parse_schedule("2026-01-31 09:00:30", now, z).unwrap();
        assert_eq!(s.run_at, Some(ts("2026-01-31 09:00") + 30.0));
        let s = parse_schedule("2026-01-31T09:00+07:00", now, z).unwrap();
        assert_eq!(
            (s.display.as_str(), s.run_at),
            ("once at 2026-01-31 09:00", Some(ts("2026-01-31 02:00")))
        );
        let s = parse_schedule("2026-01-31T09:00Z", now, Zone::parse("Asia/Jakarta").unwrap()).unwrap();
        assert_eq!(s.run_at, Some(ts("2026-01-31 09:00")));
        assert_eq!(parse_schedule("2026-02-01", now, z).unwrap().run_at, Some(ts("2026-02-01 00:00")));
        assert!(parse_schedule("2025-01-01T09:00", now, z).unwrap_err().0.contains("in the past"));
        assert!(parse_schedule("tomorrow-ish", now, z).unwrap_err().0.contains("cannot read schedule"));
        assert!(parse_schedule("  ", now, z).unwrap_err().0.contains("required"));
    }

    #[test]
    fn schedule_round_trips_as_python_stores_it() {
        let s = parse_schedule("every 1d", 0.0, utc()).unwrap();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"kind": "interval", "display": "every 1d", "run_at": null, "interval_seconds": 86400, "expr": null})
        );
        let back: Schedule = serde_json::from_value(v).unwrap();
        assert_eq!(back, s);
    }
}
