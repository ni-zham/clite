//! The status bar as pure functions.
//!
//! One line, read left to right: model, what the agent is doing (and for how long), the
//! permission mode (unless normal), context use, the last turn's tokens and how much of its prompt came from the
//! provider's cache, its time to first token and total time, the subagents at work, the
//! session's title and the working directory. A narrow terminal sheds the least useful
//! details first, then shortens the rest; when the required fields cannot share one row, the
//! bar takes two (who above, metrics below).

use std::time::Duration;

use crate::glyphs;
use crate::text::{truncate, truncate_with, width};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusState {
    pub model: String,
    pub provider: String,
    pub cwd: String,
    pub home: String,
    pub busy: bool,
    /// The permission mode (`normal`, `accept-edits`, `plan`, `auto`, `bypass`).
    pub mode: String,
    /// What the agent is doing ("thinking", "running terminal", "retrying"…).
    pub activity: String,
    pub context_used: u64,
    pub context_total: u64,
    pub session_id: String,
    pub title: String,
    /// The last (or running) turn's prompt tokens, cached or not.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// How long the running turn has run.
    pub elapsed: Option<Duration>,
    pub ttft: Option<Duration>,
    /// Wall time of the last finished turn.
    pub latency: Option<Duration>,
    pub agents_running: usize,
    pub agents_total: usize,
}

impl StatusState {
    pub fn usage_percent(&self) -> f64 {
        if self.context_total == 0 {
            return 0.0;
        }
        (self.context_used as f64 / self.context_total as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// What a piece means; the renderer picks the colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Model,
    Good,
    Warn,
    Bad,
    Busy,
    Muted,
    Agents,
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub tone: Tone,
    pub bold: bool,
}

fn p(text: impl Into<String>, tone: Tone) -> Piece {
    Piece { text: text.into(), tone, bold: false }
}
fn pb(text: impl Into<String>, tone: Tone) -> Piece {
    Piece { text: text.into(), tone, bold: true }
}

type Form = Vec<Piece>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Who,
    Metrics,
}

/// One segment in its forms, widest first. `ranks[i]` says how early the step from
/// `forms[i]` to `forms[i + 1]` is taken when the line is too wide: higher goes first. An
/// empty form drops the segment.
struct Segment {
    forms: Vec<Form>,
    ranks: Vec<u32>,
    group: Group,
}

pub const SEPARATOR: &str = " │ ";
const GAUGE_CELLS: usize = 8;
/// Steps ranked below this drop or cut a field the bar must always show. One line takes no
/// such step: a terminal too narrow for them on one row gets two rows instead.
const REQUIRED_RANK: u32 = 25;

/// 950, 12.3k, 1.2m.
pub fn compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        let v = (n as f64 / 100_000.0).round() / 10.0;
        return format!("{}m", trim_float(v));
    }
    if n >= 1_000 {
        let v = (n as f64 / 100.0).round() / 10.0;
        if v >= 1000.0 {
            return "1m".into();
        }
        return format!("{}k", trim_float(v));
    }
    n.to_string()
}

fn trim_float(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/// 820ms, 4.2s, 12s, 1m05s.
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis() as u64;
    if ms < 1000 {
        return format!("{ms}ms");
    }
    if ms < 10_000 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    if ms < 60_000 {
        return format!("{}s", (ms as f64 / 1000.0).round() as u64);
    }
    format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
}

/// 3s, 59s, 1m 05s, 1h 02m: the spinner line's elapsed time.
pub fn format_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn context_tone(percent: f64) -> Tone {
    if percent >= 85.0 {
        Tone::Bad
    } else if percent >= 60.0 {
        Tone::Warn
    } else {
        Tone::Good
    }
}

fn model_segment(s: &StatusState) -> Segment {
    let model = if s.model.is_empty() { "(no model)" } else { s.model.as_str() };
    let mark = p(format!("{} ", glyphs::MODEL), Tone::Model);
    let full = vec![mark.clone(), pb(model, Tone::Model)];
    let mut with_provider = full.clone();
    if !s.provider.is_empty() {
        with_provider.push(p(format!(" · {}", s.provider), Tone::Muted));
    }
    let short = vec![mark, pb(truncate(model, 18), Tone::Model)];
    Segment { forms: vec![with_provider, full, short], ranks: vec![80, 30], group: Group::Who }
}

