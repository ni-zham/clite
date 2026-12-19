//! Rendering: a pure function of the [`App`] state (plus a cache of wrapped rows).
//!
//! The screen, bottom up: the status bar (one or two rows), a footer hint row, the composer
//! (or the card, picker or question that replaces it), the slash menu and the queue above it,
//! the spinner line while a turn runs, the subagent panes while subagents work, and the
//! transcript viewport filling the rest. The
//! welcome box is the transcript's first item, so it scrolls away like everything else.
//!
//! Each message opens with a light rule naming who speaks: the agent's replies (answer, tool
//! calls and notices up to the next message) on the left, the user's messages shifted right,
//! each in its own colour, so it reads at a glance who said what without boxes eating rows.

pub mod chrome;
pub mod items;
pub mod panes;

use std::sync::Arc;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;

use crate::app::transcript::ItemKind;
use crate::app::{App, Metrics, Scroll};
use crate::text::WLine;
use crate::theme::Theme;
use items::{ItemCache, ItemCtx, gap_between};

/// Rows the transcript keeps when the subagent panes are up.
const MIN_TRANSCRIPT_ROWS: usize = 4;

/// A link drawn on screen, for the driver's OSC 8 pass.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedLink {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub url: Arc<str>,
    pub text: String,
    pub style: Style,
}

/// What a frame reports back.
#[derive(Debug, Clone, Default)]
pub struct DrawReport {
    pub metrics: Metrics,
    pub links: Vec<PlacedLink>,
    pub cursor: Option<(u16, u16)>,
    /// The clarify box's rows on screen: (screen row, box row).
    pub clarify_rows: Vec<(u16, usize)>,
}

#[derive(Debug, Default)]
pub struct Renderer {
    pub items: ItemCache,
    /// Transcript version the cache was last pruned at.
    pruned_at: u64,
}

impl Renderer {
    pub fn new() -> Self {
        Renderer::default()
    }

    /// Draw the whole screen.
    pub fn draw(&mut self, f: &mut Frame, app: &App, theme: &Theme) -> DrawReport {
        let area = f.area();
        let report = self.draw_buffer(f.buffer_mut(), area, app, theme);
        if let Some(sel) = &app.selection {
            crate::selection::highlight(f.buffer_mut(), sel);
        }
        if let Some((x, y)) = report.cursor {
            f.set_cursor_position(Position::new(x, y));
        }
        report
    }

