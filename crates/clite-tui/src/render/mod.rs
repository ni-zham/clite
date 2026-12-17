//! Rendering: a pure function of the [`App`] state (plus a cache of wrapped rows).
//!
//! The screen, bottom up: the status bar (one or two rows), a footer hint row, the composer
//! (or the card, picker or question that replaces it), the slash menu and the queue above it,
//! the spinner line while a turn runs, the subagent panes while subagents work, and the
//! transcript viewport filling the rest. The
//! welcome box is the transcript's first item, so it scrolls away like everything else.
//!
//! Each of the user's messages sits in a frame of its own, and each of the agent's replies
//! (its answer, tool calls and notices, up to the next message) in one frame of a second
//! colour, so it reads at a glance who said what.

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
        place(&[footer], buf, &mut report.links, top);
        let composer_top = place(&bottom.rows, buf, &mut report.links, top);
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
        // Inside a frame the text gets the width between "│ " and " │".
        let inner = if framed { w - FRAME_INSET } else { w };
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
            // A user message always gets a frame of its own; an agent's items share one
            // frame until someone else speaks.
            let joins = matches!((open, who), (Some(Speaker::Agent), Some(Speaker::Agent)));
            if !joins && let Some(s) = open.take() {
                rows.push(Row::Bottom(s));
            }
            // Frames always stand a row apart; inside one, items keep their usual spacing.
            let gap = match prev {
                None => true,
                Some(p) => matches!(rows.last(), Some(Row::Bottom(_))) || gap_between(p, &item.kind),
            };
            match who {
                Some(s) if joins => {
                    if gap {
                        rows.push(Row::InnerBlank(s));
                    }
                    rows.extend(lines.iter().map(|l| Row::Inner(l, s)));
                }
                Some(s) => {
                    if gap {
                        rows.push(Row::Blank);
                    }
                    rows.push(Row::Top(s));
                    rows.extend(lines.iter().map(|l| Row::Inner(l, s)));
                    open = Some(s);
                }
                None => {
                    if gap {
                        rows.push(Row::Blank);
                    }
                    // Unframed items line up with the text inside the frames.
                    let indent = framed;
                    rows.extend(lines.iter().map(|l| if indent { Row::Indented(l) } else { Row::Full(l) }));
                }
            }
            prev = Some(&item.kind);
        }
        if let Some(s) = open {
            rows.push(Row::Bottom(s));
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
/// Columns a frame takes from the text: "│ " on the left and " │" on the right.
const FRAME_INSET: usize = 4;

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
    fn title(self) -> &'static str {
        match self {
            Speaker::User => "you",
            Speaker::Agent => "clite",
        }
    }

    fn style(self, theme: &Theme) -> Style {
        match self {
            Speaker::User => theme.frame_user,
            Speaker::Agent => theme.frame_agent,
        }
    }
}

/// One row of the transcript as laid out, before it is drawn.
enum Row<'a> {
    /// Edge to edge (the welcome box, and everything when frames are off).
    Full(&'a WLine),
    /// Unframed, but indented to line up with framed text.
    Indented(&'a WLine),
    Blank,
    Top(Speaker),
    Inner(&'a WLine, Speaker),
    InnerBlank(Speaker),
    Bottom(Speaker),
}

fn draw_row(buf: &mut Buffer, view: Rect, y: u16, row: &Row, theme: &Theme, links: &mut Vec<PlacedLink>) {
    let w = view.width as usize;
    let side = |buf: &mut Buffer, s: Speaker| {
        let st = s.style(theme);
        buf.set_string(view.x, y, "│", st);
        buf.set_string(view.x + view.width - 1, y, "│", st);
    };
    match row {
        Row::Full(l) => put(buf, view.x, y, view.width, l, links),
        Row::Indented(l) => put(buf, view.x + 2, y, view.width - 2, l, links),
        Row::Blank => {}
        Row::Top(s) => {
            let st = s.style(theme);
            let title = s.title();
            let fill = w.saturating_sub(5 + title.len());
            buf.set_string(view.x, y, format!("╭─ {title} {}╮", "─".repeat(fill)), st);
        }
        Row::Inner(l, s) => {
            side(buf, *s);
            put(buf, view.x + 2, y, view.width - FRAME_INSET as u16, l, links);
        }
        Row::InnerBlank(s) => side(buf, *s),
        Row::Bottom(s) => {
            buf.set_string(view.x, y, format!("╰{}╯", "─".repeat(w - 2)), s.style(theme));
        }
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