fn activity_segment(s: &StatusState) -> Segment {
    if !s.busy {
        let label = if s.activity.is_empty() { "idle" } else { s.activity.as_str() };
        return Segment {
            forms: vec![vec![p(format!("{} ", glyphs::MARK), Tone::Good), p(label, Tone::Good)]],
            ranks: vec![],
            group: Group::Who,
        };
    }
    let label = if s.activity.is_empty() { "working" } else { s.activity.as_str() };
    let bare = vec![p(format!("{} ", glyphs::BUSY), Tone::Busy), pb(label, Tone::Busy)];
    let mut full = bare.clone();
    if let Some(e) = s.elapsed {
        full.push(p(format!(" {}", format_duration(e)), Tone::Busy));
    }
    let short = vec![p(format!("{} ", glyphs::BUSY), Tone::Busy), pb(truncate(label, 12), Tone::Busy)];
    Segment { forms: vec![full, bare, short], ranks: vec![42, 20], group: Group::Who }
}

fn mode_segment(s: &StatusState) -> Option<Segment> {
    let (long, short, tone) = match s.mode.as_str() {
        "accept-edits" => ("accept edits", "edits", Tone::Good),
        "plan" => ("plan", "plan", Tone::Warn),
        "auto" => ("auto", "auto", Tone::Model),
        "bypass" => ("bypass", "bypass", Tone::Bad),
        _ => return None,
    };
    let full = if s.mode == "bypass" {
        vec![pb(format!("{} {long}", glyphs::WARN), tone)]
    } else {
        vec![pb(format!("{long} ⇧⇥"), tone)]
    };
    Some(Segment { forms: vec![full, vec![pb(short, tone)]], ranks: vec![12], group: Group::Who })
}

fn context_segment(s: &StatusState) -> Segment {
    if s.context_total == 0 {
        return Segment {
            forms: vec![vec![p("ctx —", Tone::Muted)], vec![]],
            ranks: vec![5],
            group: Group::Metrics,
        };
    }
    let percent = s.usage_percent();
    let tone = context_tone(percent);
    let filled = ((percent / 100.0) * GAUGE_CELLS as f64).round() as usize;
    let filled = filled.min(GAUGE_CELLS);
    let label = p("ctx ", Tone::Muted);
    let share = pb(format!("{}%", percent.round() as u64), tone);
    let amount =
        p(format!(" {}/{}", compact_tokens(s.context_used), compact_tokens(s.context_total)), Tone::Muted);
    Segment {
        forms: vec![
            vec![
                label.clone(),
                p("▰".repeat(filled), tone),
                p("▱".repeat(GAUGE_CELLS - filled), Tone::Muted),
                p(" ", Tone::Plain),
                share.clone(),
                amount.clone(),
            ],
            vec![label.clone(), share.clone(), amount],
            vec![label, share],
            vec![],
        ],
        ranks: vec![70, 40, 5],
        group: Group::Metrics,
    }
}

fn token_segment(s: &StatusState) -> Segment {
    let i = compact_tokens(s.input_tokens);
    let o = compact_tokens(s.output_tokens);
    Segment {
        forms: vec![
            vec![
                p("in ", Tone::Muted),
                p(i.clone(), Tone::Plain),
                p(" · out ", Tone::Muted),
                p(o.clone(), Tone::Plain),
            ],
            vec![p("↑", Tone::Muted), p(i, Tone::Plain), p(" ↓", Tone::Muted), p(o, Tone::Plain)],
            vec![],
        ],
        ranks: vec![60, 9],
        group: Group::Metrics,
    }
}

/// The share of the last prompt served from the provider's cache; hidden when the provider
/// reported no caching at all.
fn cache_segment(s: &StatusState) -> Option<Segment> {
    if s.input_tokens == 0 || (s.cache_read_tokens == 0 && s.cache_write_tokens == 0) {
        return None;
    }
    let percent = ((s.cache_read_tokens as f64 / s.input_tokens as f64) * 100.0).round().min(100.0) as u64;
    let tone = if percent >= 50 { Tone::Good } else { Tone::Plain };
    Some(Segment {
        forms: vec![vec![p("cache ", Tone::Muted), p(format!("{percent}%"), tone)], vec![]],
        ranks: vec![45],
        group: Group::Metrics,
    })
}

