//! `computer` actions `watch_start`, `watch_status` and `watch_stop`: watch the user do a task
//! once, then turn what was seen into a skill (learning from a demonstration).
//!
//! `watch_start` asks the user first, every time (the screen is recorded while they work), and
//! only a session at this machine may start it: someone writing from a messaging app is not
//! sitting at the screen to show anything, and unattended runs (cron) have no one there.
//!
//! While it runs, a background task looks every `interval` seconds and keeps the moments a
//! [`clite_computer::demo::Recorder`] picks, each with a picture shrunk like a screenshot and a
//! ring drawn where the pointer was. A
//! password field is never captured. It stops at `watch_stop`, after `max_minutes`, or at
//! [`MAX_MOMENTS`] moments. The result is kept in `<home>/computer/demos/<id>/` (`demo.json`
//! and the pictures); the newest [`KEEP_DEMOS`] demonstrations are kept.
//!
//! `watch_stop` answers the moments as lines, the pictures' paths, and a draft SKILL.md built
//! from the timeline. The model looks at the pictures (`vision_analyze`), asks the user what it
//! cannot see (which values change from one run to the next), and saves the skill with
//! `skill_manage`, whose scanner checks it like any other skill.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clite_computer::demo::{Moment, Recorder, Sample, Why, mark_pointer, moment_line};
use clite_computer::{Display, Size};
use clite_core::{CancellationToken, ToolContext};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::{NAME, is_local, number, picture_limit};
use crate::gate::DangerMatch;
use crate::guard;
use crate::util::{arg_str, error, error_with};

/// The pattern key the approval of a recording is asked under.
pub const WATCH_KEY: &str = "computer_watch";
pub const DEFAULT_INTERVAL: f64 = 1.0;
pub const MIN_INTERVAL: f64 = 0.25;
pub const MAX_INTERVAL: f64 = 10.0;
pub const DEFAULT_MINUTES: f64 = 10.0;
pub const MAX_MINUTES: f64 = 30.0;
/// Moments one demonstration keeps at most.
pub const MAX_MOMENTS: usize = 60;
/// Demonstrations kept in the home; older ones are removed.
pub const KEEP_DEMOS: usize = 5;
/// Looks that may fail in a row before the recording gives up.
const MAX_FAILURES: usize = 5;

/// A moment and the picture kept with it.
#[derive(Debug, Clone)]
struct Kept {
    moment: Moment,
    picture: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct Progress {
    kept: Vec<Kept>,
    /// Why it stopped, once it has.
    ended: Option<String>,
    looks: usize,
}

struct Info {
    id: String,
    task: String,
    dir: PathBuf,
    started_at: f64,
    progress: Arc<Mutex<Progress>>,
}

struct Recording {
    info: Info,
    stop: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

/// One recording per home at a time (the key is the home directory).
static ACTIVE: Lazy<Mutex<HashMap<PathBuf, Recording>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn demos_dir(ctx: &ToolContext) -> PathBuf {
    ctx.paths.home.join("computer").join("demos")
}

fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Remove all but the newest `keep` demonstration folders.
fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut demos: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("demo-"))
        })
        .collect();
    demos.sort();
    let excess = demos.len().saturating_sub(keep);
    for old in demos.into_iter().take(excess) {
        let _ = std::fs::remove_dir_all(old);
    }
}

fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `watch_start`: ask the user, then record in the background.
pub(super) async fn start(display: Arc<dyn Display>, args: &Value, ctx: &ToolContext) -> String {
    if !is_local(&ctx.platform) {
        return error_with(
            format!(
                "Refused: watching the screen needs the user at this computer, and this session comes from {}. \
                 Ask them to start it from the terminal or desktop app.",
                if ctx.platform.is_empty() { "an unknown platform" } else { ctx.platform.as_str() }
            ),
            json!({"status": "blocked"}),
        );
    }
    let home = ctx.paths.home.clone();
    if let Some(active) = ACTIVE.lock().unwrap().get(&home) {
        return error(format!(
            "already watching ({:?}, started {:.0} s ago); stop it with watch_stop first",
            active.info.task,
            unix_now() - active.info.started_at
        ));
    }
    let task = arg_str(args, "task").map(|t| clip(t.trim(), 300)).unwrap_or_default();
    let interval = match number(args, "interval") {
        Ok(v) => v.unwrap_or(DEFAULT_INTERVAL),
        Err(e) => return error(e),
    };
    let minutes = match number(args, "max_minutes") {
        Ok(v) => v.unwrap_or(DEFAULT_MINUTES),
        Err(e) => return error(e),
    };
    if !interval.is_finite() || !minutes.is_finite() || minutes <= 0.0 {
        return error("interval and max_minutes must be positive numbers");
    }
    let interval = interval.clamp(MIN_INTERVAL, MAX_INTERVAL);
    let minutes = minutes.min(MAX_MINUTES);
    let card = format!(
        "watch the screen while you work{} for up to {minutes:.0} minutes, keeping pictures of each step \
         (never of password fields) to learn it as a skill",
        if task.is_empty() { String::new() } else { format!(" on {task:?}") }
    );
    let matches = vec![DangerMatch {
        key: WATCH_KEY.into(),
        description: "it records what is on this computer's screen while you work".into(),
    }];
    let decision = guard::check_action(&card, NAME, matches, true, ctx).await;
    if !decision.approved {
        return error_with(decision.reason, json!({"status": "blocked"}));
    }
    let id = format!("demo-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S%.3f"));
    let dir = demos_dir(ctx).join(&id);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return error(format!("cannot create {}: {e}", dir.display()));
    }
    prune(&demos_dir(ctx), KEEP_DEMOS);
    let progress = Arc::new(Mutex::new(Progress::default()));
    let stop = CancellationToken::new();
    let limit = picture_limit(&ctx.config);
    let started_at = unix_now();
    let handle = tokio::spawn(record(
        display,
        dir.clone(),
        Duration::from_secs_f64(interval),
        Duration::from_secs_f64(minutes * 60.0),
        limit,
        progress.clone(),
        stop.clone(),
    ));
    let answer = json!({
        "ok": true,
        "id": id,
        "watching": true,
        "interval_seconds": interval,
        "max_minutes": minutes,
        "note": "Tell the user to do the task now, the way they always do it, and to tell you when they are \
                 done; then call watch_stop. Do not use the screen yourself meanwhile.",
    });
    let info = Info { id, task, dir, started_at, progress };
    ACTIVE.lock().unwrap().insert(home, Recording { info, stop, handle });
    answer.to_string()
}

/// The background loop: look, keep moments, until stopped or out of time.
async fn record(
    display: Arc<dyn Display>,
    dir: PathBuf,
    interval: Duration,
    limit_time: Duration,
    picture_max: Size,
    progress: Arc<Mutex<Progress>>,
    stop: CancellationToken,
) {
    let started = Instant::now();
    let mut recorder = Recorder::default();
    let screen = {
        let display = display.clone();
        tokio::task::spawn_blocking(move || display.screen_size()).await.ok().and_then(Result::ok)
    };
    let mut failures = 0usize;
    let ended = loop {
        let at = started.elapsed().as_secs_f64();
        let looked = {
            let display = display.clone();
            tokio::task::spawn_blocking(move || Sample::take(display.as_ref(), at)).await
        };
        match looked {
            Ok(Ok((sample, frame))) => {
                failures = 0;
                progress.lock().unwrap().looks += 1;
                if let Some(moment) = recorder.feed(&sample) {
                    let mut kept = Kept { moment, picture: None };
                    if kept.moment.picture
                        && let Some(mut frame) = frame
                    {
                        let n = progress.lock().unwrap().kept.len() + 1;
                        let path = dir.join(format!("{n:02}-{}.png", kept.moment.why.as_str()));
                        let cursor = kept.moment.cursor;
                        let encoded = tokio::task::spawn_blocking(move || {
                            if let Some(screen) = screen {
                                mark_pointer(&mut frame, cursor, screen);
                            }
                            clite_computer::picture_of(frame, picture_max)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok);
                        if let Some(png) = encoded
                            && std::fs::write(&path, png).is_ok()
                        {
                            kept.picture = Some(path);
                        }
                    }
                    let mut p = progress.lock().unwrap();
                    p.kept.push(kept);
                    if p.kept.len() >= MAX_MOMENTS {
                        break format!("stopped at {MAX_MOMENTS} steps");
                    }
                }
            }
            Ok(Err(e)) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    break format!("the screen could not be read: {e}");
                }
            }
            Err(e) => break format!("the recording failed: {e}"),
        }
        if started.elapsed() >= limit_time {
            break format!("stopped after {:.0} minutes", limit_time.as_secs_f64() / 60.0);
        }
        tokio::select! {
            _ = stop.cancelled() => break "stopped by watch_stop".to_string(),
            _ = tokio::time::sleep(interval) => {}
        }
    };
    progress.lock().unwrap().ended = Some(ended);
}

fn steps_json(kept: &[Kept]) -> Vec<Value> {
    kept.iter()
        .map(|k| {
            let mut step = json!({
                "at_seconds": (k.moment.at * 10.0).round() / 10.0,
                "what": k.moment.why.as_str(),
                "app": k.moment.app,
                "window": k.moment.title,
                "line": moment_line(&k.moment),
            });
            if let Some(p) = &k.picture {
                step["picture"] = json!(p.display().to_string());
            }
            step
        })
        .collect()
}

