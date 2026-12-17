//! Overnight ideas: while the user sleeps, C-lite thinks of what it could do for them.
//!
//! Once a night, in `initiative.quiet_hours`, [`idea_night`]:
//!
//! 1. gathers material: active goals, what the user and C-lite's memory files say, recent
//!    lessons, what the user asked for in recent sessions, recent task outcomes, and what they
//!    thought of earlier suggestions ([`crate::feedback::Feedback::preferences_text`]);
//! 2. asks a side model for `autonomy.ideas.candidates` (10) concrete ideas grounded in it;
//! 3. drops ideas too close to one already suggested, queued or done, and ideas the user muted;
//! 4. ranks the rest in a pairwise tournament, judged twice with the order of each pair
//!    swapped, so a model that prefers whichever comes first cannot pick the winner;
//! 5. checks the best ones for feasibility ([`crate::metacog::assess`]) and drops those the
//!    agent is unlikely to pull off;
//! 6. turns the top `autonomy.ideas.keep` (2) into proposals (kind `idea`). They wait for the
//!    user like every proposal: an idea is never run on its own. With `autonomy.ideas.pilot` a
//!    read-only check (web and past-session search only) is queued next to it.
//!
//! What the night produced goes into the morning brief ([`crate::reports::morning_brief`]).
//!
//! Open loops, recent facts and lessons come from the memory vault ([`Autonomy::memory`]).
//! Differences from the Python module: a home without a vault takes its "facts" from the
//! entries of `MEMORY.md`/`USER.md`. Recent requests are the titles of recent non-cron sessions. Dedupe keys use a
//! SHA-256 digest where Python used SHA-1 (the keys only need to be stable within one home).

use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::answers::Autonomy;
use crate::discovery::propose;
use crate::feedback::similar;
use crate::goals::{ACTIVE, GoalStore};
use crate::metacog::assess;
use crate::reports::{in_quiet_hours, local_time};
use crate::scheduler::SideModel;
use crate::settings::AutonomySettings;
use crate::tasks::{NewTask, Task, clip, text};

pub const KIND: &str = "idea";
pub const HISTORY: usize = 300;
/// Read-only: nothing can be changed by a pilot.
pub const PILOT_TOOLSETS: [&str; 2] = ["web", "session_search"];
/// The loop must have been running this long before its first night.
pub const STARTUP_HOURS: f64 = 6.0;

/// Where the material beyond the task queue comes from.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// `<home>/memories` (`MEMORY.md`, `USER.md`).
    pub memory_dir: Option<PathBuf>,
    /// `<home>/state.db`, for recent sessions.
    pub state_db: Option<PathBuf>,
}

impl Sources {
    pub fn for_home(paths: &clite_core::Paths) -> Self {
        Sources { memory_dir: Some(paths.memories_dir()), state_db: Some(paths.state_db()) }
    }
}

/// One idea from the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Idea {
    pub title: String,
    pub why: String,
    pub prompt: String,
}

pub type Material = Vec<(String, Vec<String>)>;

// ── state ────────────────────────────────────────────────────────────────────────────────

fn state_path(dir: &Path) -> PathBuf {
    dir.join("ideas.json")
}

