//! Markdown to terminal rows.
//!
//! A line-based renderer in the spirit of the TS/Python ones (`render.ts`, `cli/markdown.py`):
//! headings, bold/italic/strikethrough, inline code, fenced code blocks with simple syntax
//! highlighting, bullet and numbered lists, block quotes, rules, tables and links. Links keep
//! their target so the driver can mark them as OSC 8 hyperlinks. Output rows are laid out to
//! `width` columns; the caller adds the transcript's gutter.
//!
//! Streaming: an answer still arriving is rendered as its settled prefix (everything up to the
//! last blank line outside a code fence, cached) plus the tail, re-rendered each frame. The
//! split point is chosen so the two parts render exactly as the whole would.

use ratatui::style::{Modifier, Style};

use crate::highlight::{HlState, highlight_line, lang_for};
use crate::text::{Seg, WLine, WrapMode, sanitize, segs_width, truncate, width, wrap};
use crate::theme::Theme;

/// Render a whole Markdown document to rows of at most `width` columns.
pub fn render(text: &str, theme: &Theme, width: usize) -> Vec<WLine> {
    let text = sanitize(text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut r = Renderer { theme, width: width.max(4), out: &mut out };
    r.blocks(&lines);
    // No trailing blank rows.
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}

/// Where a streaming answer may be split: the byte offset just after the last blank line
/// that is outside a code fence (0 when there is none). Everything before it is settled.
pub fn settled_split(text: &str) -> usize {
    let mut in_fence: Option<(char, usize)> = None;
    let mut split = 0;
    let mut offset = 0;
    let mut prev_blank = false;
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        let end = offset + line.len();
        let has_newline = lines.peek().is_some();
        if let Some((ch, n)) = fence_marker(line) {
            match in_fence {
                None => in_fence = Some((ch, n)),
                Some((oc, on)) if oc == ch && n >= on && is_fence_close(line, ch) => in_fence = None,
                _ => {}
            }
        }
        let blank = line.trim().is_empty();
        if in_fence.is_none() && blank && has_newline && !prev_blank && offset > 0 {
            split = end + 1;
        }
        prev_blank = blank;
        offset = end + 1;
    }
    split.min(text.len())
}

fn fence_marker(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    if indent > 3 {
        return None;
    }
    let ch = t.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let n = t.chars().take_while(|c| *c == ch).count();
    (n >= 3).then_some((ch, n))
}

fn is_fence_close(line: &str, ch: char) -> bool {
    line.trim().chars().all(|c| c == ch)
}

struct Renderer<'a> {
    theme: &'a Theme,
    width: usize,
    out: &'a mut Vec<WLine>,
}

#[derive(Clone, Copy, PartialEq)]
enum ListKind {
    Bullet,
    Ordered,
}

