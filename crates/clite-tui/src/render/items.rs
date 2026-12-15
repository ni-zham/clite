//! Transcript items as wrapped rows, cached per item revision and width.

use std::collections::HashMap;

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::app::transcript::{Item, ItemKind, Level, TodoLine, ToolItem, ToolState};
use crate::glyphs;
use crate::markdown;
use crate::text::{Seg, WLine, WrapMode, sanitize, width, wrap};
use crate::theme::Theme;

/// Most diff rows shown under a tool call.
const MAX_DIFF_ROWS: usize = 40;
/// Most rows of a reasoning block shown expanded.
const MAX_REASONING_ROWS: usize = 400;

/// Everything an item's rows depend on besides the item itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemCtx {
    pub width: usize,
    pub show_reasoning: bool,
    /// Spinner frame for running tools.
    pub frame: usize,
}

#[derive(Debug)]
struct Cached {
    rev: u64,
    show_reasoning: bool,
    lines: Vec<WLine>,
    /// Streaming answers: the settled prefix's byte length and its rows.
    settled: Option<(usize, Vec<WLine>)>,
}

/// Rows per item, kept between frames.
#[derive(Debug, Default)]
pub struct ItemCache {
    width: usize,
    map: HashMap<u64, Cached>,
}

impl ItemCache {
    /// The item's rows, computed only when the item or the width changed.
    pub fn lines<'a>(&'a mut self, item: &Item, ctx: ItemCtx, theme: &Theme) -> &'a [WLine] {
        if self.width != ctx.width {
            self.map.clear();
            self.width = ctx.width;
        }
        let volatile = matches!(&item.kind, ItemKind::Tool(t) if t.state == ToolState::Running)
            || matches!(&item.kind, ItemKind::Reasoning { streaming: true, .. });
        let fresh = match self.map.get(&item.id) {
            Some(c) => c.rev == item.rev && c.show_reasoning == ctx.show_reasoning && !volatile,
            None => false,
        };
        if !fresh {
            let previous = self.map.remove(&item.id);
            let cached = match &item.kind {
                ItemKind::Assistant { text, streaming: true } => {
                    streaming_answer(text, previous.and_then(|p| p.settled), ctx.width, theme, item.rev, ctx)
                }
                _ => Cached {
                    rev: item.rev,
                    show_reasoning: ctx.show_reasoning,
                    lines: item_lines(item, ctx, theme),
                    settled: None,
                },
            };
            self.map.insert(item.id, cached);
        }
        &self.map[&item.id].lines
    }

    /// Rows cached for an item (empty when it was never laid out).
    pub fn peek(&self, id: u64) -> &[WLine] {
        self.map.get(&id).map(|c| c.lines.as_slice()).unwrap_or(&[])
    }

    /// Forget items that are gone (after /new, /undo…).
    pub fn retain(&mut self, live: impl Fn(u64) -> bool) {
        self.map.retain(|id, _| live(*id));
    }
}

/// A streaming answer: the settled part (before the last blank line outside a fence) is
/// rendered once and reused while the tail grows.
fn streaming_answer(
    text: &str,
    previous: Option<(usize, Vec<WLine>)>,
    width: usize,
    theme: &Theme,
    rev: u64,
    ctx: ItemCtx,
) -> Cached {
    let split = markdown::settled_split(text);
    let body = width.saturating_sub(2).max(4);
    let settled_lines = match previous {
        Some((len, lines)) if len == split => lines,
        _ => {
            if split == 0 {
                Vec::new()
            } else {
                markdown::render(&text[..split], theme, body)
            }
        }
    };
    let mut rows = settled_lines.clone();
    let tail = markdown::render(&text[split..], theme, body);
    if !rows.is_empty() && !tail.is_empty() {
        rows.push(WLine::blank());
    }
    rows.extend(tail);
    let lines = gutter(rows, marker(theme.accent), theme);
    Cached { rev, show_reasoning: ctx.show_reasoning, lines, settled: Some((split, settled_lines)) }
}

fn marker(style: Style) -> Seg {
    Seg::new(format!("{} ", glyphs::MARK), style)
}

/// Put `first` before the first row and two spaces before the others, shifting links.
fn gutter(rows: Vec<WLine>, first: Seg, _theme: &Theme) -> Vec<WLine> {
    let fw = width(&first.text);
    rows.into_iter()
        .enumerate()
        .map(|(i, mut row)| {
            let prefix = if i == 0 {
                Span::styled(first.text.clone(), first.style)
            } else {
                Span::raw(" ".repeat(fw))
            };
            row.line.spans.insert(0, prefix);
            for l in &mut row.links {
                l.col += fw as u16;
            }
            row
        })
        .collect()
}