fn latency_segment(s: &StatusState) -> Segment {
    let ttft = match (s.ttft, s.busy && s.elapsed.is_some()) {
        (Some(t), _) => format_duration(t),
        (None, true) => "…".into(),
        (None, false) => "—".into(),
    };
    let total = if s.busy { None } else { s.latency.map(format_duration) };
    let mut full = vec![p("ttft ", Tone::Muted), p(ttft.clone(), Tone::Plain)];
    let mut short = full.clone();
    if let Some(t) = total {
        full.push(p(" · total ", Tone::Muted));
        full.push(p(t.clone(), Tone::Plain));
        short.push(p("/", Tone::Muted));
        short.push(p(t, Tone::Plain));
    }
    Segment { forms: vec![full, short, vec![]], ranks: vec![55, 10], group: Group::Metrics }
}

fn agents_segment(s: &StatusState) -> Segment {
    let running = s.agents_running;
    let total = s.agents_total.max(running);
    let tone = if running > 0 { Tone::Agents } else { Tone::Muted };
    let count = if total > running { format!("{running}/{total}") } else { running.to_string() };
    let noun = if total == 1 && running <= 1 { "agent" } else { "agents" };
    let count_piece = Piece { text: count.clone(), tone, bold: running > 0 };
    Segment {
        forms: vec![
            vec![p(format!("{} ", glyphs::AGENTS), tone), count_piece, p(format!(" {noun}"), tone)],
            vec![p(format!("{}{count}", glyphs::AGENTS), tone)],
            vec![],
        ],
        ranks: vec![50, 8],
        group: Group::Metrics,
    }
}

fn optional(text: String, rank: u32, group: Group, tone: Tone) -> Option<Segment> {
    (!text.is_empty()).then(|| Segment { forms: vec![vec![p(text, tone)], vec![]], ranks: vec![rank], group })
}

/// `#` and the id's last 8 characters.
pub fn short_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    let start = chars.len().saturating_sub(8);
    chars[start..].iter().collect()
}

fn segments(s: &StatusState) -> Vec<Segment> {
    let cwd = if !s.home.is_empty() && s.cwd.starts_with(&s.home) {
        format!("~{}", &s.cwd[s.home.len()..])
    } else {
        s.cwd.clone()
    };
    let mut session = Vec::new();
    if !s.title.is_empty() {
        session.push(truncate(&s.title, 40));
    }
    if !s.session_id.is_empty() {
        session.push(format!("#{}", short_id(&s.session_id)));
    }
    [
        Some(model_segment(s)),
        // Before the activity, so a narrow bar cuts the activity label and never the marker.
        mode_segment(s),
        Some(activity_segment(s)),
        Some(context_segment(s)),
        Some(token_segment(s)),
        cache_segment(s),
        Some(latency_segment(s)),
        Some(agents_segment(s)),
        optional(session.join(" "), 95, Group::Who, Tone::Muted),
        optional(cwd, 100, Group::Who, Tone::Muted),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn form_width(form: &Form) -> usize {
    form.iter().map(|p| width(&p.text)).sum()
}

fn line_width(forms: &[&Form]) -> usize {
    let shown: Vec<&&Form> = forms.iter().filter(|f| !f.is_empty()).collect();
    shown.iter().map(|f| form_width(f)).sum::<usize>() + width(SEPARATOR) * shown.len().saturating_sub(1)
}

/// Shorten the segments in rank order (steps ranked `min_rank` and up) until they fit.
fn fit<'a>(all: &[&'a Segment], max: usize, min_rank: u32) -> (Vec<&'a Form>, bool) {
    let mut step = vec![0usize; all.len()];
    let current =
        |step: &[usize]| -> Vec<&'a Form> { all.iter().zip(step).map(|(s, i)| &s.forms[*i]).collect() };
    while line_width(&current(&step)) > max {
        let mut pick: Option<usize> = None;
        for (i, seg) in all.iter().enumerate() {
            if let Some(&rank) = seg.ranks.get(step[i])
                && rank >= min_rank
                && pick.is_none_or(|j| rank > all[j].ranks[step[j]])
            {
                pick = Some(i);
            }
        }
        match pick {
            Some(i) => step[i] += 1,
            None => break,
        }
    }
    let forms = current(&step);
    let fits = line_width(&forms) <= max;
    (forms, fits)
}

fn join(forms: &[&Form], max: usize) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for form in forms.iter().filter(|f| !f.is_empty()) {
        if !out.is_empty() {
            out.push(p(SEPARATOR, Tone::Muted));
        }
        out.extend(form.iter().cloned());
    }
    truncate_pieces(out, max)
}

