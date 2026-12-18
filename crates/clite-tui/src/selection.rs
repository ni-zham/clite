//! Selecting text on screen with the mouse. While the TUI captures the mouse (for the wheel),
//! the terminal can't select text itself, so the TUI does it: drag to highlight, let go to copy.
//! The selection runs in reading order from where the drag started to where it is now, over
//! whatever the last frame showed.

use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

/// A drag in screen cells: where it started and where the pointer is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

impl Selection {
    pub fn at(x: u16, y: u16) -> Self {
        Selection { anchor: (x, y), head: (x, y) }
    }

    /// Start and end in reading order, as (x, y).
    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let key = |p: (u16, u16)| (p.1, p.0);
        if key(self.anchor) <= key(self.head) { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// The columns selected on row `y` of a screen `width` wide, end exclusive.
    fn span(&self, y: u16, width: u16) -> Option<(u16, u16)> {
        let ((sx, sy), (ex, ey)) = self.ordered();
        if y < sy || y > ey || width == 0 {
            return None;
        }
        let from = if y == sy { sx.min(width) } else { 0 };
        let to = if y == ey { ex.saturating_add(1).min(width) } else { width };
        (from < to).then_some((from, to))
    }
}

/// Mark the selected cells (reverse video), so the user sees what will be copied.
pub fn highlight(buf: &mut Buffer, sel: &Selection) {
    let area = buf.area;
    for y in area.top()..area.bottom() {
        let Some((from, to)) = sel.span(y - area.y, area.width) else { continue };
        for x in from..to {
            if let Some(cell) = buf.cell_mut((area.x + x, y)) {
                let style = cell.style().add_modifier(Modifier::REVERSED);
                cell.set_style(style);
            }
        }
    }
}

/// The text under the selection: one line per screen row, trailing blanks dropped.
pub fn text(buf: &Buffer, sel: &Selection) -> String {
    let area = buf.area;
    let mut lines: Vec<String> = Vec::new();
    for y in area.top()..area.bottom() {
        let Some((from, to)) = sel.span(y - area.y, area.width) else { continue };
        let mut line = String::new();
        let mut skip = 0usize;
        for x in from..to {
            let Some(cell) = buf.cell((area.x + x, y)) else { break };
            // The cells after a wide character hold an empty symbol; it already covered them.
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let sym = cell.symbol();
            skip = unicode_width::UnicodeWidthStr::width(sym).saturating_sub(1);
            line.push_str(if sym.is_empty() { " " } else { sym });
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn screen(rows: &[&str]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, rows.len() as u16));
        for (y, r) in rows.iter().enumerate() {
            buf.set_string(0, y as u16, r, Style::default());
        }
        buf
    }

    #[test]
    fn one_row() {
        let buf = screen(&["hello world", "second"]);
        let sel = Selection { anchor: (6, 0), head: (10, 0) };
        assert_eq!(text(&buf, &sel), "world");
    }

    #[test]
    fn rows_in_reading_order_even_when_dragged_backwards() {
        let buf = screen(&["hello world", "second line", "third"]);
        let sel = Selection { anchor: (2, 2), head: (6, 0) };
        assert_eq!(text(&buf, &sel), "world\nsecond line\nthi");
    }

    #[test]
    fn wide_characters_are_copied_once() {
        let buf = screen(&["日本 ok"]);
        let sel = Selection { anchor: (0, 0), head: (7, 0) };
        assert_eq!(text(&buf, &sel), "日本 ok");
    }

    #[test]
    fn highlight_reverses_only_the_selection() {
        let mut buf = screen(&["abcdef", "ghijkl"]);
        highlight(&mut buf, &Selection { anchor: (4, 0), head: (1, 1) });
        let rev = |x, y| buf.cell((x, y)).unwrap().modifier.contains(Modifier::REVERSED);
        assert!(!rev(3, 0) && rev(4, 0) && rev(11, 0));
        assert!(rev(0, 1) && rev(1, 1) && !rev(2, 1));
    }

    #[test]
    fn a_click_selects_nothing() {
        assert!(Selection::at(3, 3).is_empty());
    }
}
