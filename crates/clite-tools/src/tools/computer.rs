//! The `computer` tool: look at and drive the screen of the machine clite-rust runs on.
//!
//! Off unless `tools.computer.enabled: true`. Looking (`screenshot`, `cursor_position`) and
//! `wait` run without asking. Every input (`move`, `click`, `double_click`, `drag`, `type`,
//! `key`, `scroll`) goes through the approval gate as input to the screen
//! ([`crate::gate::check_input_action`]): plan mode refuses it, normal mode asks, and auto mode
//! asks the user too instead of letting the reviewer decide. Typing into a password prompt is
//! refused. Sessions that come in through a messaging gateway (Telegram, Discord, ...) may only
//! look, unless `tools.computer.allow_remote: true`.
//!
//! Coordinates are pixels of the last screenshot's picture, which is the screen shrunk to fit
//! `tools.computer.max_width` x `tools.computer.max_height`; the tool maps them to the screen.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clite_computer::{
    Button, Display, Input, Point, Scale, ScrollDirection, Size, drag_inputs, parse_combo, screenshot,
};
use clite_core::{Config, Tool, ToolContext};
use serde_json::{Value, json};

use crate::gate::DangerMatch;
use crate::guard;
use crate::util::{arg_nonempty, arg_str, error, error_with};

pub const NAME: &str = "computer";
/// The pattern key a yes to screen input is remembered under for the session.
pub const INPUT_KEY: &str = "computer_input";
/// Platforms whose user sits at this machine. Every other platform is remote.
pub const LOCAL_PLATFORMS: &[&str] = &["cli", "tui", "desktop"];
pub const DEFAULT_MAX_WIDTH: u64 = 1280;
pub const DEFAULT_MAX_HEIGHT: u64 = 800;
/// Longest `wait`, in seconds.
pub const MAX_WAIT_SECONDS: f64 = 30.0;
/// Most characters one `type` sends.
pub const MAX_TYPE_CHARS: usize = 5000;
/// Most notches one `scroll` turns.
pub const MAX_SCROLL: u32 = 50;
/// Screenshots kept in the home; older ones are removed.
pub const KEEP_SCREENSHOTS: usize = 20;

mod watch;

const INPUT_ACTIONS: &[&str] = &["move", "click", "double_click", "drag", "type", "key", "scroll"];

/// Whether the computer tool is switched on in `config`.
pub fn enabled(config: &Config) -> bool {
    config.get_bool("tools.computer.enabled", false)
}

/// Whether sessions from a messaging gateway may send input.
pub fn allow_remote(config: &Config) -> bool {
    config.get_bool("tools.computer.allow_remote", false)
}

/// Whether `platform` is a session at this machine.
pub fn is_local(platform: &str) -> bool {
    LOCAL_PLATFORMS.contains(&platform)
}

/// For `doctor`: the screen backend this machine would use, or why there is none.
pub fn backend_status() -> Result<String, String> {
    let display = clite_computer::native().map_err(|e| e.to_string())?;
    let size = display.screen_size().map_err(|e| e.to_string())?;
    Ok(format!("{} backend, screen {}x{}", display.name(), size.width, size.height))
}

pub(crate) fn picture_limit(config: &Config) -> Size {
    let side = |key: &str, default: u64| config.get_u64(key).unwrap_or(default).min(u32::MAX as u64) as u32;
    Size::new(
        side("tools.computer.max_width", DEFAULT_MAX_WIDTH),
        side("tools.computer.max_height", DEFAULT_MAX_HEIGHT),
    )
}

/// The `computer` tool, on the native backend or on a given display (tests).
pub struct ComputerTool {
    display: Option<Arc<dyn Display>>,
}

impl ComputerTool {
    /// The tool on this machine's screen (the native backend, when compiled in).
    pub fn native() -> Self {
        ComputerTool { display: None }
    }

    /// The tool on `display`.
    pub fn with_display(display: Arc<dyn Display>) -> Self {
        ComputerTool { display: Some(display) }
    }