    /// Draw into a buffer (the frame's, or a test's).
    pub fn draw_buffer(&mut self, buf: &mut Buffer, area: Rect, app: &App, theme: &Theme) -> DrawReport {
        let mut report = DrawReport::default();
        if area.width == 0 || area.height == 0 {
            return report;
        }
        let w = area.width as usize;
        if self.pruned_at != app.transcript.version {
            let live: std::collections::HashSet<u64> = app.transcript.items().iter().map(|i| i.id).collect();
            self.items.retain(|id| live.contains(&id));
            self.pruned_at = app.transcript.version;
        }

        // Bottom up.
        let status = chrome::status_rows(app, w, theme);
        let footer = chrome::footer_row(app, w, theme);
        let bottom = chrome::bottom_panel(app, w, area.height as usize, theme);
        let above = chrome::above_composer(app, w, theme);
        let spinner = chrome::spinner_row(app, w, theme);

        let mut y = area.bottom();
        let mut place =
            |rows: &[WLine], buf: &mut Buffer, links: &mut Vec<PlacedLink>, min_top: u16| -> u16 {
                let n = rows.len().min(y.saturating_sub(min_top) as usize);
                let start = rows.len() - n;
                y -= n as u16;
                for (i, row) in rows[start..].iter().enumerate() {
                    put(buf, area.x, y + i as u16, area.width, row, links);
                }
                y
            };
        let top = area.y;
        place(&status, buf, &mut report.links, top);
        let panel_bottom = place(&[footer], buf, &mut report.links, top);
        let composer_top = place(&bottom.rows, buf, &mut report.links, top);
        // Rows cut off the top of a panel too tall for the screen are not on it.
        let placed = (panel_bottom - composer_top) as usize;
        let skipped = bottom.rows.len().saturating_sub(placed);
        report.clarify_rows = bottom
            .hits
            .iter()
            .filter(|(r, _)| *r >= skipped)
            .map(|(r, row)| (composer_top + (r - skipped) as u16, *row))
            .collect();
        if let Some((row, col)) = bottom.cursor {
            let cy = composer_top as usize + row;
            if cy < area.bottom() as usize && col < w {
                report.cursor = Some((area.x + col as u16, cy as u16));
            }
        }
        let mut above_spinner = place(&above, buf, &mut report.links, top);
        if let Some(s) = spinner {
            above_spinner = place(&[WLine::blank(), s], buf, &mut report.links, top);
        }
        // The panes take at most about half the screen and leave the transcript a few rows.
        let room = (above_spinner.saturating_sub(top) as usize).saturating_sub(MIN_TRANSCRIPT_ROWS);
        let pane_max = (area.height as usize / 2).min(room);
        let panes = panes::pane_rows(app, w, pane_max, theme);
        if !panes.is_empty() {
            place(&panes, buf, &mut report.links, top);
        }
        let viewport = Rect::new(area.x, top, area.width, y.saturating_sub(top));

        if app.show_help {
            let rows = chrome::help_rows(app, w, theme);
            let n = rows.len().min(viewport.height as usize);
            let start = viewport.bottom() - n as u16;
            for (i, row) in rows.iter().take(n).enumerate() {
                put(buf, area.x, start + i as u16, area.width, row, &mut report.links);
            }
            report.metrics = app.metrics;
            return report;
        }
        report.metrics = self.transcript(buf, viewport, app, theme, &mut report.links);
        report
    }

    fn transcript(
        &mut self,
        buf: &mut Buffer,
        view: Rect,
        app: &App,
        theme: &Theme,
        links: &mut Vec<PlacedLink>,
    ) -> Metrics {
        let w = view.width as usize;
        let framed = w >= FRAME_MIN_WIDTH;
        // Framed, every message is `FRAME_SHIFT` narrower than the screen: the agent's sit on
        // the left, the user's on the right, so the two read apart like a chat.
        let inner = if framed { w - FRAME_SHIFT } else { w };
        let ctx = ItemCtx {
            width: inner,
            show_reasoning: app.ui.show_reasoning,
            frame: chrome::spinner_frame(app),
        };
        let welcome = chrome::welcome_rows(app, w, theme);
        let items = app.transcript.items();
        // First make sure every item is cached (mutable pass), then borrow them all.
        for item in items {
            let _ = self.items.lines(item, ctx, theme);
        }
        let mut rows: Vec<Row> = Vec::with_capacity(256);
        rows.extend(welcome.iter().map(Row::Full));
        let mut prev: Option<&ItemKind> = None;
        // The speaker whose frame is open.
        let mut open: Option<Speaker> = None;
        for item in items {
            let lines = self.items.peek(item.id);
            if lines.is_empty() {
                continue;
            }
            let who = if framed { speaker(&item.kind) } else { None };
            // A user message always opens a frame of its own; an agent's items share one
            // until someone else speaks.
            let joins = matches!((open, who), (Some(Speaker::Agent), Some(Speaker::Agent)));
            let gap = match prev {
                None => true,
                Some(p) => gap_between(p, &item.kind),
            };
            match who {
                Some(s) => {
                    if joins {
                        if gap {
                            rows.push(Row::Blank);
                        }
                    } else {
                        // The frame's top rule is the only space between two messages.
                        if prev.is_none() || (open.is_none() && gap) {
                            rows.push(Row::Blank);
                        }
                        rows.push(Row::Head(s));
                    }
                    rows.extend(lines.iter().map(|l| Row::Text(l, s)));
                    open = Some(s);
                }
                None => {
                    if gap {
                        rows.push(Row::Blank);
                    }
                    // Unframed items sit between the two columns of messages.
                    rows.extend(lines.iter().map(|l| if framed { Row::Middle(l) } else { Row::Full(l) }));
                    open = None;
                }
            }
            prev = Some(&item.kind);
        }
        let total = rows.len();
        let height = view.height as usize;
        let max_top = total.saturating_sub(height);
        let top = match app.scroll {
            Scroll::Follow => max_top,
            Scroll::Top(t) => t.min(max_top),
        };
        for (i, row) in rows.iter().skip(top).take(height).enumerate() {
            draw_row(buf, view, view.y + i as u16, row, theme, links);
        }
        Metrics { total_lines: total, viewport: height }
    }
}

