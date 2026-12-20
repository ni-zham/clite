use serde_json::json;

use super::*;

/// 2026-11-25 10:00 UTC, a Wednesday.
const NOW: f64 = 1_795_600_800.0;
const HOUR: f64 = 3600.0;
const DAY: f64 = 86400.0;

/// Thirty days of a user who writes around 08:00 and 20:00 (UTC), three messages four minutes
/// apart each time.
fn mornings_and_evenings() -> Vec<f64> {
    let today = NOW - 10.0 * HOUR;
    let mut times = Vec::new();
    for day in 1..=30 {
        for hour in [8.0, 20.0] {
            for n in 0..3 {
                times.push(today - f64::from(day) * DAY + hour * HOUR + 600.0 + f64::from(n) * 240.0);
            }
        }
    }
    times
}

fn asked() -> Map<String, Value> {
    let mut entries = Vec::new();
    for n in 0..4 {
        let at = NOW - f64::from(n + 2) * DAY;
        entries.push(json!({"at": at, "kind": "task", "answered_at": at + 600.0}));
    }
    for n in 0..3 {
        entries.push(json!({"at": NOW - f64::from(n + 2) * DAY, "kind": "stale_fact"}));
    }
    entries.push(json!({"at": NOW - 3.0 * DAY, "kind": "open_loop"}));
    // Asked an hour ago: no answer yet says nothing.
    entries.push(json!({"at": NOW - HOUR, "kind": "stale_fact"}));
    json!({"asked": entries}).as_object().unwrap().clone()
}

#[test]
fn hours_pauses_and_answers_are_learned() {
    let h = Habits::learn(&mornings_and_evenings(), &asked(), NOW, "UTC");
    assert_eq!(h.messages, 180);
    assert!(h.ready());
    assert!(h.share_at(NOW - 2.0 * HOUR, "UTC") > 0.3, "08:00 is a usual hour");
    assert_eq!(h.share_at(NOW, "UTC"), 0.0);
    assert_eq!(h.pause_minutes, Some(4.0));
    assert_eq!(h.active_grace_minutes(), Some(6.0));
    assert_eq!(h.kinds["task"], KindHabit { asked: 4, answered: 4, reply_minutes: Some(10.0) });
    assert_eq!(h.kinds["stale_fact"].asked, 3, "the question still open is not counted");
    assert_eq!(h.usual_hours(NOW, "UTC"), "08-09, 20-21");
}

#[test]
fn a_rare_hour_waits_for_the_next_usual_one() {
    let h = Habits::learn(&mornings_and_evenings(), &Map::new(), NOW, "UTC");
    let evening = NOW + 10.0 * HOUR; // 20:00
    assert_eq!(h.wait_until(NOW, "UTC"), Some(evening));
    assert_eq!(h.wait_until(NOW + 30.0 * 60.0, "UTC"), Some(evening), "from 10:30 too");
    assert_eq!(h.wait_until(NOW - 2.0 * HOUR + 1200.0, "UTC"), None, "08:20 is fine");
    // 21:30: tomorrow 08:00 is ten and a half hours away, inside the look-ahead.
    assert_eq!(h.wait_until(NOW + 11.5 * HOUR, "UTC"), Some(NOW + 22.0 * HOUR));
    // The same habits in Jakarta's clock (UTC+7): 10:00 UTC is 17:00 there, rare too.
    assert!(h.rare_hour(NOW, "Asia/Jakarta"));
}

#[test]
fn too_little_history_changes_nothing() {
    let few: Vec<f64> = mornings_and_evenings().into_iter().take(20).collect();
    let h = Habits::learn(&few, &Map::new(), NOW, "UTC");
    assert!(!h.ready());
    assert_eq!(h.wait_until(NOW, "UTC"), None);
    assert_eq!(h.active_grace_minutes(), None);
    assert!(h.note(NOW, "UTC").is_empty());
    assert!(h.summary(NOW, "UTC")[0].contains("not enough yet"));
    // Old messages are outside the window.
    let old: Vec<f64> = mornings_and_evenings().iter().map(|t| t - 90.0 * DAY).collect();
    assert_eq!(Habits::learn(&old, &Map::new(), NOW, "UTC").messages, 0);
}

#[test]
fn kinds_the_user_answers_pull_harder() {
    let h = Habits::learn(&[], &asked(), NOW, "UTC");
    assert_eq!(h.kind_factor("task"), 1.5);
    assert_eq!(h.kind_factor("stale_fact"), 0.5);
    assert_eq!(h.kind_factor("open_loop"), 1.0, "one question says nothing yet");
    assert_eq!(h.kind_factor("goal"), 1.0);
    let note = h.note(NOW, "UTC");
    assert!(note.contains("- task: answered 4 of 4, usually within 10 min"), "{note}");
    assert!(note.contains("- stale_fact: answered 0 of 3"), "{note}");
    assert!(!note.contains("open_loop"));
}

#[test]
fn the_store_learns_from_the_session_database_and_waits_between_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let db = clite_state::SessionDb::open(&db_path).unwrap();
    db.create_session("chat", "telegram", "m", None).unwrap();
    db.append_messages("chat", &[clite_core::Message::user("halo")]).unwrap();
    let store = HabitStore::new(dir.path().join("autonomy"));
    assert_eq!(store.read(), Habits::default());
    let now = crate::now();
    let learned = store.refresh(&db_path, &Map::new(), now, "UTC", false);
    assert_eq!(learned.messages, 1);
    assert_eq!(store.read(), learned);
    db.append_messages("chat", &[clite_core::Message::user("lagi")]).unwrap();
    assert_eq!(store.refresh(&db_path, &Map::new(), now + 60.0, "UTC", false).messages, 1, "not due yet");
    assert_eq!(store.refresh(&db_path, &Map::new(), now + 60.0, "UTC", true).messages, 2);
    // No database yet: nothing learned, nothing breaks.
    let empty = HabitStore::new(dir.path().join("other"));
    assert_eq!(empty.refresh(&dir.path().join("missing.db"), &Map::new(), now, "", false).messages, 0);
}