    fn display(&self) -> Result<Arc<dyn Display>, String> {
        match &self.display {
            Some(d) => Ok(d.clone()),
            None => clite_computer::native().map_err(|e| e.to_string()),
        }
    }
}

/// An integer coordinate argument: `None` when missing, `Err` when it is not a number.
fn coordinate(args: &Value, key: &str) -> Result<Option<i32>, String> {
    let bad = || format!("{key} must be a whole number of pixels");
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n.as_f64().ok_or_else(bad)?;
            if !v.is_finite() || v.abs() > 1_000_000.0 {
                return Err(bad());
            }
            Ok(Some(v.round() as i32))
        }
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => s.trim().parse::<f64>().map(|v| Some(v.round() as i32)).map_err(|_| bad()),
        Some(_) => Err(bad()),
    }
}

/// A point from `x_key`/`y_key`: both or neither.
fn point(args: &Value, x_key: &str, y_key: &str) -> Result<Option<Point>, String> {
    match (coordinate(args, x_key)?, coordinate(args, y_key)?) {
        (Some(x), Some(y)) => Ok(Some(Point::new(x, y))),
        (None, None) => Ok(None),
        _ => Err(format!("give both {x_key} and {y_key}, or neither")),
    }
}

fn number(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => {
            s.trim().parse::<f64>().map(Some).map_err(|_| format!("{key} must be a number"))
        }
        Some(_) => Err(format!("{key} must be a number")),
    }
}

/// One input action, read and mapped to the screen, ready for the gate.
struct Plan {
    inputs: Vec<Input>,
    /// What the approval card shows.
    action_text: String,
    /// Typed text: checked against the focused window first.
    types: bool,
}

/// Read an input action's arguments. Coordinates are picture pixels, mapped with `scale`.
fn plan_input(action: &str, args: &Value, scale: &Scale, cursor: Point) -> Result<Plan, String> {
    let at = |p: Option<Point>| -> Result<Option<Point>, String> {
        p.map(|p| scale.to_screen(p).map_err(|e| e.to_string())).transpose()
    };
    let where_text = |p: Option<Point>, picture: Option<Point>| match (p, picture) {
        (Some(_), Some(pic)) => format!(" at ({}, {})", pic.x, pic.y),
        _ => " where the pointer is".to_string(),
    };
    let picture = point(args, "x", "y")?;
    let target = at(picture)?;
    let mut inputs = Vec::new();
    let mut types = false;
    let action_text = match action {
        "move" => {
            let target = target.ok_or("move needs x and y")?;
            let pic = picture.unwrap_or_default();
            inputs.push(Input::MoveTo(target));
            format!("move the pointer to ({}, {})", pic.x, pic.y)
        }
        "click" | "double_click" => {
            let button = match arg_str(args, "button") {
                None => Button::Left,
                Some(b) => Button::parse(&b)
                    .ok_or_else(|| format!("unknown button {b:?}; use left, right or middle"))?,
            };
            let count = if action == "double_click" { 2 } else { 1 };
            if let Some(t) = target {
                inputs.push(Input::MoveTo(t));
            }
            inputs.push(Input::Click { button, count });
            format!(
                "{}{} click{}",
                if count == 2 { "double " } else { "" },
                button.as_str(),
                where_text(target, picture)
            )
        }
        "drag" => {
            let to_pic = picture.ok_or("drag needs x and y (where to drop)")?;
            let to = target.expect("mapped with the picture point");
            let from_pic = point(args, "from_x", "from_y")?;
            let from = match at(from_pic)? {
                Some(p) => p,
                None => cursor,
            };
            let from_shown = from_pic.unwrap_or_else(|| scale.to_image(cursor));
            inputs.extend(drag_inputs(from, to));
            format!("drag from ({}, {}) to ({}, {})", from_shown.x, from_shown.y, to_pic.x, to_pic.y)
        }
        "type" => {
            let text = arg_str(args, "text").unwrap_or_default();
            if text.is_empty() {
                return Err("type needs text".into());
            }
            let count = text.chars().count();
            if count > MAX_TYPE_CHARS {
                return Err(format!("text is {count} characters; type at most {MAX_TYPE_CHARS} at a time"));
            }
            types = true;
            if let Some(t) = target {
                inputs.push(Input::MoveTo(t));
                inputs.push(Input::Click { button: Button::Left, count: 1 });
            }
            let shown: String = text.chars().take(200).collect();
            let more = if count > 200 { format!(" ... ({count} characters)") } else { String::new() };
            inputs.push(Input::Text(text));
            format!(
                "type {shown:?}{more}{}",
                if target.is_some() { where_text(target, picture) } else { String::new() }
            )
        }
        "key" => {
            let text = arg_nonempty(args, "key")
                .or_else(|| arg_nonempty(args, "text"))
                .ok_or("key needs key, e.g. Enter or ctrl+c")?;
            let combo = parse_combo(&text)?;
            let shown = combo.to_string();
            inputs.push(Input::Keys(combo));
            format!("press {shown}")
        }
        "scroll" => {
            let direction = match arg_str(args, "direction") {
                None => ScrollDirection::Down,
                Some(d) => ScrollDirection::parse(&d)
                    .ok_or_else(|| format!("unknown direction {d:?}; use up, down, left or right"))?,
            };
            let amount = number(args, "amount")?.map(|a| a.round()).unwrap_or(3.0);
            if !(1.0..=MAX_SCROLL as f64).contains(&amount) {
                return Err(format!("amount must be between 1 and {MAX_SCROLL}"));
            }
            let amount = amount as u32;
            if let Some(t) = target {
                inputs.push(Input::MoveTo(t));
            }
            inputs.push(Input::Scroll { direction, amount });
            format!("scroll {} by {amount}{}", direction.as_str(), where_text(target, picture))
        }
        other => return Err(format!("unknown action {other:?}")),
    };
    Ok(Plan { inputs, action_text, types })
}