fn truncate_pieces(pieces: Vec<Piece>, max: usize) -> Vec<Piece> {
    let total: usize = pieces.iter().map(|p| width(&p.text)).sum();
    if total <= max {
        return pieces;
    }
    let mut out = Vec::new();
    let mut left = max.saturating_sub(1);
    for piece in pieces {
        let w = width(&piece.text);
        if w <= left {
            left -= w;
            out.push(piece);
            continue;
        }
        if left > 0 {
            out.push(Piece { text: truncate_with(&piece.text, left, ""), ..piece });
        }
        break;
    }
    if max > 0 {
        out.push(p("…", Tone::Muted));
    }
    out
}

/// The status bar as rows of pieces that fit `max` columns.
pub fn status_lines(s: &StatusState, max: usize) -> Vec<Vec<Piece>> {
    let all = segments(s);
    let refs: Vec<&Segment> = all.iter().collect();
    let (forms, fits) = fit(&refs, max, REQUIRED_RANK);
    if fits {
        return vec![join(&forms, max)];
    }
    [Group::Who, Group::Metrics]
        .into_iter()
        .map(|g| {
            let row: Vec<&Segment> = all.iter().filter(|s| s.group == g).collect();
            let (forms, _) = fit(&row, max, 0);
            join(&forms, max)
        })
        .collect()
}

/// The status bar as plain text, one line per row.
pub fn format_status(s: &StatusState, max: usize) -> String {
    status_lines(s, max)
        .iter()
        .map(|row| row.iter().map(|p| p.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> StatusState {
        StatusState {
            model: "claude-sonnet-4".into(),
            provider: "anthropic".into(),
            cwd: "/home/me/project".into(),
            home: "/home/me".into(),
            context_used: 42_000,
            context_total: 200_000,
            session_id: "20261213_101500_abcdef12".into(),
            title: "Fix the parser".into(),
            input_tokens: 12_345,
            output_tokens: 678,
            ..Default::default()
        }
    }

    #[test]
    fn wide_shows_everything_on_one_row() {
        let out = format_status(&state(), 200);
        assert!(!out.contains('\n'));
        for part in [
            "claude-sonnet-4",
            "anthropic",
            "idle",
            "ctx",
            "21%",
            "12.3k",
            "678",
            "Fix the parser",
            "#abcdef12",
            "~/project",
        ] {
            assert!(out.contains(part), "{part} missing from {out}");
        }
    }

    #[test]
    fn narrow_drops_details_then_splits() {
        let s = state();
        for w in [20usize, 40, 60, 80, 100, 120] {
            let out = format_status(&s, w);
            for line in out.lines() {
                assert!(width(line) <= w, "{w}: {line:?}");
            }
            assert!(out.contains("claude"), "{w}: {out}");
        }
        let out = format_status(&s, 60);
        assert!(!out.contains("~/project"));
        // The context share is a required field: it survives on one of the rows.
        assert!(format_status(&s, 50).contains("21%"));
    }

    #[test]
    fn mode_and_busy() {
        let mut s = state();
        s.mode = "bypass".into();
        s.busy = true;
        s.activity = "running terminal".into();
        s.elapsed = Some(Duration::from_millis(4200));
        let out = format_status(&s, 200);
        assert!(out.contains("bypass"));
        assert!(out.contains("running terminal 4.2s"));
        let narrow = format_status(&s, 40);
        assert!(narrow.contains("bypass"), "{narrow}");
        s.mode = "plan".into();
        assert!(format_status(&s, 200).contains("plan"));
        s.mode = "normal".into();
        let out = format_status(&s, 200);
        assert!(!out.contains("normal") && !out.contains("plan"), "{out}");
    }

    #[test]
    fn an_empty_title_shows_only_the_id() {
        let mut s = state();
        s.title.clear();
        let out = format_status(&s, 200);
        assert!(out.contains("#abcdef12"));
        assert!(!out.contains("Fix the parser"));
    }

    #[test]
    fn numbers() {
        assert_eq!(compact_tokens(950), "950");
        assert_eq!(compact_tokens(12_345), "12.3k");
        assert_eq!(compact_tokens(2_000), "2k");
        assert_eq!(compact_tokens(1_250_000), "1.3m");
        assert_eq!(format_duration(Duration::from_millis(820)), "820ms");
        assert_eq!(format_duration(Duration::from_millis(4200)), "4.2s");
        assert_eq!(format_duration(Duration::from_millis(65_000)), "1m05s");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1m 05s");
    }
}