impl Renderer<'_> {
    fn blank(&mut self) {
        if self.out.last().is_some_and(|l| l.width() > 0) {
            self.out.push(WLine::blank());
        }
    }

    fn blocks(&mut self, lines: &[&str]) {
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            // Fenced code.
            if let Some((ch, n)) = fence_marker(line) {
                let tag = line.trim_start().trim_start_matches(ch).split_whitespace().next().unwrap_or("");
                let mut body = Vec::new();
                i += 1;
                let mut closed = false;
                while i < lines.len() {
                    if let Some((c2, n2)) = fence_marker(lines[i])
                        && c2 == ch
                        && n2 >= n
                        && is_fence_close(lines[i], ch)
                    {
                        closed = true;
                        i += 1;
                        break;
                    }
                    body.push(lines[i]);
                    i += 1;
                }
                self.code_block(tag, &body, closed);
                continue;
            }
            // Table: a row with pipes followed by a divider row.
            if line.contains('|') && i + 1 < lines.len() && is_divider(lines[i + 1]) {
                let mut rows = vec![split_row(line)];
                i += 2;
                while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                    if !is_divider(lines[i]) {
                        rows.push(split_row(lines[i]));
                    }
                    i += 1;
                }
                self.table(&rows);
                continue;
            }
            self.line(line);
            i += 1;
        }
    }

    fn line(&mut self, line: &str) {
        let t = self.theme;
        if line.trim().is_empty() {
            self.blank();
            return;
        }
        let trimmed = line.trim();
        // Heading.
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            let body = trimmed[hashes..].trim().trim_end_matches('#').trim_end();
            let style = if hashes <= 2 { t.heading } else { t.strong };
            let segs = inline(body, style, t);
            if hashes == 1 && !self.out.is_empty() {
                self.blank();
            }
            self.push_wrapped(&segs, &[], &[], WrapMode::Word);
            return;
        }
        // Rule.
        if is_rule(trimmed) {
            let n = self.width.min(40);
            self.out.push(WLine::from_segs(&[Seg::new("─".repeat(n), t.accent_dim)]));
            return;
        }
        // Quote (nested '>' collapse to one bar per level).
        if trimmed.starts_with('>') {
            let mut body = trimmed;
            let mut depth = 0;
            while let Some(rest) = body.strip_prefix('>') {
                depth += 1;
                body = rest.strip_prefix(' ').unwrap_or(rest);
            }
            let bar: Vec<Seg> = (0..depth).map(|_| Seg::new("│ ", t.accent_dim)).collect();
            let segs = inline(body, t.quote, t);
            self.push_wrapped(&segs, &bar, &bar, WrapMode::Word);
            return;
        }
        // Lists.
        if let Some((indent, kind, marker, body)) = list_item(line) {
            let level = indent / 2;
            let pad = "  ".repeat(level.min(6));
            let marker_text = match kind {
                ListKind::Bullet => {
                    if level % 2 == 0 {
                        "•".to_string()
                    } else {
                        "◦".to_string()
                    }
                }
                ListKind::Ordered => marker,
            };
            let (body, check) = task_marker(body);
            let mut first =
                vec![Seg::plain(pad.clone()), Seg::new(marker_text.clone(), t.list_marker), Seg::plain(" ")];
            if let Some(done) = check {
                first.push(Seg::new(if done { "☑ " } else { "☐ " }, t.list_marker));
            }
            let hang = " ".repeat(segs_width(&first));
            let segs = inline(body, Style::default(), t);
            self.push_wrapped(&segs, &first, &[Seg::plain(hang)], WrapMode::Word);
            return;
        }
        // Paragraph line (kept as its own row: models write lines on purpose).
        let lead = line.len() - line.trim_start().len();
        let indent = " ".repeat(lead.min(8));
        let segs = inline(line.trim_start(), Style::default(), t);
        let pre = if indent.is_empty() { vec![] } else { vec![Seg::plain(indent)] };
        self.push_wrapped(&segs, &pre, &pre, WrapMode::Word);
    }

    fn push_wrapped(&mut self, segs: &[Seg], first: &[Seg], cont: &[Seg], mode: WrapMode) {
        self.out.extend(wrap(segs, self.width, first, cont, mode));
    }

    fn code_block(&mut self, tag: &str, body: &[&str], closed: bool) {
        let t = self.theme;
        let lang = lang_for(tag);
        let label = if tag.is_empty() { String::new() } else { format!(" {tag}") };
        self.out.push(WLine::from_segs(&[Seg::new("╭─", t.code_bar), Seg::new(label, t.faint)]));
        let mut st = HlState::default();
        let bar = [Seg::new("│ ", t.code_bar)];
        for line in body {
            let segs = highlight_line(line, lang.as_ref(), &mut st, t);
            self.out.extend(wrap(&segs, self.width, &bar, &bar, WrapMode::Char));
        }
        if closed {
            self.out.push(WLine::from_segs(&[Seg::new("╰─", t.code_bar)]));
        }
    }

    fn table(&mut self, rows: &[Vec<String>]) {
        let t = self.theme;
        let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let cells: Vec<Vec<Vec<Seg>>> = rows
            .iter()
            .enumerate()
            .map(|(ri, r)| {
                (0..cols)
                    .map(|c| {
                        let text = r.get(c).map(String::as_str).unwrap_or("");
                        inline(text, if ri == 0 { t.strong } else { Style::default() }, t)
                    })
                    .collect()
            })
            .collect();
        let mut widths: Vec<usize> =
            (0..cols).map(|c| cells.iter().map(|r| segs_width(&r[c])).max().unwrap_or(1).max(1)).collect();
        let gap = 2;
        if self.width < cols * 3 + gap * (cols - 1) {
            // Too narrow for columns: one wrapped line per row, cells separated by a bar.
            for (ri, row) in cells.iter().enumerate() {
                let mut segs: Vec<Seg> = Vec::new();
                for (c, cell) in row.iter().enumerate() {
                    if c > 0 {
                        segs.push(Seg::new(" │ ", t.accent_dim));
                    }
                    segs.extend(cell.iter().cloned());
                }
                self.push_wrapped(&segs, &[], &[], WrapMode::Word);
                if ri == 0 {
                    self.out
                        .push(WLine::from_segs(&[Seg::new("─".repeat(self.width.min(20)), t.accent_dim)]));
                }
            }
            return;
        }
        let avail = self.width - gap * (cols - 1);
        while widths.iter().sum::<usize>() > avail {
            // Shrink the widest column one step at a time.
            let (idx, w) = widths.iter().enumerate().max_by_key(|(_, w)| **w).map(|(i, w)| (i, *w)).unwrap();
            if w <= 3 {
                break;
            }
            widths[idx] -= 1;
        }
        for (ri, row) in cells.iter().enumerate() {
            let mut segs: Vec<Seg> = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                let fitted = fit_segs(cell, widths[c]);
                let w = segs_width(&fitted);
                segs.extend(fitted);
                if c + 1 < cols {
                    segs.push(Seg::plain(" ".repeat(widths[c] - w.min(widths[c]) + gap)));
                }
            }
            while segs.last().is_some_and(|s| s.text.trim().is_empty()) {
                segs.pop();
            }
            self.out.push(WLine::from_segs(&segs));
            if ri == 0 {
                let rule: Vec<Seg> = widths
                    .iter()
                    .enumerate()
                    .flat_map(|(c, w)| {
                        let mut v = vec![Seg::new("─".repeat(*w), t.accent_dim)];
                        if c + 1 < cols {
                            v.push(Seg::plain(" ".repeat(gap)));
                        }
                        v
                    })
                    .collect();
                self.out.push(WLine::from_segs(&rule));
            }
        }
    }
}