/// Run blocking display work off the runtime, stopping early when the run is interrupted.
async fn blocking<T: Send + 'static>(
    ctx: &ToolContext,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let task = tokio::task::spawn_blocking(work);
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err("interrupted".into()),
        joined = task => joined.map_err(|e| format!("the display call failed: {e}"))?,
    }
}

fn screenshot_folder(ctx: &ToolContext) -> PathBuf {
    ctx.paths.home.join("computer").join("screenshots")
}

/// Remove all but the newest `keep` screenshots.
fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut shots: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("shot-") && n.ends_with(".png"))
        })
        .collect();
    shots.sort();
    let excess = shots.len().saturating_sub(keep);
    for old in shots.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
}

fn point_json(p: Point) -> Value {
    json!({"x": p.x, "y": p.y})
}

async fn take_screenshot(display: Arc<dyn Display>, ctx: &ToolContext) -> Result<Value, String> {
    let limit = picture_limit(&ctx.config);
    let (shot, cursor, name) = blocking(ctx, move || {
        let shot = screenshot(display.as_ref(), limit).map_err(|e| e.to_string())?;
        let cursor = display.cursor_position().ok();
        Ok((shot, cursor, display.name().to_string()))
    })
    .await?;
    let folder = screenshot_folder(ctx);
    std::fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    let path = folder.join(format!("shot-{}.png", chrono::Utc::now().format("%Y%m%dT%H%M%S%.3f")));
    std::fs::write(&path, &shot.png).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    prune(&folder, KEEP_SCREENSHOTS);
    let scale = shot.scale;
    let mut out = json!({
        "path": path.display().to_string(),
        "width": scale.image.width,
        "height": scale.image.height,
        "screen": {"width": scale.screen.width, "height": scale.screen.height},
        "backend": name,
        "note": "Coordinates for move, click, drag and scroll are pixels of this picture. Pass the path \
                 to vision_analyze to look at it.",
    });
    if let Some(cursor) = cursor {
        out["cursor"] = point_json(scale.to_image(cursor));
    }
    Ok(out)
}