/// A SKILL.md to start from: the timeline as numbered steps, with the parts only the model
/// (looking at the pictures) and the user can fill in marked.
fn draft_skill(task: &str, kept: &[Kept]) -> String {
    let title = if task.trim().is_empty() { "the task the user demonstrated" } else { task.trim() };
    let mut apps: Vec<&str> = Vec::new();
    for k in kept {
        if !k.moment.app.is_empty() && !apps.contains(&k.moment.app.as_str()) {
            apps.push(&k.moment.app);
        }
    }
    let mut lines = vec![
        "---".to_string(),
        "name: <short-name-with-hyphens>".to_string(),
        format!("description: How the user does {title}, learned by watching them do it once."),
        "---".to_string(),
        String::new(),
        format!("# {title}"),
        String::new(),
        "## When to use".to_string(),
        String::new(),
        "<when the user asks for this; what they will say>".to_string(),
        String::new(),
        "## Inputs".to_string(),
        String::new(),
        "<the values that change from one run to the next (ask the user which ones do)>".to_string(),
        String::new(),
        "## Steps".to_string(),
        String::new(),
    ];
    if !apps.is_empty() {
        lines.insert(lines.len() - 2, format!("Apps: {}.\n", apps.join(", ")));
    }
    let mut n = 0;
    for k in kept {
        let place = match (k.moment.app.as_str(), k.moment.title.as_str()) {
            ("", "") => "the screen".to_string(),
            (app, "") => app.to_string(),
            ("", title) => format!("\"{title}\""),
            (app, title) => format!("{app}, \"{title}\""),
        };
        let line = match k.moment.why {
            Why::Start => format!("Start in {place}. <what is on screen>"),
            Why::Window => format!("Go to {place}. <how: menu, link, shortcut>"),
            Why::Screen => format!("In {place}: <what was done; what appeared>"),
            Why::Pointer => format!("In {place}: <what was clicked here>"),
            Why::Password => format!("The user signs in to {place} themselves. Never type the password."),
        };
        n += 1;
        lines.push(format!("{n}. {line}"));
    }
    lines.extend([
        String::new(),
        "## Check".to_string(),
        String::new(),
        "<how to tell it worked: what the screen shows at the end>".to_string(),
    ]);
    lines.join("\n")
}

fn report(r: &Info, waited: bool) -> Value {
    let p = r.progress.lock().unwrap();
    let mut out = json!({
        "id": r.id,
        "task": r.task,
        "folder": r.dir.display().to_string(),
        "seconds": (unix_now() - r.started_at).round(),
        "looks": p.looks,
        "steps": p.kept.len(),
        "watching": p.ended.is_none() && !waited,
    });
    if let Some(ended) = &p.ended {
        out["ended"] = json!(ended);
    }
    out
}

/// `watch_status`: whether a recording runs, and how far it got.
pub(super) fn status(ctx: &ToolContext) -> String {
    match ACTIVE.lock().unwrap().get(&ctx.paths.home) {
        Some(r) => report(&r.info, false).to_string(),
        None => json!({"watching": false}).to_string(),
    }
}

/// `watch_stop`: end the recording and hand over what was seen.
pub(super) async fn stop(ctx: &ToolContext) -> String {
    let Some(recording) = ACTIVE.lock().unwrap().remove(&ctx.paths.home) else {
        return error("nothing is being watched; start with watch_start");
    };
    recording.stop.cancel();
    let _ = recording.handle.await;
    let r = recording.info;
    let kept = r.progress.lock().unwrap().kept.clone();
    let steps = steps_json(&kept);
    let mut out = report(&r, true);
    out["timeline"] = json!(kept.iter().map(|k| moment_line(&k.moment)).collect::<Vec<_>>().join("\n"));
    out["moments"] = json!(steps);
    let saved =
        json!({"task": r.task, "started_at": r.started_at, "moments": steps, "ended": out.get("ended")});
    let _ = std::fs::write(r.dir.join("demo.json"), serde_json::to_vec_pretty(&saved).unwrap_or_default());
    if kept.len() <= 1 {
        out["note"] = json!(
            "Almost nothing changed on the screen. Ask the user whether they did the task, and offer to watch again."
        );
        return out.to_string();
    }
    out["draft_skill"] = json!(draft_skill(&r.task, &kept));
    out["note"] = json!(
        "Turn this into a skill: look at the pictures with vision_analyze (a few at a time, in order) to see \
         what the user did at each step (the magenta ring in each picture is where the pointer was); fill in the draft (name, when to use, inputs, each step in words a \
         later run can follow, how to check it worked); ask the user what the pictures do not show, above all \
         which values change each time. Show them the skill, then save it with skill_manage (action create). \
         Never put a password or what was typed into a password field in it."
    );
    out.to_string()
}