/// Cut styled text to `w` columns with an ellipsis.
fn fit_segs(segs: &[Seg], w: usize) -> Vec<Seg> {
    if segs_width(segs) <= w {
        return segs.to_vec();
    }
    let mut out = Vec::new();
    let mut left = w.saturating_sub(1);
    for s in segs {
        let sw = width(&s.text);
        if sw <= left {
            out.push(s.clone());
            left -= sw;
        } else {
            if left > 0 {
                let mut cut = truncate(&s.text, left + 1);
                cut.pop(); // drop truncate's own ellipsis
                out.push(Seg { text: cut, ..s.clone() });
            }
            break;
        }
    }
    out.push(Seg::plain("…"));
    out
}

fn is_rule(t: &str) -> bool {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn split_row(row: &str) -> Vec<String> {
    let mut t = row.trim();
    t = t.strip_prefix('|').unwrap_or(t);
    t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_divider(row: &str) -> bool {
    let cells = split_row(row);
    cells.len() > 1
        && cells.iter().all(|c| {
            let c = c.trim().trim_start_matches(':').trim_end_matches(':');
            c.len() >= 3 && c.chars().all(|ch| ch == '-')
        })
}

/// `(indent, kind, marker, body)` for a list item line.
fn list_item(line: &str) -> Option<(usize, ListKind, String, &str)> {
    let body = line.trim_start();
    let indent = line.len() - body.len();
    let mut chars = body.chars();
    let c = chars.next()?;
    if matches!(c, '-' | '*' | '+') && body[1..].starts_with(' ') {
        return Some((indent, ListKind::Bullet, String::new(), body[2..].trim_start()));
    }
    let digits = body.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 9 {
        let rest = &body[digits..];
        if (rest.starts_with(". ") || rest.starts_with(") ")) && rest.len() > 2 {
            return Some((
                indent,
                ListKind::Ordered,
                format!("{}.", &body[..digits]),
                rest[2..].trim_start(),
            ));
        }
    }
    None
}

fn task_marker(body: &str) -> (&str, Option<bool>) {
    if let Some(rest) = body.strip_prefix("[ ] ") {
        return (rest, Some(false));
    }
    if let Some(rest) = body.strip_prefix("[x] ").or_else(|| body.strip_prefix("[X] ")) {
        return (rest, Some(true));
    }
    (body, None)
}

/// Inline Markdown: `code`, **bold**, *italic*, ~~strike~~, [label](url), <url>, bare URLs.
pub fn inline(text: &str, base: Style, theme: &Theme) -> Vec<Seg> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out: Vec<Seg> = Vec::new();
    let mut buf = String::new();
    let mut bold = false;
    let mut italic: Option<char> = None;
    let mut strike = false;

    let style_now = |bold: bool, italic: bool, strike: bool| {
        let mut s = base;
        if bold {
            s = s.patch(theme.strong);
        }
        if italic {
            s = s.patch(theme.emphasis);
        }
        if strike {
            s = s.add_modifier(Modifier::CROSSED_OUT);
        }
        s
    };
    macro_rules! flush {
        () => {
            if !buf.is_empty() {
                let st = style_now(bold, italic.is_some(), strike);
                push_seg(&mut out, Seg::new(std::mem::take(&mut buf), st));
            }
        };
    }

    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let find_from = |from: usize, pat: &[char]| -> Option<usize> {
        if pat.is_empty() || from >= n {
            return None;
        }
        (from..=n.saturating_sub(pat.len())).find(|&k| chars[k..k + pat.len()] == *pat)
    };

    let mut i = 0;
    while i < n {
        let c = chars[i];
        // Escapes.
        if c == '\\' && i + 1 < n && "\\`*_{}[]()#+-.!~|<>".contains(chars[i + 1]) {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Inline code.
        if c == '`' {
            let ticks = chars[i..].iter().take_while(|c| **c == '`').count();
            let pat: Vec<char> = vec!['`'; ticks];
            if let Some(end) = find_from(i + ticks, &pat) {
                flush!();
                let code: String = chars[i + ticks..end].iter().collect();
                let code = if ticks > 1 { code.trim().to_string() } else { code };
                push_seg(&mut out, Seg::new(code, base.patch(theme.inline_code)));
                i = end + ticks;
                continue;
            }
            buf.extend(&chars[i..i + ticks]);
            i += ticks;
            continue;
        }
        // Links: [label](url)
        if c == '['
            && let Some(close) = find_from(i + 1, &[']', '('])
            && let Some(end) = find_from(close + 2, &[')'])
        {
            let label: String = chars[i + 1..close].iter().collect();
            let url: String = chars[close + 2..end].iter().collect();
            let url = url.split_whitespace().next().unwrap_or("").to_string();
            if !label.contains('\n') && !url.is_empty() {
                flush!();
                let st = style_now(bold, italic.is_some(), strike).patch(theme.link);
                for s in inline(&label, Style::default(), theme) {
                    push_seg(&mut out, Seg::link(s.text, st.patch(s.style), &url));
                }
                i = end + 1;
                continue;
            }
        }
        // Autolinks <https://…> and bare URLs.
        if c == '<'
            && let Some(end) = find_from(i + 1, &['>'])
        {
            let inner: String = chars[i + 1..end].iter().collect();
            if inner.starts_with("http://") || inner.starts_with("https://") {
                flush!();
                let st = style_now(bold, italic.is_some(), strike).patch(theme.link);
                push_seg(&mut out, Seg::link(inner.clone(), st, &inner));
                i = end + 1;
                continue;
            }
        }
        if (c == 'h' || c == 'w') && (i == 0 || !is_word(chars[i - 1])) {
            let rest: String = chars[i..(i + 8).min(n)].iter().collect();
            if rest.starts_with("https://") || rest.starts_with("http://") || rest.starts_with("www.") {
                let mut j = i;
                while j < n && !chars[j].is_whitespace() && chars[j] != '<' && chars[j] != '>' {
                    j += 1;
                }
                // Trailing punctuation is not part of the link.
                while j > i && ")]}\"',.;:!?".contains(chars[j - 1]) {
                    if chars[j - 1] == ')' && chars[i..j].iter().filter(|c| **c == '(').count() > 0 {
                        break;
                    }
                    j -= 1;
                }
                let label: String = chars[i..j].iter().collect();
                if label.len() > 7 {
                    flush!();
                    let url =
                        if label.starts_with("www.") { format!("https://{label}") } else { label.clone() };
                    let st = style_now(bold, italic.is_some(), strike).patch(theme.link);
                    push_seg(&mut out, Seg::link(label, st, &url));
                    i = j;
                    continue;
                }
            }
        }
        // Bold: ** or __ (underscores only at word edges).
        if (c == '*' || c == '_') && i + 1 < n && chars[i + 1] == c {
            let left_ok = c == '*' || i == 0 || !is_word(chars[i - 1]);
            let right_ok = c == '*' || i + 2 >= n || !is_word(chars[i + 2]);
            if bold && right_ok {
                flush!();
                bold = false;
                i += 2;
                continue;
            }
            if !bold
                && left_ok
                && i + 2 < n
                && !chars[i + 2].is_whitespace()
                && find_from(i + 3, &[c, c]).is_some()
            {
                flush!();
                bold = true;
                i += 2;
                continue;
            }
        }
        // Strikethrough.
        if c == '~' && i + 1 < n && chars[i + 1] == '~' {
            if strike {
                flush!();
                strike = false;
                i += 2;
                continue;
            }
            if find_from(i + 2, &['~', '~']).is_some() {
                flush!();
                strike = true;
                i += 2;
                continue;
            }
        }
        // Italic: * or _ (underscores only at word edges).
        if c == '*' || c == '_' {
            if italic == Some(c) {
                let right_ok = c == '*' || i + 1 >= n || !is_word(chars[i + 1]);
                if right_ok && i > 0 && !chars[i - 1].is_whitespace() {
                    flush!();
                    italic = None;
                    i += 1;
                    continue;
                }
            } else if italic.is_none() {
                let left_ok = c == '*' || i == 0 || !is_word(chars[i - 1]);
                let opens = i + 1 < n && !chars[i + 1].is_whitespace() && chars[i + 1] != c;
                let closer = (i + 2..n).any(|k| {
                    chars[k] == c
                        && !chars[k - 1].is_whitespace()
                        && (c == '*' || k + 1 >= n || !is_word(chars[k + 1]))
                        && (k + 1 >= n || chars[k + 1] != c || c == '_')
                });
                if left_ok && opens && closer {
                    flush!();
                    italic = Some(c);
                    i += 1;
                    continue;
                }
            }
        }
        buf.push(c);
        i += 1;
    }
    flush!();
    if out.is_empty() {
        out.push(Seg::new("", base));
    }
    out
}

fn push_seg(out: &mut Vec<Seg>, seg: Seg) {
    if seg.text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == seg.style
        && last.link == seg.link
    {
        last.text.push_str(&seg.text);
        return;
    }
    out.push(seg);
}

/// The plain text of a Markdown answer, for the clipboard: the source, with no markup tricks.
pub fn plain(text: &str) -> String {
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, w: usize) -> Vec<String> {
        render(text, &Theme::plain(), w).iter().map(|l| l.text()).collect()
    }

    fn segs(text: &str) -> Vec<Seg> {
        inline(text, Style::default(), &Theme::default_dark())
    }

    #[test]
    fn headings_lists_quotes() {
        let r = rows("# Title\nText here\n- one\n- two\n  - nested\n1. first\n> quoted", 40);
        assert_eq!(r, vec!["Title", "Text here", "• one", "• two", "  ◦ nested", "1. first", "│ quoted"]);
    }

    #[test]
    fn bold_italic_code_styles() {
        let t = Theme::default_dark();
        let s = segs("a **bold** and *it* and `code`");
        assert!(s.iter().any(|x| x.text == "bold" && x.style.add_modifier.contains(Modifier::BOLD)));
        assert!(s.iter().any(|x| x.text == "it" && x.style.add_modifier.contains(Modifier::ITALIC)));
        assert!(s.iter().any(|x| x.text == "code" && x.style.fg == t.inline_code.fg));
        let text: String = s.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(text, "a bold and it and code");
    }

    #[test]
    fn snake_case_keeps_underscores() {
        let s = segs("call delegate_task and snake_case_names");
        let text: String = s.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(text, "call delegate_task and snake_case_names");
    }

    #[test]
    fn unclosed_markers_stay_literal() {
        let s = segs("2 * 3 = 6 and **unfinished");
        let text: String = s.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(text, "2 * 3 = 6 and **unfinished");
    }

    #[test]
    fn links_carry_their_target() {
        let s = segs("see [the docs](https://example.com/docs) or https://x.io/a.");
        let docs = s.iter().find(|x| x.text == "the docs").unwrap();
        assert_eq!(docs.link.as_deref(), Some("https://example.com/docs"));
        let bare = s.iter().find(|x| x.text == "https://x.io/a").unwrap();
        assert_eq!(bare.link.as_deref(), Some("https://x.io/a"));
        assert!(s.last().unwrap().text.ends_with('.'));
    }

    #[test]
    fn code_block_with_language() {
        let r = rows("```rust\nfn main() {}\n```", 40);
        assert_eq!(r, vec!["╭─ rust", "│ fn main() {}", "╰─"]);
        // Inside a fence nothing is read as Markdown.
        let r = rows("```\n# not a heading\n**x**\n```", 40);
        assert_eq!(r, vec!["╭─", "│ # not a heading", "│ **x**", "╰─"]);
    }

    #[test]
    fn code_wraps_by_character() {
        let r = rows("```\nabcdefghij\n```", 6);
        assert_eq!(r, vec!["╭─", "│ abcd", "│ efgh", "│ ij", "╰─"]);
    }

    #[test]
    fn tables_align() {
        let r = rows("| a | bb |\n|---|---|\n| ccc | d |", 40);
        assert_eq!(r, vec!["a    bb", "───  ──", "ccc  d"]);
    }

    #[test]
    fn rules_and_blank_lines_collapse() {
        let r = rows("a\n\n\n\nb\n---", 10);
        assert_eq!(r, vec!["a", "", "b", "──────────"]);
    }

    #[test]
    fn wrapped_list_items_hang() {
        let r = rows("- alpha beta gamma delta", 12);
        assert_eq!(r, vec!["• alpha beta", "  gamma", "  delta"]);
    }

    #[test]
    fn rows_never_exceed_width() {
        let text = "# A very long heading that wraps around\n\nSome **bold** text with `code` and a https://very.long.example.com/path/to/a/page link.\n\n| col one | col two | col three |\n|---|---|---|\n| aaaaaaaaaaaaaaa | bbbbbbbbbbbbbbbbbbbb | cccccccccccccccc |\n\n```py\nprint('a very long line of python code that wraps')\n```";
        for w in [8, 13, 20, 37, 80] {
            for row in render(text, &Theme::default_dark(), w) {
                assert!(row.width() <= w, "width {w}: {:?}", row.text());
            }
        }
    }

    #[test]
    fn settled_split_points() {
        assert_eq!(settled_split("hello"), 0);
        assert_eq!(settled_split("para one\n\npara two"), 10);
        // A blank line inside an open fence is not a split point.
        let t = "intro\n\n```\ncode\n\nmore";
        assert_eq!(settled_split(t), 7);
        let closed = "```\na\n\nb\n```\n\nafter";
        assert_eq!(&closed[settled_split(closed)..], "after");
    }

    #[test]
    fn split_render_equals_whole_render() {
        let t = Theme::default_dark();
        let text = "# Head\n\nfirst para with **bold**\n\n- a\n- b\n\n```rs\nlet x = 1;\n\nlet y = 2;\n```\n\ntail text";
        let at = settled_split(text);
        let mut parts = render(&text[..at], &t, 30);
        parts.push(WLine::blank());
        parts.extend(render(&text[at..], &t, 30));
        assert_eq!(parts, render(text, &t, 30));
    }
}
