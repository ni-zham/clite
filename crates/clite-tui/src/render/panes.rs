//! The subagent panes: while subagents work, a grid of boxes above the composer, one per
//! subagent, each showing its goal, model, step, current tool and the tail of what it is
//! writing. 1 agent: one box; 2: side by side; 3-4: 2x2; 5-6: 3x2 (fewer columns on a narrow
//! terminal). When the screen is too short for boxes, one line per agent.

use std::time::Instant;

use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::app::App;
use crate::app::agents::{AgentSlot, SlotState};
use crate::app::status::format_duration;
use crate::text::{Seg, WLine, pad, sanitize, truncate, width};
use crate::theme::Theme;

/// The most boxes drawn; the rest are counted on a line under the grid.
pub const MAX_BOXES: usize = 6;
/// The narrowest a box may be.
const MIN_BOX_WIDTH: usize = 30;
/// Lines inside a box at most (info, tool, text…) and at least.
const MAX_INNER: usize = 6;
const MIN_INNER: usize = 2;

/// The rows of the panes, or none when no subagent works (or the panes are hidden).
/// `max_h` is the most rows they may take.
pub fn pane_rows(app: &App, w: usize, max_h: usize, theme: &Theme) -> Vec<WLine> {
    if !app.agents.visible() || w < 10 || max_h == 0 {
        return Vec::new();
    }
    render(&app.agents.slots, app.now, w, max_h, theme)
}

/// The grid for `slots` at `now`, `w` columns wide and at most `max_h` rows high.
pub fn render(slots: &[AgentSlot], now: Instant, w: usize, max_h: usize, theme: &Theme) -> Vec<WLine> {
    if slots.is_empty() {
        return Vec::new();
    }
    // Running agents first when there are too many to show, then back in start order.
    let mut shown: Vec<&AgentSlot> = slots.iter().collect();
    if shown.len() > MAX_BOXES {
        shown.sort_by_key(|s| (s.state != SlotState::Running, s.number));
        shown.truncate(MAX_BOXES);
        shown.sort_by_key(|s| s.number);
    }
    let hidden = slots.len() - shown.len();
    let n = shown.len();
    let wanted_cols = match n {
        1 => 1,
        2 => 2,
        3 | 4 => 2,
        _ => 3,
    };
    let cols = wanted_cols.min((w / MIN_BOX_WIDTH).max(1));
    let grid_rows = n.div_ceil(cols);
    let footer = usize::from(hidden > 0);
    // Pick the tallest boxes that fit.
    let budget = max_h.saturating_sub(footer);
    let inner = (budget / grid_rows).saturating_sub(2).min(MAX_INNER);
    if inner < MIN_INNER {
        return compact(&shown, hidden, now, w, max_h, theme);
    }
    let col_w = (w - (cols - 1)) / cols;
    let mut rows = Vec::with_capacity(grid_rows * (inner + 2) + footer);
    for chunk in shown.chunks(cols) {
        let boxes: Vec<Vec<Vec<Seg>>> = chunk.iter().map(|s| draw_box(s, now, col_w, inner, theme)).collect();
        for line in 0..inner + 2 {
            let mut segs = Vec::new();
            for (i, b) in boxes.iter().enumerate() {
                if i > 0 {
                    segs.push(Seg::plain(" "));
                }
                segs.extend(b[line].iter().cloned());
            }
            rows.push(WLine::from_segs(&segs));
        }
    }
    if hidden > 0 {
        rows.push(WLine::from_segs(&[Seg::new(
            format!("  +{hidden} more subagent{}", if hidden == 1 { "" } else { "s" }),
            theme.muted,
        )]));
    }
    rows
}

fn border_style(slot: &AgentSlot, theme: &Theme) -> Style {
    match slot.state {
        SlotState::Running => theme.accent_dim,
        SlotState::Completed => theme.success,
        SlotState::Interrupted => theme.warning,
        SlotState::Failed => theme.error,
    }
}

fn elapsed(slot: &AgentSlot, now: Instant) -> String {
    format_duration(slot.ended.unwrap_or(now).saturating_duration_since(slot.started))
}

