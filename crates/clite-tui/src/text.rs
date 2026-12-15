//! Styled text, display widths and wrapping.
//!
//! The transcript is laid out here, not by ratatui's `Paragraph`: every item is turned into
//! wrapped visual lines once per (item version, width) and cached, so streaming a long answer
//! or resizing re-wraps only what changed. A `Seg` may carry a link target; the wrapped line
//! keeps where each link landed so the driver can mark it as an OSC 8 hyperlink.

use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A run of text in one style, optionally a link.
#[derive(Debug, Clone, PartialEq)]
pub struct Seg {
    pub text: String,
    pub style: Style,
    pub link: Option<Arc<str>>,
}

impl Seg {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Seg { text: text.into(), style, link: None }
    }
    pub fn plain(text: impl Into<String>) -> Self {
        Seg::new(text, Style::default())
    }
    pub fn link(text: impl Into<String>, style: Style, url: &str) -> Self {
        Seg { text: text.into(), style, link: Some(Arc::from(url)) }
    }
}

/// Where a link landed on a wrapped line.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkSpan {
    pub col: u16,
    pub width: u16,
    pub url: Arc<str>,
    pub text: String,
    pub style: Style,
}

/// One visual row.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WLine {
    pub line: Line<'static>,
    pub links: Vec<LinkSpan>,
}

impl WLine {
    pub fn blank() -> Self {
        WLine::default()
    }
    pub fn from_segs(segs: &[Seg]) -> Self {
        let mut out = WLine::default();
        let mut col = 0usize;
        for s in segs {
            if s.text.is_empty() {
                continue;
            }
            let w = width(&s.text);
            if let Some(url) = &s.link {
                out.links.push(LinkSpan {
                    col: col as u16,
                    width: w as u16,
                    url: url.clone(),
                    text: s.text.clone(),
                    style: s.style,
                });
            }
            col += w;
            out.line.spans.push(Span::styled(s.text.clone(), s.style));
        }
        out
    }
    /// The row's text without styles.
    pub fn text(&self) -> String {
        self.line.spans.iter().map(|s| s.content.as_ref()).collect()
    }
    pub fn width(&self) -> usize {
        self.line.spans.iter().map(|s| width(&s.content)).sum()
    }
}

/// Display width of `s` in terminal columns.
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Replace tabs with spaces and drop control characters that would move the cursor.
pub fn sanitize(s: &str) -> String {
    if !s.chars().any(|c| c.is_control() && c != '\n') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            '\r' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// `s` cut to `max` columns, ending in `…` when it was cut.
pub fn truncate(s: &str, max: usize) -> String {
    truncate_with(s, max, "…")
}

pub fn truncate_with(s: &str, max: usize, ellipsis: &str) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    let ew = width(ellipsis);
    if max <= ew {
        return ellipsis.graphemes(true).take(max).collect();
    }
    let room = max - ew;
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = width(g);
        if w + gw > room {
            break;
        }
        out.push_str(g);
        w += gw;
    }
    out.push_str(ellipsis);
    out
}

/// `s` cut from the front to `max` columns (`…` + the end): paths keep their last part.
pub fn truncate_front(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let room = max - 1;
    let gs: Vec<&str> = s.graphemes(true).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut w = 0;
    for g in gs.iter().rev() {
        let gw = width(g);
        if w + gw > room {
            break;
        }
        kept.push(g);
        w += gw;
    }
    kept.reverse();
    format!("…{}", kept.concat())
}

/// Pad `s` with spaces to `w` columns.
pub fn pad(s: &str, w: usize) -> String {
    let cur = width(s);
    if cur >= w { s.to_string() } else { format!("{s}{}", " ".repeat(w - cur)) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    /// Break at spaces; a word longer than a row breaks anywhere.
    Word,
    /// Break anywhere (code).
    Char,
}

struct G<'a> {
    g: &'a str,
    w: usize,
    seg: usize,
    space: bool,
}