#[async_trait]
impl Tool for ComputerTool {
    fn name(&self) -> &str {
        NAME
    }
    fn toolset(&self) -> &str {
        "computer"
    }
    fn description(&self) -> &str {
        "See and control this computer's screen. Actions: 'screenshot' (saves a PNG of the screen and \
         returns its path and size; pass the path to vision_analyze to look at it), 'cursor_position', \
         'move' (x, y), 'click' and 'double_click' (optional x, y, button), 'drag' (from_x, from_y, x, y), \
         'type' (text; optional x, y to click first), 'key' (key, e.g. Enter, ctrl+c, alt+F4), 'scroll' \
         (direction, amount, optional x, y), 'wait' (seconds). Coordinates are pixels of the last \
         screenshot. Take a screenshot before acting and after, to see what happened. Every input asks \
         the user first. Never type passwords. To learn a task by watching the user do it once: \
         'watch_start' (task, optional interval seconds, max_minutes; asks the user, records the screen while \
         they work, never password fields), 'watch_status', 'watch_stop' (returns the steps seen, their \
         pictures and a draft skill to finish and save with skill_manage)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["screenshot", "cursor_position", "move", "click", "double_click", "drag", "type", "key", "scroll", "wait", "watch_start", "watch_status", "watch_stop"],
                },
                "x": {"type": "integer", "description": "Horizontal pixel in the screenshot (0 = left edge)."},
                "y": {"type": "integer", "description": "Vertical pixel in the screenshot (0 = top edge)."},
                "from_x": {"type": "integer", "description": "For drag: where to start (default: the pointer)."},
                "from_y": {"type": "integer", "description": "For drag: where to start (default: the pointer)."},
                "button": {"type": "string", "enum": ["left", "right", "middle"], "description": "For click and double_click (default left)."},
                "text": {"type": "string", "description": "For type: the text to type."},
                "key": {"type": "string", "description": "For key: one key or combination, e.g. Enter, Tab, ctrl+shift+t, super."},
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"], "description": "For scroll (default down)."},
                "amount": {"type": "integer", "description": "For scroll: notches to turn (default 3, at most 50)."},
                "seconds": {"type": "number", "description": "For wait: how long (default 1, at most 30)."},
                "task": {"type": "string", "description": "For watch_start: what the user is about to show, in their words."},
                "interval": {"type": "number", "description": "For watch_start: seconds between looks (default 1)."},
                "max_minutes": {"type": "number", "description": "For watch_start: stop after this long (default 10, at most 30)."},
            },
            "required": ["action"],
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        enabled(config)
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        if !enabled(&ctx.config) {
            return error("the computer tool is off; the user turns it on with tools.computer.enabled: true");
        }
        let action = arg_nonempty(&args, "action").unwrap_or_default().trim().to_ascii_lowercase();
        match action.as_str() {
            "wait" => {
                let seconds = match number(&args, "seconds") {
                    Ok(s) => s.unwrap_or(1.0),
                    Err(e) => return error(e),
                };
                if !seconds.is_finite() || seconds < 0.0 {
                    return error("seconds must be a positive number");
                }
                let seconds = seconds.min(MAX_WAIT_SECONDS);
                tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => return error("interrupted"),
                    _ = tokio::time::sleep(Duration::from_secs_f64(seconds)) => {}
                }
                return json!({"waited_seconds": seconds}).to_string();
            }
            "" => return error("action is required"),
            "watch_status" => return watch::status(ctx),
            "watch_stop" => return watch::stop(ctx).await,
            _ => {}
        }
        let display = match self.display() {
            Ok(d) => d,
            Err(e) => return error(format!("no screen to use: {e}")),
        };
        match action.as_str() {
            "screenshot" => match take_screenshot(display, ctx).await {
                Ok(v) => v.to_string(),
                Err(e) => error(format!("screenshot failed: {e}")),
            },
            "cursor_position" => {
                let limit = picture_limit(&ctx.config);
                let read = blocking(ctx, move || {
                    let screen = display.screen_size().map_err(|e| e.to_string())?;
                    let cursor = display.cursor_position().map_err(|e| e.to_string())?;
                    Ok(Scale::fit(screen, limit).to_image(cursor))
                })
                .await;
                match read {
                    Ok(p) => point_json(p).to_string(),
                    Err(e) => error(format!("cursor_position failed: {e}")),
                }
            }
            a if INPUT_ACTIONS.contains(&a) => run_input(a, &args, display, ctx).await,
            "watch_start" => watch::start(display, &args, ctx).await,
            other => error(format!(
                "unknown action {other:?}; use screenshot, cursor_position, move, click, double_click, drag, \
                 type, key, scroll, wait, watch_start, watch_status or watch_stop"
            )),
        }
    }
}