fn plain_rows(
    text: &str,
    style: Style,
    width: usize,
    first: &[Seg],
    cont: &[Seg],
    mode: WrapMode,
) -> Vec<WLine> {
    let mut out = Vec::new();
    for (i, line) in sanitize(text).split('\n').enumerate() {
        let f = if i == 0 { first } else { cont };
        out.extend(wrap(&[Seg::new(line, style)], width, f, cont, mode));
    }
    out
}

/// Rows of one settled item.
pub fn item_lines(item: &Item, ctx: ItemCtx, theme: &Theme) -> Vec<WLine> {
    let w = ctx.width.max(8);
    match &item.kind {
        ItemKind::User(text) => {
            let first = [Seg::new(format!("{} ", glyphs::PROMPT), theme.accent)];
            let cont = [Seg::plain("  ")];
            plain_rows(text, theme.user, w, &first, &cont, WrapMode::Word)
        }
        ItemKind::Assistant { text, .. } => {
            let rows = markdown::render(text, theme, w.saturating_sub(2).max(4));
            if rows.is_empty() {
                return Vec::new();
            }
            gutter(rows, marker(theme.accent), theme)
        }
        ItemKind::Reasoning { text, streaming } => reasoning(text, *streaming, ctx, theme),
        ItemKind::Tool(t) => tool(t, ctx, theme),
        ItemKind::Notice { level, kind, text } => {
            let (mark, style) = match (level, kind) {
                (_, Some(clite_core::StatusKind::Compressing | clite_core::StatusKind::Compressed)) => {
                    (glyphs::COMPRESS, theme.muted)
                }
                (Level::Warn, _) => (glyphs::WARN, theme.warning),
                (Level::Error, _) => (glyphs::CROSS, theme.error),
                (Level::Success, _) => (glyphs::CHECK, theme.success),
                (Level::Info, _) => ("·", theme.muted),
            };
            let first = [Seg::plain("  "), Seg::new(format!("{mark} "), style)];
            let cont = [Seg::plain("    ")];
            plain_rows(text, style, w, &first, &cont, WrapMode::Word)
        }
        ItemKind::Subagent { text, done, .. } => {
            let (mark, style) =
                if *done { (glyphs::CHECK, theme.muted) } else { (glyphs::AGENTS, theme.accent_dim) };
            let first = [Seg::plain("  "), Seg::new(format!("{mark} "), style)];
            let cont = [Seg::plain("    ")];
            plain_rows(text, theme.muted, w, &first, &cont, WrapMode::Word)
        }
        ItemKind::Error(text) => {
            let mut out = vec![WLine::from_segs(&[
                Seg::new(format!("{} ", glyphs::CROSS), theme.error),
                Seg::new("Error", theme.error.add_modifier(Modifier::BOLD)),
            ])];
            let pad = [Seg::plain("  ")];
            out.extend(plain_rows(text.trim(), theme.error, w, &pad, &pad, WrapMode::Word));
            out
        }
        ItemKind::Interrupted => vec![WLine::from_segs(&[
            Seg::new(format!("  {}  ", glyphs::RESULT), theme.muted),
            Seg::new("Interrupted", theme.warning),
            Seg::new(" · tell me what to do instead", theme.muted),
        ])],
        ItemKind::System { title, body, level } => {
            let (style, body_style) = match level {
                Level::Error => (theme.error, theme.error),
                Level::Warn => (theme.warning, theme.text),
                Level::Success => (theme.success, theme.text),
                Level::Info => (theme.accent_dim, theme.text),
            };
            let mut out = Vec::new();
            if !title.is_empty() {
                out.push(WLine::from_segs(&[
                    Seg::new(format!("{} ", glyphs::MODEL), style),
                    Seg::new(title.clone(), style.add_modifier(Modifier::BOLD)),
                ]));
            }
            let pad = [Seg::plain("  ")];
            // Command output is laid out by the command (tables, lists): keep its lines,
            // break only what does not fit.
            out.extend(plain_rows(body.trim_end(), body_style, w, &pad, &pad, WrapMode::Char));
            out
        }
        ItemKind::Todos(todos) => todo_lines(todos, w, theme),
    }
}

fn reasoning(text: &str, streaming: bool, ctx: ItemCtx, theme: &Theme) -> Vec<WLine> {
    let label = if streaming { "Thinking…" } else { "Thought" };
    let hint = if ctx.show_reasoning { "" } else { " · ctrl+t to show" };
    let mut out = vec![WLine::from_segs(&[
        Seg::new(format!("{} ", glyphs::THOUGHT), theme.accent_dim),
        Seg::new(label, theme.reasoning),
        Seg::new(hint, theme.faint),
    ])];
    if ctx.show_reasoning {
        let pad = [Seg::new("│ ", theme.faint)];
        let mut rows = plain_rows(text.trim(), theme.reasoning, ctx.width.max(8), &pad, &pad, WrapMode::Word);
        if rows.len() > MAX_REASONING_ROWS {
            let cut = rows.len() - MAX_REASONING_ROWS;
            rows.drain(..cut);
            rows.insert(
                0,
                WLine::from_segs(&[Seg::new(format!("{} {cut} earlier lines", glyphs::MORE), theme.faint)]),
            );
        }
        out.extend(rows);
    }
    out
}