/// Wrap one logical line to `total` columns. The first row starts with `first`, the rest with
/// `cont` (a hanging indent). The prefixes' widths come off the room the text has.
pub fn wrap(segs: &[Seg], total: usize, first: &[Seg], cont: &[Seg], mode: WrapMode) -> Vec<WLine> {
    let fw = segs_width(first);
    let cw = segs_width(cont);
    let room_first = total.saturating_sub(fw).max(1);
    let room_cont = total.saturating_sub(cw).max(1);

    let mut gs: Vec<G> = Vec::new();
    for (i, s) in segs.iter().enumerate() {
        for g in s.text.graphemes(true) {
            let space = g == " ";
            gs.push(G { g, w: width(g), seg: i, space });
        }
    }

    // Rows as ranges of graphemes.
    let mut rows: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut col = 0usize;
    let room = |rows: &Vec<(usize, usize)>| if rows.is_empty() { room_first } else { room_cont };
    while i < gs.len() {
        let r = room(&rows);
        match mode {
            WrapMode::Char => {
                if col + gs[i].w > r && col > 0 {
                    rows.push((start, i));
                    start = i;
                    col = 0;
                    continue;
                }
                col += gs[i].w;
                i += 1;
            }
            WrapMode::Word => {
                if gs[i].space {
                    if col == 0 && !rows.is_empty() && start == i {
                        // Leading space on a continuation row: drop it.
                        i += 1;
                        start = i;
                        continue;
                    }
                    if col + gs[i].w > r {
                        // Break at this space, which is dropped.
                        rows.push((start, i));
                        i += 1;
                        start = i;
                        col = 0;
                        continue;
                    }
                    col += gs[i].w;
                    i += 1;
                    continue;
                }
                // A word: the run of non-space graphemes from i.
                let mut j = i;
                let mut ww = 0;
                while j < gs.len() && !gs[j].space {
                    ww += gs[j].w;
                    j += 1;
                }
                if col + ww <= r {
                    col += ww;
                    i = j;
                    continue;
                }
                if ww <= room_cont && col > 0 {
                    // Fits on a fresh row.
                    let mut end = i;
                    // Trailing spaces before the word belong to the old row; trim them.
                    while end > start && gs[end - 1].space {
                        end -= 1;
                    }
                    rows.push((start, end));
                    start = i;
                    col = 0;
                    continue;
                }
                // Longer than a row: break inside it.
                while i < j {
                    let r = room(&rows);
                    if col + gs[i].w > r && col > 0 {
                        rows.push((start, i));
                        start = i;
                        col = 0;
                        continue;
                    }
                    col += gs[i].w;
                    i += 1;
                }
            }
        }
    }
    rows.push((start, gs.len()));

    rows.into_iter()
        .enumerate()
        .map(|(n, (a, b))| {
            let mut out: Vec<Seg> = if n == 0 { first.to_vec() } else { cont.to_vec() };
            let mut cur: Option<(usize, String)> = None;
            for g in &gs[a..b] {
                match &mut cur {
                    Some((seg, text)) if *seg == g.seg => text.push_str(g.g),
                    _ => {
                        if let Some((seg, text)) = cur.take() {
                            out.push(Seg { text, style: segs[seg].style, link: segs[seg].link.clone() });
                        }
                        cur = Some((g.seg, g.g.to_string()));
                    }
                }
            }
            if let Some((seg, text)) = cur.take() {
                out.push(Seg { text, style: segs[seg].style, link: segs[seg].link.clone() });
            }
            WLine::from_segs(&out)
        })
        .collect()
}

pub fn segs_width(segs: &[Seg]) -> usize {
    segs.iter().map(|s| width(&s.text)).sum()
}

/// Plain text wrapped by words to `w` columns.
pub fn wrap_plain(text: &str, w: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        for row in wrap(&[Seg::plain(line)], w, &[], &[], WrapMode::Word) {
            out.push(row.text());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rows: &[WLine]) -> Vec<String> {
        rows.iter().map(|r| r.text()).collect()
    }

    #[test]
    fn widths() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("❯"), 1);
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("hello world", 8), "hello w…");
        assert_eq!(truncate("hi", 8), "hi");
        assert_eq!(truncate("日本語テキスト", 5), "日本…");
        assert_eq!(truncate_front("/home/user/project/src", 10), "…oject/src");
    }

    #[test]
    fn word_wrap_breaks_at_spaces() {
        let rows = wrap(&[Seg::plain("the quick brown fox jumps")], 10, &[], &[], WrapMode::Word);
        assert_eq!(texts(&rows), vec!["the quick", "brown fox", "jumps"]);
        for r in &rows {
            assert!(r.width() <= 10);
        }
    }

    #[test]
    fn hanging_indent() {
        let rows = wrap(
            &[Seg::plain("aaa bbb ccc ddd")],
            9,
            &[Seg::plain("- ")],
            &[Seg::plain("  ")],
            WrapMode::Word,
        );
        assert_eq!(texts(&rows), vec!["- aaa bbb", "  ccc ddd"]);
    }

    #[test]
    fn long_words_break_anywhere() {
        let rows = wrap(&[Seg::plain("abcdefghijkl")], 5, &[], &[], WrapMode::Word);
        assert_eq!(texts(&rows), vec!["abcde", "fghij", "kl"]);
    }

    #[test]
    fn char_wrap_keeps_spaces() {
        let rows = wrap(&[Seg::plain("ab  cd ef")], 4, &[], &[], WrapMode::Char);
        assert_eq!(texts(&rows), vec!["ab  ", "cd e", "f"]);
    }

    #[test]
    fn wide_chars_never_overflow() {
        let rows = wrap(&[Seg::plain("日本語日本語")], 5, &[], &[], WrapMode::Word);
        for r in &rows {
            assert!(r.width() <= 5, "{:?}", r.text());
        }
        assert_eq!(rows.iter().map(|r| r.text()).collect::<String>(), "日本語日本語");
    }

    #[test]
    fn styles_and_links_survive() {
        let url = "https://example.com";
        let segs = vec![Seg::plain("see "), Seg::link("the site", Style::default(), url), Seg::plain(" now")];
        let rows = wrap(&segs, 80, &[Seg::plain("  ")], &[], WrapMode::Word);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].links.len(), 1);
        assert_eq!(rows[0].links[0].col, 6);
        assert_eq!(rows[0].links[0].text, "the site");
    }

    #[test]
    fn empty_line_gives_one_row() {
        let rows = wrap(&[], 10, &[Seg::plain("> ")], &[], WrapMode::Word);
        assert_eq!(texts(&rows), vec!["> "]);
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("a\tb\x1b[31mc\r\n"), "a    b[31mc\n");
    }
}