/// One box, `bw` columns wide with `inner` lines inside: each line a list of segments that
/// together are exactly `bw` columns.
fn draw_box(slot: &AgentSlot, now: Instant, bw: usize, inner: usize, theme: &Theme) -> Vec<Vec<Seg>> {
    let border = border_style(slot, theme);
    let iw = bw.saturating_sub(4); // "│ " + text + " │"
    let mut out = Vec::with_capacity(inner + 2);

    // ╭─ 1 goal ──────── running 12s ─╮
    let right = if slot.state == SlotState::Running {
        format!(" {} ", elapsed(slot, now))
    } else {
        format!(" {} {} ", slot.state.label(), elapsed(slot, now))
    };
    let goal = sanitize(&slot.goal).replace('\n', " ");
    let title_room = bw.saturating_sub(width(&right) + 6);
    let title = format!(
        " {} {} ",
        slot.number,
        truncate(goal.trim(), title_room.saturating_sub(2 + digits(slot.number)))
    );
    let fill = bw.saturating_sub(width(&title) + width(&right) + 4);
    out.push(vec![
        Seg::new("╭─", border),
        Seg::new(title, theme.text.add_modifier(Modifier::BOLD)),
        Seg::new("─".repeat(fill), border),
        Seg::new(right, if slot.state == SlotState::Running { theme.muted } else { border }),
        Seg::new("─╮", border),
    ]);

    let mut body: Vec<Vec<Seg>> = Vec::with_capacity(inner);
    // model · step 3 · 5 tools
    let mut info = Vec::new();
    if !slot.model.is_empty() {
        info.push(slot.model.clone());
    }
    if slot.iteration > 0 {
        info.push(format!("step {}", slot.iteration));
    }
    if slot.tool_count > 0 {
        info.push(format!("{} tool{}", slot.tool_count, if slot.tool_count == 1 { "" } else { "s" }));
    }
    body.push(vec![Seg::new(truncate(&info.join(" · "), iw), theme.muted)]);
    // › read_file path=src/main.rs
    match slot.tools.last() {
        Some((tool, args)) => {
            let tool_w = width(tool).min(iw.saturating_sub(2));
            let mut line = vec![
                Seg::new("› ", theme.accent),
                Seg::new(truncate(tool, tool_w), theme.accent.add_modifier(Modifier::BOLD)),
            ];
            let left = iw.saturating_sub(2 + tool_w + 1);
            if !args.is_empty() && left > 1 {
                line.push(Seg::plain(" "));
                line.push(Seg::new(truncate(&sanitize(args), left), theme.muted));
            }
            body.push(line);
        }
        None if slot.state == SlotState::Running => body.push(vec![Seg::new("› starting…", theme.faint)]),
        None => body.push(vec![Seg::new("› no tools used", theme.faint)]),
    }
    // The tail of what it is writing.
    let room = inner.saturating_sub(body.len());
    if room > 0 {
        for line in tail_lines(&slot.text, iw, room) {
            body.push(vec![Seg::new(line, theme.text)]);
        }
    }
    body.truncate(inner);
    while body.len() < inner {
        body.push(Vec::new());
    }
    for segs in body {
        let used: usize = segs.iter().map(|s| width(&s.text)).sum();
        let mut line = vec![Seg::new("│ ", border)];
        line.extend(segs);
        line.push(Seg::plain(" ".repeat(iw.saturating_sub(used))));
        line.push(Seg::new(" │", border));
        out.push(line);
    }
    out.push(vec![Seg::new(format!("╰{}╯", "─".repeat(bw.saturating_sub(2))), border)]);
    out
}

fn digits(n: usize) -> usize {
    n.to_string().len()
}