fn tool(t: &ToolItem, ctx: ItemCtx, theme: &Theme) -> Vec<WLine> {
    let w = ctx.width.max(8);
    let (mark, mark_style) = match t.state {
        ToolState::Running => (glyphs::SPINNER[ctx.frame % glyphs::SPINNER.len()].to_string(), theme.accent),
        ToolState::Ok => (glyphs::MARK.to_string(), theme.success),
        ToolState::Failed => (glyphs::MARK.to_string(), theme.error),
    };
    let mut head = vec![Seg::new(t.name.clone(), theme.strong)];
    if !t.preview.is_empty() {
        head.push(Seg::new(format!("({})", t.preview), theme.muted));
    }
    if t.count > 1 {
        head.push(Seg::new(format!(" ×{}", t.count), theme.muted));
    }
    if let Some(s) = t.seconds {
        head.push(Seg::new(format!("  {}", seconds(s)), theme.faint));
    }
    let first = [Seg::new(format!("{mark} "), mark_style)];
    let cont = [Seg::plain("  ")];
    let mut out = wrap(&head, w, &first, &cont, WrapMode::Word);
    if !t.args.is_empty() {
        let pad = [Seg::plain("    ")];
        out.extend(plain_rows(&t.args, theme.faint, w, &pad, &pad, WrapMode::Char));
    }
    let result_first = [Seg::new(format!("  {}  ", glyphs::RESULT), theme.faint)];
    let result_cont = [Seg::plain("     ")];
    if t.state == ToolState::Running {
        out.extend(wrap(
            &[Seg::new("running…", theme.faint)],
            w,
            &result_first,
            &result_cont,
            WrapMode::Word,
        ));
        return out;
    }
    if !t.summary.is_empty() {
        let style = if t.state == ToolState::Failed { theme.error } else { theme.muted };
        out.extend(plain_rows(&t.summary, style, w, &result_first, &result_cont, WrapMode::Word));
    }
    if !t.diffs.is_empty() {
        let pad = [Seg::plain("     ")];
        let total = t.diffs.len();
        for line in t.diffs.iter().take(MAX_DIFF_ROWS) {
            let style = if line.starts_with("+++") || line.starts_with("---") {
                theme.muted
            } else if line.starts_with('+') {
                theme.diff_add
            } else if line.starts_with('-') {
                theme.diff_del
            } else if line.starts_with("@@") {
                theme.diff_hunk
            } else {
                theme.faint
            };
            out.extend(wrap(&[Seg::new(sanitize(line), style)], w, &pad, &pad, WrapMode::Char));
        }
        if total > MAX_DIFF_ROWS {
            out.push(WLine::from_segs(&[
                Seg::plain("     "),
                Seg::new(format!("{} {} more lines", glyphs::MORE, total - MAX_DIFF_ROWS), theme.faint),
            ]));
        }
    }
    out
}

fn seconds(s: f64) -> String {
    if s < 0.05 {
        return "<0.1s".into();
    }
    if s < 60.0 {
        return format!("{s:.1}s");
    }
    format!("{}m{:02}s", (s / 60.0) as u64, (s % 60.0) as u64)
}

fn todo_lines(todos: &[TodoLine], w: usize, theme: &Theme) -> Vec<WLine> {
    let done = todos.iter().filter(|t| t.status == "completed").count();
    let mut out = vec![WLine::from_segs(&[
        Seg::new(format!("{} ", glyphs::MODEL), theme.accent_dim),
        Seg::new("Tasks", theme.accent_dim.add_modifier(Modifier::BOLD)),
        Seg::new(
            if todos.is_empty() { String::new() } else { format!("  {done}/{} done", todos.len()) },
            theme.muted,
        ),
    ])];
    if todos.is_empty() {
        out.push(WLine::from_segs(&[
            Seg::plain("  "),
            Seg::new("No tasks in this session yet.", theme.muted),
        ]));
        return out;
    }
    for t in todos {
        let (mark, mark_style, style) = match t.status.as_str() {
            "completed" => ("☑", theme.success, theme.muted.add_modifier(Modifier::CROSSED_OUT)),
            "in_progress" => ("◐", theme.accent, theme.strong),
            "cancelled" => ("✗", theme.faint, theme.faint.add_modifier(Modifier::CROSSED_OUT)),
            _ => ("☐", theme.muted, theme.text),
        };
        let first = [Seg::plain("  "), Seg::new(format!("{mark} "), mark_style)];
        let cont = [Seg::plain("    ")];
        out.extend(wrap(&[Seg::new(sanitize(&t.content), style)], w, &first, &cont, WrapMode::Word));
    }
    out
}