/// Narrower than this, messages go unframed: the frame would eat too much of the text.
const FRAME_MIN_WIDTH: usize = 24;
/// How far the user's messages sit right of the agent's (and how much narrower each is).
const FRAME_SHIFT: usize = 4;

/// Who said a transcript item, for its frame. Slash-command output is the app's own and
/// stays unframed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Speaker {
    User,
    Agent,
}

fn speaker(kind: &ItemKind) -> Option<Speaker> {
    match kind {
        ItemKind::User(_) => Some(Speaker::User),
        ItemKind::System { .. } => None,
        _ => Some(Speaker::Agent),
    }
}

impl Speaker {
    fn style(self, theme: &Theme) -> Style {
        match self {
            Speaker::User => theme.frame_user,
            Speaker::Agent => theme.frame_agent,
        }
    }

    /// Where this speaker's column starts.
    fn x(self) -> u16 {
        match self {
            Speaker::User => FRAME_SHIFT as u16,
            Speaker::Agent => 0,
        }
    }
}

/// One row of the transcript as laid out, before it is drawn.
enum Row<'a> {
    /// Edge to edge (the welcome box, and everything when frames are off).
    Full(&'a WLine),
    /// Unframed, between the agent's and the user's columns.
    Middle(&'a WLine),
    Blank,
    /// The open frame's top rule: the speaker's name and a tail toward the text.
    Head(Speaker),
    Text(&'a WLine, Speaker),
}

fn draw_row(buf: &mut Buffer, view: Rect, y: u16, row: &Row, theme: &Theme, links: &mut Vec<PlacedLink>) {
    let inner = view.width.saturating_sub(FRAME_SHIFT as u16);
    match row {
        Row::Full(l) => put(buf, view.x, y, view.width, l, links),
        Row::Middle(l) => put(buf, view.x + FRAME_SHIFT as u16 / 2, y, inner, l, links),
        Row::Blank => {}
        Row::Head(s) => buf.set_string(view.x + s.x(), y, head(*s, inner as usize), s.style(theme)),
        Row::Text(l, s) => put(buf, view.x + s.x(), y, inner, l, links),
    }
}

/// An open frame's top rule, `w` columns wide. The agent's name sits on the left and the
/// rule turns down at the right; the user's turns down at the left, mirroring it:
///
/// ```text
/// clite ──────────────────╮
/// ● the answer
///     ╭─ you ──────────────
///     ❯ the next question
/// ```
fn head(s: Speaker, w: usize) -> String {
    match s {
        Speaker::Agent => format!("clite {}╮", "─".repeat(w.saturating_sub(7))),
        Speaker::User => format!("╭─ you {}", "─".repeat(w.saturating_sub(7))),
    }
}

/// Write one row at (x, y), clipped to `max` columns, recording its links.
pub fn put(buf: &mut Buffer, x: u16, y: u16, max: u16, row: &WLine, links: &mut Vec<PlacedLink>) {
    buf.set_line(x, y, &row.line, max);
    for l in &row.links {
        if l.col >= max {
            continue;
        }
        let width = l.width.min(max - l.col);
        links.push(PlacedLink {
            x: x + l.col,
            y,
            width,
            url: l.url.clone(),
            text: l.text.clone(),
            style: l.style,
        });
    }
}

#[cfg(test)]
mod tests;