/// Why typing now would go into a password prompt, if it would.
async fn password_refusal(display: &Arc<dyn Display>, ctx: &ToolContext) -> Option<String> {
    let display = display.clone();
    let focus = blocking(ctx, move || display.focus().map_err(|e| e.to_string())).await.ok()?;
    focus
        .password_reason()
        .map(|why| format!("Refused: {why}. Do not type passwords; ask the user to type it themselves."))
}

async fn run_input(action: &str, args: &Value, display: Arc<dyn Display>, ctx: &ToolContext) -> String {
    if !is_local(&ctx.platform) && !allow_remote(&ctx.config) {
        return error_with(
            format!(
                "Refused: this session comes from {}, and input to the screen from a remote session is off. \
                 You may take screenshots; the owner allows input with tools.computer.allow_remote: true.",
                if ctx.platform.is_empty() { "an unknown platform" } else { ctx.platform.as_str() }
            ),
            json!({"status": "blocked"}),
        );
    }
    let limit = picture_limit(&ctx.config);
    let measured = {
        let display = display.clone();
        blocking(ctx, move || {
            let screen = display.screen_size().map_err(|e| e.to_string())?;
            let cursor = display.cursor_position().unwrap_or_default();
            Ok((Scale::fit(screen, limit), cursor))
        })
        .await
    };
    let (scale, cursor) = match measured {
        Ok(v) => v,
        Err(e) => return error(format!("{action} failed: {e}")),
    };
    let plan = match plan_input(action, args, &scale, cursor) {
        Ok(p) => p,
        Err(e) => return error(e),
    };
    if plan.types
        && let Some(refusal) = password_refusal(&display, ctx).await
    {
        return error_with(refusal, json!({"status": "blocked"}));
    }
    let matches = vec![DangerMatch {
        key: INPUT_KEY.into(),
        description: "it controls the mouse or keyboard of this computer".into(),
    }];
    let card = format!("{} on the screen ({})", plan.action_text, display.name());
    let decision = guard::check_input(&card, NAME, matches, ctx).await;
    if !decision.approved {
        return error_with(decision.reason, json!({"status": "blocked"}));
    }
    // The focus may have moved while the user was deciding.
    if plan.types
        && let Some(refusal) = password_refusal(&display, ctx).await
    {
        return error_with(refusal, json!({"status": "blocked"}));
    }
    let inputs = plan.inputs;
    let done = {
        let display = display.clone();
        blocking(ctx, move || {
            for input in &inputs {
                display.input(input).map_err(|e| e.to_string())?;
            }
            Ok(display.cursor_position().ok())
        })
        .await
    };
    match done {
        Ok(cursor) => {
            let mut out = json!({"ok": true, "action": action, "done": plan.action_text});
            if let Some(c) = cursor {
                out["cursor"] = point_json(scale.to_image(c));
            }
            out.to_string()
        }
        Err(e) => error(format!("{action} failed: {e}")),
    }
}

#[cfg(test)]
mod tests;