/// Whether a blank row separates `prev` from `next`: notices and subagent lines hug what
/// they are about; everything else breathes.
pub fn gap_between(prev: &ItemKind, next: &ItemKind) -> bool {
    let tight = |k: &ItemKind| matches!(k, ItemKind::Notice { .. } | ItemKind::Subagent { .. });
    let follows_tool = matches!(prev, ItemKind::Tool(_)) && matches!(next, ItemKind::Tool(_));
    !(tight(prev) && tight(next)) && !follows_tool && !matches!(next, ItemKind::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(width: usize) -> ItemCtx {
        ItemCtx { width, show_reasoning: false, frame: 0 }
    }

    fn texts(lines: &[WLine]) -> Vec<String> {
        lines.iter().map(|l| l.text()).collect()
    }

    fn item(kind: ItemKind) -> Item {
        Item { id: 1, rev: 0, kind }
    }

    #[test]
    fn user_lines_have_a_prompt_and_hang() {
        let rows = texts(&item_lines(
            &item(ItemKind::User("one two three four five".into())),
            ctx(12),
            &Theme::plain(),
        ));
        assert_eq!(rows[0], "❯ one two");
        assert!(rows[1].starts_with("  "));
        assert!(rows.iter().all(|r| width(r) <= 12));
    }

    #[test]
    fn answers_get_a_mark() {
        let rows = texts(&item_lines(
            &item(ItemKind::Assistant { text: "# Title\n\nbody".into(), streaming: false }),
            ctx(40),
            &Theme::plain(),
        ));
        assert_eq!(rows[0], "● Title");
        assert_eq!(rows[2], "  body");
    }

    #[test]
    fn tools_show_state_duration_and_summary() {
        let t = ToolItem {
            call_ids: vec!["1".into()],
            name: "terminal".into(),
            preview: "ls -la".into(),
            args: String::new(),
            state: ToolState::Ok,
            seconds: Some(0.42),
            summary: "12 lines".into(),
            diffs: vec!["+added".into(), "-gone".into()],
            count: 1,
        };
        let rows = texts(&item_lines(&item(ItemKind::Tool(t.clone())), ctx(60), &Theme::plain()));
        assert_eq!(rows[0], "● terminal(ls -la)  0.4s");
        assert_eq!(rows[1], "  ⎿  12 lines");
        assert_eq!(rows[2], "     +added");
        let running =
            ToolItem { state: ToolState::Running, seconds: None, summary: String::new(), diffs: vec![], ..t };
        let rows = texts(&item_lines(
            &item(ItemKind::Tool(running)),
            ItemCtx { frame: 4, ..ctx(60) },
            &Theme::plain(),
        ));
        assert_eq!(rows[0], "✻ terminal(ls -la)");
        assert_eq!(rows[1], "  ⎿  running…");
    }

    #[test]
    fn reasoning_collapses_unless_shown() {
        let it = item(ItemKind::Reasoning { text: "deep thoughts".into(), streaming: false });
        let rows = texts(&item_lines(&it, ctx(60), &Theme::plain()));
        assert_eq!(rows, vec!["✻ Thought · ctrl+t to show"]);
        let rows = texts(&item_lines(&it, ItemCtx { show_reasoning: true, ..ctx(60) }, &Theme::plain()));
        assert_eq!(rows, vec!["✻ Thought", "│ deep thoughts"]);
    }

    #[test]
    fn streaming_reuses_the_settled_part_and_matches_a_full_render() {
        let theme = Theme::plain();
        let mut cache = ItemCache::default();
        let text = "First paragraph here.\n\nSecond **bold** para";
        let mut it = Item { id: 9, rev: 1, kind: ItemKind::Assistant { text: text.into(), streaming: true } };
        let streamed = texts(cache.lines(&it, ctx(30), &theme));
        it.rev = 2;
        it.kind = ItemKind::Assistant { text: text.into(), streaming: false };
        let settled = texts(cache.lines(&it, ctx(30), &theme));
        assert_eq!(streamed, settled);
    }

    #[test]
    fn todos_render() {
        let todos = vec![
            TodoLine { id: "1".into(), content: "write code".into(), status: "completed".into() },
            TodoLine { id: "2".into(), content: "test it".into(), status: "in_progress".into() },
            TodoLine { id: "3".into(), content: "ship".into(), status: "pending".into() },
        ];
        let rows = texts(&item_lines(&item(ItemKind::Todos(todos)), ctx(40), &Theme::plain()));
        assert_eq!(rows, vec!["◆ Tasks  1/3 done", "  ☑ write code", "  ◐ test it", "  ☐ ship"]);
    }
}
