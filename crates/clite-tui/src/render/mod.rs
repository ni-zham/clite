//! Rendering: a pure function of the [`App`] state (plus a cache of wrapped rows).
//!
//! The screen, bottom up: the status bar (one or two rows), a footer hint row, the composer
//! (or the card, picker or question that replaces it), the slash menu and the queue above it,
//! the spinner line while a turn runs, the subagent panes while subagents work, and the
//! transcript viewport filling the rest. The
//! welcome box is the transcript's first item, so it scrolls away like everything else.

pub mod chrome;
pub mod items;
pub mod panes;

use std::sync::Arc;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;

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
        let ctx =
            ItemCtx { width: w, show_reasoning: app.ui.show_reasoning, frame: chrome::spinner_frame(app) };
        let welcome = chrome::welcome_rows(app, w, theme);
        // Collect references to every row; the rows themselves stay in the cache.
        let items = app.transcript.items();
        // First make sure every item is cached (mutable pass), then borrow them all.
        for item in items {
            let _ = self.items.lines(item, ctx, theme);
        }
        let blank = WLine::blank();
        let mut rows: Vec<&WLine> = Vec::with_capacity(256);
        rows.extend(welcome.iter());
        let mut prev: Option<&crate::app::transcript::ItemKind> = None;
        for item in items {
            let lines = self.items.peek(item.id);
            if lines.is_empty() {
                continue;
            }
            let gap = match prev {
                None => true,
                Some(p) => gap_between(p, &item.kind),
            };
            if gap {
                rows.push(&blank);
            }
            rows.extend(lines.iter());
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
            put(buf, view.x, view.y + i as u16, view.width, row, links);
        }
        Metrics { total_lines: total, viewport: height }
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