pub fn read_state(dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(state_path(dir))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_state(dir: &Path, data: &Map<String, Value>) {
    let bytes = serde_json::to_vec_pretty(data).unwrap_or_default();
    if let Err(e) = clite_core::io::atomic_write(&state_path(dir), &bytes) {
        tracing::warn!("could not write the ideas state: {e}");
    }
}

fn with_state<T>(dir: &Path, change: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
    let _ = std::fs::create_dir_all(dir);
    let _lock = clite_state::FileLock::acquire(&dir.join(".ideas.lock")).ok()?;
    let mut data = read_state(dir);
    let out = change(&mut data);
    write_state(dir, &data);
    Some(out)
}

/// What the last night produced, when it ran after `since`.
pub fn last_night(dir: &Path, since: f64) -> Option<Map<String, Value>> {
    let last = read_state(dir).get("last")?.as_object()?.clone();
    (last.get("at").and_then(Value::as_f64).unwrap_or(0.0) >= since).then_some(last)
}

fn mark_start(dir: &Path, now: f64) {
    if read_state(dir).contains_key("started") {
        return;
    }
    with_state(dir, |data| {
        data.entry("started").or_insert(json!(now));
    });
}

/// The night's date, claimed so only one process thinks tonight; `None` when taken, or when
/// the loop started too recently (a fresh install does not think in its first hours).
fn claim_night(dir: &Path, now: f64, timezone: &str) -> Option<String> {
    let night = local_time(now, timezone).format("%Y-%m-%d").to_string();
    with_state(dir, |data| {
        let started = data.get("started").and_then(Value::as_f64).unwrap_or(now);
        if data.get("night").and_then(Value::as_str) == Some(night.as_str())
            || now - started < STARTUP_HOURS * 3600.0
        {
            return None;
        }
        data.insert("night".into(), json!(night));
        Some(night.clone())
    })
    .flatten()
}

fn save(dir: &Path, last: &Value, titles: &[String], now: f64) {
    with_state(dir, |data| {
        data.insert("last".into(), last.clone());
        let mut history: Vec<Value> =
            data.get("history").and_then(Value::as_array).cloned().unwrap_or_default();
        history.extend(titles.iter().map(|t| json!({"title": t, "at": now})));
        let skip = history.len().saturating_sub(HISTORY);
        data.insert("history".into(), Value::Array(history.split_off(skip)));
    });
}

// ── material ─────────────────────────────────────────────────────────────────────────────

fn memory_entries(dir: &Path, file: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(file))
        .map(|s| {
            s.split(clite_state::memory::ENTRY_DELIMITER)
                .map(|e| clip(&e.split_whitespace().collect::<Vec<_>>().join(" "), 240))
                .filter(|e| !e.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn recent_requests(db: &Path, now: f64) -> Vec<String> {
    if !db.exists() {
        return Vec::new();
    }
    let Ok(db) = clite_state::SessionDb::open(db) else { return Vec::new() };
    db.list_sessions(60, false)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.created_at >= now - 14.0 * 86400.0 && s.source != "cron")
        .map(|s| clip(&s.title.split_whitespace().collect::<Vec<_>>().join(" "), 200))
        .filter(|t| t.chars().count() >= 15)
        .take(15)
        .collect()
}

/// What the ideas are grounded in. Every source is optional; a missing one is skipped.
pub fn gather_material(home: &Autonomy, sources: &Sources, now: f64) -> Material {
    let mut material: Material = Vec::new();
    let goals = GoalStore::new(home.guard.clone())
        .list(Some(ACTIVE))
        .into_iter()
        .take(8)
        .map(|g| format!("{} (latest: {})", clip(&g.title, 160), clip(&g.latest_progress(), 160)))
        .collect();
    material.push(("goals".into(), goals));
    if let Some(memory) = home.memory() {
        let texts = |items: Vec<crate::memory::MemoryItem>| -> Vec<String> {
            items.iter().map(|i| clip(&i.text, 240)).collect()
        };
        material.push(("open loops".into(), texts(memory.items(&["open_loop"], 10, now))));
        let recent = memory
            .items(&["fact"], 80, now)
            .into_iter()
            .filter(|i| now - i.changed_at() < 30.0 * 86400.0)
            .take(20)
            .collect();
        material.push(("facts".into(), texts(recent)));
        material.push(("lessons".into(), texts(memory.items(&["lesson"], 8, now))));
    } else if let Some(dir) = &sources.memory_dir {
        let mut facts = memory_entries(dir, "USER.md");
        facts.extend(memory_entries(dir, "MEMORY.md"));
        facts.truncate(20);
        material.push(("facts".into(), facts));
    }
    if let Some(db) = &sources.state_db {
        material.push(("recent requests".into(), recent_requests(db, now)));
    }
    let tasks = home.queue.list(None);
    let recent: Vec<String> = tasks
        .iter()
        .filter(|t| {
            matches!(crate::tasks::status(t), "done" | "failed")
                && t.get("finished_at").and_then(Value::as_f64).unwrap_or(0.0) >= now - 14.0 * 86400.0
        })
        .map(|t| format!("{}: {}", crate::tasks::status(t), clip(&text(t, "title"), 140)))
        .collect();
    let skip = recent.len().saturating_sub(12);
    material.push(("recent tasks".into(), recent[skip..].to_vec()));
    let preferences = home.feedback.preferences_text(8, now);
    if !preferences.is_empty() {
        material.push((
            "what the user thought of earlier suggestions".into(),
            preferences.lines().map(str::to_string).collect(),
        ));
    }
    material.retain(|(_, lines)| !lines.is_empty());
    material
}

/// Ideas need something real about the user, not only C-lite's own task list.
fn grounded(material: &Material) -> bool {
    let personal = ["goals", "open loops", "facts", "recent requests"];
    material.iter().filter(|(name, _)| personal.contains(&name.as_str())).map(|(_, l)| l.len()).sum::<usize>()
        >= 2
}

fn material_text(material: &Material) -> String {
    material
        .iter()
        .map(|(name, lines)| {
            let body: Vec<String> = lines.iter().map(|l| format!("  - {l}")).collect();
            format!("{name}:\n{}", body.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ── the model's part ─────────────────────────────────────────────────────────────────────

pub const GENERATE_PROMPT: &str = "\
You are C-lite, the user's personal autonomous agent (tools: terminal, files, web, browser, \
memory, skills, scheduled jobs). The user is asleep. Think of {count} ideas for things you \
could do FOR THEM that would genuinely help: automate something they keep doing by hand, \
move a goal forward, close something left open, prevent a problem you can see coming, or \
prepare something they will need soon.

Rules: every idea must follow from the material below (name the thing; no generic advice). \
Each must be something you can do with your tools in under an hour once approved, and \
reversible. Nothing that spends money, contacts other people in the user's name, or changes \
production systems. Avoid what the user turned down before. Write in the language of the \
material (Indonesian if unsure).

Material:
{material}

Answer with a JSON array only, each item:
{\"title\": \"<short, specific>\", \"why\": \"<one sentence: which material it follows from>\", \
\"prompt\": \"<the instructions you would follow, 2-5 sentences>\"}";

pub const JUDGE_PROMPT: &str = "\
Which idea in each pair would help this user more if done tomorrow? Weigh real value to them \
(from the material), how likely it is to work, and how little it costs them to say yes.

Material:
{material}

Pairs:
{pairs}

Answer with one JSON object only, one key per pair number: {\"1\": \"A\"|\"B\"|\"tie\", ...}";

static ARRAY: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)\[.*\]").unwrap());
static OBJECT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)\{.*\}").unwrap());

fn one_line(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Ask for `count` ideas (a few more are kept in case some repeat).
pub async fn generate(material: &Material, count: usize, side: &dyn SideModel) -> Result<Vec<Idea>, String> {
    let prompt = GENERATE_PROMPT
        .replace("{count}", &count.to_string())
        .replace("{material}", &material_text(material));
    let answer = side.complete("ideas", &prompt, 2500, 0.9).await.map_err(|e| e.to_string())?.text;
    let items = ARRAY
        .find(&answer)
        .and_then(|m| serde_json::from_str::<Value>(m.as_str()).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let ideas = items
        .iter()
        .filter_map(|item| {
            let title = clip(&one_line(item.get("title")), 120);
            let prompt = clip(item.get("prompt").and_then(Value::as_str).unwrap_or("").trim(), 2000);
            (!title.is_empty() && !prompt.is_empty()).then(|| Idea {
                title,
                why: clip(&one_line(item.get("why")), 300),
                prompt,
            })
        })
        .take(count + 2)
        .collect();
    Ok(ideas)
}

/// Ideas not already suggested, queued, done or muted, and not repeating each other.
pub fn novel(home: &Autonomy, ideas: Vec<Idea>, now: f64) -> Vec<Idea> {
    let dir = &home.queue.directory;
    let mut seen: Vec<String> = read_state(dir)
        .get("history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|e| e.get("title").and_then(Value::as_str).unwrap_or("").to_string())
        .collect();
    let tasks = home.queue.list(None);
    let skip = tasks.len().saturating_sub(300);
    seen.extend(tasks[skip..].iter().map(|t| text(t, "title")));
    let mut kept = Vec::new();
    for idea in ideas {
        if seen.iter().any(|other| similar(&idea.title, other)) {
            continue;
        }
        if let Some(why_not) = home.feedback.muted(&format!("proposal:{KIND}"), &idea.title, now) {
            tracing::info!("idea {:?} held back: {why_not}", clip(&idea.title, 80));
            continue;
        }
        seen.push(idea.title.clone());
        kept.push(idea);
    }
    kept
}

async fn judge_once(
    ideas: &[Idea],
    pairs: &[(usize, usize)],
    material: &str,
    side: &dyn SideModel,
) -> Result<Vec<String>, String> {
    let listing: Vec<String> = pairs
        .iter()
        .enumerate()
        .map(|(n, (a, b))| {
            format!(
                "{}. A: {} ({})\n   B: {} ({})",
                n + 1,
                ideas[*a].title,
                ideas[*a].why,
                ideas[*b].title,
                ideas[*b].why
            )
        })
        .collect();
    let prompt = JUDGE_PROMPT.replace("{material}", material).replace("{pairs}", &listing.join("\n"));
    let answer = side.complete("ideas", &prompt, 600, 0.0).await.map_err(|e| e.to_string())?.text;
    let data = OBJECT
        .find(&answer)
        .and_then(|m| serde_json::from_str::<Value>(m.as_str()).ok())
        .unwrap_or(Value::Null);
    Ok((1..=pairs.len())
        .map(|n| match data.get(n.to_string()) {
            Some(Value::String(s)) => s.trim().to_uppercase(),
            _ => "TIE".into(),
        })
        .collect())
}

/// Every pair judged twice, A/B swapped the second time. A win counts only when both orders
/// agree; a split or a tie is half a point each. Best first.
pub async fn tournament(
    ideas: Vec<Idea>,
    material: &Material,
    side: &dyn SideModel,
) -> Result<Vec<(f64, Idea)>, String> {
    if ideas.len() < 2 {
        return Ok(ideas.into_iter().map(|i| (0.0, i)).collect());
    }
    let pairs: Vec<(usize, usize)> =
        (0..ideas.len()).flat_map(|a| (a + 1..ideas.len()).map(move |b| (a, b))).collect();
    let text = material_text(material);
    let first = judge_once(&ideas, &pairs, &text, side).await?;
    let swapped: Vec<(usize, usize)> = pairs.iter().map(|(a, b)| (*b, *a)).collect();
    let second = judge_once(&ideas, &swapped, &text, side).await?;
    let mut scores = vec![0.0f64; ideas.len()];
    for (n, (a, b)) in pairs.iter().enumerate() {
        let one = match first[n].as_str() {
            "A" => Some(*a),
            "B" => Some(*b),
            _ => None,
        };
        let two = match second[n].as_str() {
            "A" => Some(*b), // swapped: A is now b
            "B" => Some(*a),
            _ => None,
        };
        match (one, two) {
            (Some(x), Some(y)) if x == y => scores[x] += 1.0,
            _ => {
                scores[*a] += 0.5;
                scores[*b] += 0.5;
            }
        }
    }
    let mut order: Vec<usize> = (0..ideas.len()).collect();
    order.sort_by(|x, y| scores[*y].total_cmp(&scores[*x]).then(x.cmp(y)));
    Ok(order.into_iter().map(|i| (scores[i], ideas[i].clone())).collect())
}

// ── the night ────────────────────────────────────────────────────────────────────────────

fn key(title: &str) -> String {
    let digest = Sha256::digest(title.to_lowercase().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{KIND}:{}", &hex[..12])
}

fn pilot(home: &Autonomy, idea: &Idea, now: f64) -> Option<String> {
    let prompt = format!(
        "Check whether this idea is feasible WITHOUT doing it or changing anything: {}.\n{}\n\n\
         Only look things up (web, past conversations). Report in a few lines: what it would \
         take, what could block it, and whether you would recommend it.",
        idea.title, idea.prompt
    );
    let new = NewTask {
        title: format!("Pilot check: {}", clip(&idea.title, 80)),
        source: "idea:pilot".into(),
        dedupe_key: Some(format!("pilot:{}", key(&idea.title))),
        toolsets: Some(PILOT_TOOLSETS.iter().map(|s| s.to_string()).collect()),
        max_attempts: 1,
        ..NewTask::new(&prompt)
    };
    match home.queue.add(new, now) {
        Ok(task) => task.map(|t| text(&t, "id")),
        Err(e) => {
            tracing::info!("pilot check not queued: {e}");
            None
        }
    }
}

/// Think of ideas once a night (in quiet hours). Answers what happened, or `None` when it was
/// not time, not enabled, there is no side model, or the loop is held.
pub async fn idea_night(
    home: &Autonomy,
    settings: &AutonomySettings,
    sources: &Sources,
    side: Option<&dyn SideModel>,
    now: f64,
    force: bool,
) -> Option<Value> {
    if !settings.ideas.enabled {
        return None;
    }
    let dir = &home.queue.directory;
    mark_start(dir, now);
    if !force && !in_quiet_hours(now, &settings.quiet_hours, &settings.timezone) {
        return None;
    }
    if home.guard.blocked(now).is_some() {
        return None; // stopped or out of budget: thinking costs tokens too
    }
    if claim_night(dir, now, &settings.timezone).is_none() && !force {
        return None;
    }
    let material = gather_material(home, sources, now);
    let mut last = json!({"at": now, "considered": 0, "proposed": [], "reason": ""});
    if !grounded(&material) {
        last["reason"] = json!("not enough known about the user yet");
        save(dir, &last, &[], now);
        return Some(last);
    }
    let side = side?;
    let ranked = async {
        let ideas = novel(home, generate(&material, settings.ideas.candidates, side).await?, now);
        let considered = ideas.len();
        let entrants: Vec<Idea> = ideas.into_iter().take(settings.ideas.tournament.max(2)).collect();
        Ok::<_, String>((considered, tournament(entrants, &material, side).await?))
    }
    .await;
    let (considered, ranked) = match ranked {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("overnight ideas failed: {e}");
            last["reason"] = json!(clip(&format!("failed: {e}"), 200));
            save(dir, &last, &[], now);
            return Some(last);
        }
    };
    last["considered"] = json!(considered);
    let proposed = propose_best(home, settings, &ranked, side, now).await;
    last["proposed"] = Value::Array(proposed.clone());
    let titles: Vec<String> = ranked.iter().map(|(_, i)| i.title.clone()).collect();
    save(dir, &last, &titles, now);
    let ids: Vec<Value> = proposed.iter().map(|p| p["id"].clone()).collect();
    home.guard.audit("ideas", now, json!({"considered": considered, "proposed": ids}));
    Some(last)
}

async fn propose_best(
    home: &Autonomy,
    settings: &AutonomySettings,
    ranked: &[(f64, Idea)],
    side: &dyn SideModel,
    now: f64,
) -> Vec<Value> {
    let keep = settings.ideas.keep;
    let mut proposed = Vec::new();
    for (score, idea) in ranked.iter().take(keep * 2) {
        if proposed.len() >= keep {
            break;
        }
        let mut task = Task::new();
        task.insert("title".into(), json!(idea.title));
        task.insert("prompt".into(), json!(idea.prompt));
        let assessment = assess(&task, side).await;
        if let Some(a) = &assessment
            && a.confidence < settings.ideas.min_confidence
        {
            tracing::info!("idea {:?} dropped: confidence {:.2}", clip(&idea.title, 80), a.confidence);
            continue;
        }
        let feasibility = assessment
            .as_ref()
            .map(|a| format!("; looks {}, {:.0}% likely to work", a.difficulty, a.confidence * 100.0))
            .unwrap_or_default();
        let pilot = if settings.ideas.pilot { pilot(home, idea, now) } else { None };
        let why = if idea.why.is_empty() { "from what C-lite knows about you" } else { &idea.why };
        let mut reason = format!("overnight idea: {why}{feasibility}");
        if let Some(p) = &pilot {
            reason.push_str(&format!("; read-only check queued as {p}"));
        }
        let key = key(&idea.title);
        if propose(home, settings, &idea.prompt, &idea.title, &reason, &key, now) == 0 {
            continue;
        }
        let id = home
            .queue
            .list(None)
            .into_iter()
            .find(|t| t.get("dedupe_key").and_then(Value::as_str) == Some(key.as_str()))
            .map(|t| text(&t, "id"))
            .unwrap_or_default();
        proposed.push(json!({"id": id, "title": idea.title, "why": idea.why, "score": score}));
    }
    proposed
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use clite_core::config::Config;

    use super::*;
    use crate::guard::Limits;
    use crate::scheduler::SideReply;

    const HOUR: f64 = 3600.0;
    /// 2026-12-10 03:00 UTC, in the quiet hours.
    const NIGHT: f64 = 1_796_871_600.0;

    fn ideas_json() -> Value {
        json!([
            {"title": "Check the server backups nightly", "why": "goal: keep the server healthy",
             "prompt": "Add a check."},
            {"title": "Move the money to a new bank", "why": "fact about banks", "prompt": "Transfer funds."},
            {"title": "Automate the weekly sales report", "why": "asked 3 times", "prompt": "Build a cron job."},
            {"title": "Summarise the unread newsletters", "why": "open loop", "prompt": "Summarise them."},
        ])
    }

    /// A side model: writes the ideas, prefers the idea mentioning `prefer` in every pair (or
    /// always answers "A"), and doubts ideas mentioning `doubtful`.
    struct Brain {
        prefer: &'static str,
        position_biased: bool,
        doubtful: &'static str,
        calls: Mutex<usize>,
    }

    impl Brain {
        fn new() -> Self {
            Brain { prefer: "backups", position_biased: false, doubtful: "a new bank", calls: Mutex::new(0) }
        }
    }

    static PAIR: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^(\d+)\. A: (.*)\n   B: (.*)$").unwrap());

    #[async_trait]
    impl SideModel for Brain {
        async fn complete(&self, task: &str, prompt: &str, _: u64, _: f64) -> anyhow::Result<SideReply> {
            *self.calls.lock().unwrap() += 1;
            let text = if prompt.contains("Think of") {
                ideas_json().to_string()
            } else if prompt.contains("Which idea in each pair") {
                let mut verdicts = Map::new();
                for c in PAIR.captures_iter(prompt) {
                    let verdict = if self.position_biased || c[2].contains(self.prefer) {
                        "A"
                    } else if c[3].contains(self.prefer) {
                        "B"
                    } else {
                        "tie"
                    };
                    verdicts.insert(c[1].to_string(), json!(verdict));
                }
                Value::Object(verdicts).to_string()
            } else if task == "assess" {
                let low = prompt.contains(self.doubtful);
                json!({"difficulty": "easy", "confidence": if low { 0.1 } else { 0.8 }}).to_string()
            } else {
                anyhow::bail!("unexpected prompt: {}", clip(prompt, 80));
            };
            Ok(SideReply { text, tokens: 10, cost_usd: 0.0 })
        }
    }

    struct World {
        _dir: tempfile::TempDir,
        home: Autonomy,
        settings: AutonomySettings,
        sources: Sources,
    }

    fn world(extra: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::from_yaml(&format!(
            "initiative:\n  timezone: UTC\nautonomy:\n  enabled: true\n  escalate_to: telegram:7\n  \
             auto_approve: []\n{extra}"
        ))
        .unwrap();
        let home = Autonomy::new(dir.path().join("autonomy"), Limits::default());
        let sources = Sources { memory_dir: Some(dir.path().join("memories")), state_db: None };
        World { home, settings: AutonomySettings::from_config(&config), sources, _dir: dir }
    }

    fn known_user(w: &World) {
        let memories = w.sources.memory_dir.clone().unwrap();
        std::fs::create_dir_all(&memories).unwrap();
        std::fs::write(
            memories.join("USER.md"),
            "The user sends a sales report to their manager every Monday",
        )
        .unwrap();
        GoalStore::new(w.home.guard.clone())
            .add("Keep the home server healthy", "", 24.0, "test", NIGHT - 10.0 * 86400.0)
            .unwrap();
    }

    fn started(w: &World) {
        write_state(
            &w.home.queue.directory,
            &json!({"started": NIGHT - 24.0 * HOUR}).as_object().unwrap().clone(),
        );
    }

    async fn night(w: &World, brain: &Brain, at: f64) -> Option<Value> {
        idea_night(&w.home, &w.settings, &w.sources, Some(brain), at, false).await
    }

    #[tokio::test]
    async fn a_night_turns_the_best_grounded_ideas_into_proposals_and_never_runs_them() {
        let w = world("");
        known_user(&w);
        started(&w);
        w.home.queue.add(NewTask::new("Summarise the unread newsletter"), NIGHT - 86400.0).unwrap();
        let brain = Brain::new();
        let result = night(&w, &brain, NIGHT).await.unwrap();
        assert_eq!(result["considered"], 3); // the newsletter idea repeats a task
        let titles: Vec<&str> =
            result["proposed"].as_array().unwrap().iter().map(|p| p["title"].as_str().unwrap()).collect();
        // The backups won every pair in both orders; the bank move came second but is unlikely to work.
        assert_eq!(titles, ["Check the server backups nightly", "Automate the weekly sales report"]);
        for proposal in result["proposed"].as_array().unwrap() {
            let task = w.home.queue.get(proposal["id"].as_str().unwrap()).unwrap();
            assert_eq!(crate::tasks::status(&task), "proposed"); // waits for the user like any proposal
            assert!(text(&task, "dedupe_key").starts_with("idea:"));
            assert!(text(&task, "reason").contains("overnight idea"));
        }
        assert!(night(&w, &brain, NIGHT + HOUR).await.is_none()); // once a night
    }

    #[tokio::test]
    async fn a_split_verdict_is_a_tie_so_a_judge_that_prefers_the_first_slot_decides_nothing() {
        let field = |v: &Value, k: &str| v[k].as_str().unwrap().to_string();
        let ideas: Vec<Idea> = ideas_json()
            .as_array()
            .unwrap()
            .iter()
            .take(3)
            .map(|v| Idea { title: field(v, "title"), why: field(v, "why"), prompt: field(v, "prompt") })
            .collect();
        let material: Material = vec![("facts".into(), vec!["x".into()])];
        let biased = Brain { position_biased: true, ..Brain::new() };
        let ranked = tournament(ideas.clone(), &material, &biased).await.unwrap();
        assert_eq!(ranked.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [1.0, 1.0, 1.0]);
        let sales = Brain { prefer: "sales", ..Brain::new() };
        let ranked = tournament(ideas, &material, &sales).await.unwrap();
        assert_eq!(ranked[0].1.title, "Automate the weekly sales report");
        assert_eq!(ranked[0].0, 2.0);
    }

    #[tokio::test]
    async fn the_night_skips_muted_ideas_and_ideas_it_already_had() {
        let w = world("");
        known_user(&w);
        started(&w);
        let reference = w.home.feedback.remember(
            "proposal:idea",
            "Check the server backups nightly",
            None,
            NIGHT - 86400.0,
        );
        w.home.feedback.record("never", &reference, "", "", "", "test", NIGHT - 86400.0).unwrap();
        let first = night(&w, &Brain::new(), NIGHT).await.unwrap();
        let titles: Vec<&str> =
            first["proposed"].as_array().unwrap().iter().map(|p| p["title"].as_str().unwrap()).collect();
        assert!(!titles.contains(&"Check the server backups nightly"));
        let again = night(&w, &Brain::new(), NIGHT + 24.0 * HOUR).await.unwrap();
        assert_eq!(again["considered"], 0); // every one was had before
        assert_eq!(again["proposed"], json!([]));
    }

    #[tokio::test]
    async fn no_thinking_outside_the_quiet_hours_on_a_fresh_install_or_without_material() {
        let w = world("");
        let brain = Brain::new();
        assert!(night(&w, &brain, NIGHT - 2.0 * HOUR).await.is_none()); // 01:00
        assert!(night(&w, &brain, NIGHT).await.is_none()); // running for 2 hours only
        started(&w);
        let result = night(&w, &brain, NIGHT).await.unwrap();
        assert_eq!(result["proposed"], json!([]));
        assert!(result["reason"].as_str().unwrap().contains("not enough"));
        assert_eq!(*brain.calls.lock().unwrap(), 0); // no model call at all
    }

    #[derive(Default)]
    struct Sink(Mutex<Vec<(Value, String)>>);

    #[async_trait]
    impl crate::scheduler::Deliverer for Sink {
        async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((job.clone(), text.to_string()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_morning_brief_tells_what_the_night_did_once_after_the_quiet_hours() {
        let w = world("");
        let sink = std::sync::Arc::new(Sink::default());
        let deliver: crate::reports::Deliver = Some(sink.clone());
        let morning = NIGHT + 5.0 * HOUR; // 08:00, just after the quiet hours
        let brief = crate::reports::morning_brief;
        assert!(!brief(&w.home, &deliver, &w.settings, morning - 86400.0).await); // the first day only starts
        known_user(&w);
        started(&w);
        let result = night(&w, &Brain::new(), NIGHT).await.unwrap();
        assert!(!brief(&w.home, &deliver, &w.settings, NIGHT + HOUR).await); // still the quiet hours
        assert!(brief(&w.home, &deliver, &w.settings, morning).await);
        let (job, text) = sink.0.lock().unwrap()[0].clone();
        assert!(text.contains("New ideas from last night"));
        assert!(text.contains(result["proposed"][0]["title"].as_str().unwrap()));
        assert!(text.contains("Keep the home server healthy"));
        assert!(job["feedback_ref"].as_str().is_some_and(|r| !r.is_empty()));
        assert!(!brief(&w.home, &deliver, &w.settings, morning + HOUR).await); // once a day
    }

    #[tokio::test]
    async fn a_pilot_check_only_looks_things_up() {
        let w = world("  ideas: {pilot: true, keep: 1}\n");
        known_user(&w);
        started(&w);
        night(&w, &Brain::new(), NIGHT).await.unwrap();
        let pilots: Vec<Task> =
            w.home.queue.list(None).into_iter().filter(|t| text(t, "source") == "idea:pilot").collect();
        assert_eq!(pilots.len(), 1);
        assert_eq!(pilots[0]["toolsets"], json!(["web", "session_search"]));
    }

    #[test]
    fn material_comes_from_the_vault_when_there_is_one() {
        let w = world("");
        let memory = crate::testing::FakeMemory::default();
        memory.push("open_loop", "Send the signed lease back to the landlord", 0.7, NIGHT - 86400.0);
        memory.push("fact", "The user moved to Bandung in March", 0.7, NIGHT - 3.0 * 86400.0);
        memory.push("fact", "An old fact from last year", 0.7, NIGHT - 400.0 * 86400.0);
        memory.push("lesson", "Ask before renaming shared folders", 0.7, NIGHT - 86400.0);
        let home = w.home.clone().with_memory(Some(std::sync::Arc::new(memory)));
        let material = gather_material(&home, &w.sources, NIGHT);
        let section = |name: &str| material.iter().find(|(n, _)| n == name).map(|(_, l)| l.clone());
        assert_eq!(section("open loops").unwrap(), vec!["Send the signed lease back to the landlord"]);
        assert_eq!(section("facts").unwrap(), vec!["The user moved to Bandung in March"]);
        assert_eq!(section("lessons").unwrap(), vec!["Ask before renaming shared folders"]);
    }
}