/// The last `n` lines of `text` wrapped to `w` columns (blank lines dropped).
pub fn tail_lines(text: &str, w: usize, n: usize) -> Vec<String> {
    if w == 0 || n == 0 {
        return Vec::new();
    }
    let text = sanitize(text);
    let mut lines = Vec::new();
    for raw in text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()) {
        let mut cur = String::new();
        let mut cur_w = 0;
        for g in raw.graphemes(true) {
            let gw = width(g);
            if cur_w + gw > w {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push_str(g);
            cur_w += gw;
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    let start = lines.len().saturating_sub(n);
    lines.split_off(start)
}

/// One line per agent, for a screen too short for boxes.
fn compact(
    shown: &[&AgentSlot],
    hidden: usize,
    now: Instant,
    w: usize,
    max_h: usize,
    theme: &Theme,
) -> Vec<WLine> {
    let mut rows = Vec::new();
    for slot in shown.iter().take(max_h) {
        let border = border_style(slot, theme);
        let mark = match slot.state {
            SlotState::Running => "◐",
            SlotState::Completed => "✓",
            SlotState::Interrupted => "▲",
            SlotState::Failed => "✗",
        };
        let doing = slot.tools.last().map(|(t, _)| t.as_str()).unwrap_or(slot.state.label());
        let right = format!(" {doing} · {}", elapsed(slot, now));
        let head = format!("{mark} {} ", slot.number);
        let goal_w = w.saturating_sub(width(&head) + width(&right));
        let goal = truncate(sanitize(&slot.goal).replace('\n', " ").trim(), goal_w);
        rows.push(WLine::from_segs(&[
            Seg::new(head, border),
            Seg::new(pad(&goal, goal_w), theme.text),
            Seg::new(right, theme.muted),
        ]));
    }
    if hidden > 0 && rows.len() < max_h {
        rows.push(WLine::from_segs(&[Seg::new(format!("  +{hidden} more"), theme.muted)]));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::agents::Agents;
    use clite_core::SubagentEvent;
    use serde_json::json;
    use std::time::Duration;

    fn agents(n: usize) -> (Agents, Instant) {
        let t0 = Instant::now();
        let mut a = Agents::default();
        for i in 0..n {
            a.apply(
                SubagentEvent::Start,
                &json!({"index": i, "spawn_id": format!("s{i}"), "goal": format!("task number {i}"), "model": "m1"}),
                t0,
            );
        }
        (a, t0)
    }

    fn text(rows: &[WLine]) -> Vec<String> {
        rows.iter().map(|r| r.text()).collect()
    }

    #[test]
    fn grid_shapes_follow_the_count() {
        let theme = Theme::plain();
        for (n, boxes_per_row, grid_rows) in
            [(1, 1, 1), (2, 2, 1), (3, 2, 2), (4, 2, 2), (5, 3, 2), (6, 3, 2)]
        {
            let (a, t0) = agents(n);
            let rows = render(&a.slots, t0, 120, 60, &theme);
            let lines = text(&rows);
            assert_eq!(lines.len(), grid_rows * (MAX_INNER + 2), "{n}: {lines:#?}");
            assert_eq!(lines[0].matches('╭').count(), boxes_per_row, "{n}");
            for l in &lines {
                assert!(width(l) <= 120, "{n}: {l}");
            }
        }
    }

    #[test]
    fn every_line_of_a_row_is_equally_wide() {
        let theme = Theme::plain();
        let (mut a, t0) = agents(4);
        a.apply(
            SubagentEvent::Tool,
            &json!({"spawn_id": "s1", "tool": "terminal", "args": "command=cargo test"}),
            t0,
        );
        a.apply(SubagentEvent::Text, &json!({"spawn_id": "s2", "text": "line one\nline two is a bit longer than the box is wide, so it wraps around\n"}), t0);
        let rows = render(&a.slots, t0 + Duration::from_secs(3), 90, 40, &theme);
        let widths: Vec<usize> = text(&rows).iter().map(|l| width(l)).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}\n{:#?}", text(&rows));
        let all = text(&rows).join("\n");
        assert!(all.contains("› terminal command=cargo test"), "{all}");
        assert!(all.contains("wraps around"), "{all}");
        assert!(all.contains(" 1 task number 0"), "{all}");
    }

    #[test]
    fn narrow_and_short_screens_degrade() {
        let theme = Theme::plain();
        let (a, t0) = agents(4);
        // Too narrow for two columns: one column.
        let rows = render(&a.slots, t0, 50, 100, &theme);
        assert_eq!(text(&rows)[0].matches('╭').count(), 1);
        // Too short for boxes: a line each.
        let rows = render(&a.slots, t0, 120, 5, &theme);
        assert_eq!(rows.len(), 4);
        assert!(text(&rows)[0].contains("task number 0"));
    }

    #[test]
    fn more_than_six_shows_the_running_ones() {
        let theme = Theme::plain();
        let (mut a, t0) = agents(8);
        a.apply(SubagentEvent::Complete, &json!({"spawn_id": "s0", "status": "completed"}), t0);
        a.apply(SubagentEvent::Complete, &json!({"spawn_id": "s1", "status": "completed"}), t0);
        let rows = render(&a.slots, t0, 120, 60, &theme);
        let all = text(&rows).join("\n");
        assert!(!all.contains("task number 0") && all.contains("task number 7"), "{all}");
        assert!(all.contains("+2 more subagents"));
    }

    #[test]
    fn tail_lines_wrap_and_keep_the_end() {
        assert_eq!(tail_lines("abcdef\n\nghij", 4, 2), vec!["ef", "ghij"]);
        assert_eq!(tail_lines("ab", 4, 3), vec!["ab"]);
        assert!(tail_lines("", 4, 3).is_empty());
    }
}
