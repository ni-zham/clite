//! Tolerant patch matching and V4A multi-file patch parsing (port of `tools/patching.py`).
//!
//! * **Tolerance chain**: when `old_string` is not found verbatim, progressively looser
//!   normalisations are tried (trailing whitespace, indentation, smart quotes, blank lines).
//!   A rung is accepted only when its match is unique; an ambiguous rung stops the chain.
//! * **V4A**: `*** Update/Add/Delete File` blocks touching several files. Applying them (with
//!   the gate and rollback) lives in `tools::patch`.

use once_cell::sync::Lazy;
use regex::Regex;

/// Outcome of a tolerant search for `old` inside `content`. `span` is in byte offsets of the
/// original content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchResult {
    pub found: bool,
    pub span: Option<(usize, usize)>,
    /// "exact" / "trailing_ws" / "indent" / "smart_quotes" / "blank_lines" / "".
    pub level: &'static str,
    /// How many candidates the deciding rung saw (0 when nothing matched at all).
    pub matches: usize,
}

fn smart_quote(c: char) -> Option<char> {
    Some(match c {
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{2032}' => '\'',
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{2033}' | '\u{00ab}' | '\u{00bb}' => '"',
        '\u{2013}' | '\u{2014}' => '-',
        '\u{00a0}' => ' ',
        _ => return None,
    })
}

fn smart_quote_normalize(text: &str) -> String {
    text.chars().map(|c| smart_quote(c).unwrap_or(c)).collect()
}

static BLANK_RUNS: Lazy<Regex> = Lazy::new(|| Regex::new(r"\n[ \t]*\n(?:[ \t]*\n)+").unwrap());

fn blank_line_normalize(text: &str) -> String {
    BLANK_RUNS.replace_all(text, "\n\n").into_owned()
}

fn rstrip_lines(text: &str) -> String {
    crate::util::splitlines(text).iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n")
}

fn strip_lines(text: &str) -> String {
    crate::util::splitlines(text).iter().map(|l| l.trim()).collect::<Vec<_>>().join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rung {
    TrailingWs,
    Indent,
    SmartQuotes,
    BlankLines,
}

impl Rung {
    const ALL: [Rung; 4] = [Rung::TrailingWs, Rung::Indent, Rung::SmartQuotes, Rung::BlankLines];
    fn level(self) -> &'static str {
        match self {
            Rung::TrailingWs => "trailing_ws",
            Rung::Indent => "indent",
            Rung::SmartQuotes => "smart_quotes",
            Rung::BlankLines => "blank_lines",
        }
    }
    fn apply(self, text: &str) -> String {
        match self {
            Rung::TrailingWs => rstrip_lines(text),
            Rung::Indent => strip_lines(text),
            Rung::SmartQuotes => smart_quote_normalize(text),
            Rung::BlankLines => blank_line_normalize(text),
        }
    }
}

/// The normalised text and, for each of its characters, the index of the original character
/// (as a char index into `chars`) it came from.
fn normalise_with_origin(chars: &[char], text: &str, rung: Rung) -> (String, Vec<usize>) {
    let normalised = rung.apply(text);
    let mut origin = Vec::with_capacity(normalised.len());
    let mut kept = String::with_capacity(normalised.len());
    let mut ti = 0;
    let n = chars.len();
    'outer: for ch in normalised.chars() {
        while ti < n {
            let original = chars[ti];
            if original == ch || (rung == Rung::SmartQuotes && smart_quote(original) == Some(ch)) {
                kept.push(ch);
                origin.push(ti);
                ti += 1;
                continue 'outer;
            }
            ti += 1;
        }
        break;
    }
    (kept, origin)
}

fn expand_to_line_span(content: &str, start: usize, end: usize) -> (usize, usize) {
    let new_start = content[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let new_end = content[end.min(content.len())..].find('\n').map(|i| end + i + 1).unwrap_or(content.len());
    (new_start, new_end)
}

/// Find a unique place in `content` matching `old`, exactly or through the tolerance chain.
pub fn find_tolerant_match(content: &str, old: &str) -> MatchResult {
    let count = if old.is_empty() { 0 } else { content.matches(old).count() };
    if count == 1 {
        let start = content.find(old).unwrap();
        return MatchResult {
            found: true,
            span: Some((start, start + old.len())),
            level: "exact",
            matches: 1,
        };
    }
    if count > 1 {
        return MatchResult { found: false, span: None, level: "exact", matches: count };
    }
    let needle_base = old.trim_matches('\n');
    let chars: Vec<char> = content.chars().collect();
    // byte offset of each char (plus the end)
    let mut offsets: Vec<usize> = content.char_indices().map(|(i, _)| i).collect();
    offsets.push(content.len());
    for rung in Rung::ALL {
        let norm_needle = rung.apply(needle_base);
        if norm_needle.trim().is_empty() {
            continue;
        }
        let (norm_content, origin) = normalise_with_origin(&chars, content, rung);
        // char index of each byte position in norm_content
        let norm_char_starts: Vec<usize> = norm_content.char_indices().map(|(i, _)| i).collect();
        let needle_chars = norm_needle.chars().count();
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        let mut from = 0;
        while from <= norm_content.len() {
            let Some(pos) = norm_content[from..].find(&norm_needle) else { break };
            let byte_pos = from + pos;
            let start_char = norm_char_starts.partition_point(|&b| b < byte_pos);
            candidates.push((start_char, start_char + needle_chars));
            // next char boundary after byte_pos
            from = byte_pos + norm_content[byte_pos..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        }
        if candidates.len() == 1 {
            let (start, end) = candidates[0];
            let orig_start_char = origin[start];
            let orig_end_char =
                if end > 0 && end - 1 < origin.len() { origin[end - 1] + 1 } else { orig_start_char };
            let (s, e) = expand_to_line_span(content, offsets[orig_start_char], offsets[orig_end_char]);
            return MatchResult { found: true, span: Some((s, e)), level: rung.level(), matches: 1 };
        }
        if !candidates.is_empty() {
            return MatchResult { found: false, span: None, level: rung.level(), matches: candidates.len() };
        }
    }
    MatchResult { found: false, span: None, level: "", matches: 0 }
}

/// Drop `new` in at `span`, keeping the original's trailing-newline behaviour.
pub fn apply_replacement(content: &str, span: (usize, usize), new: &str) -> String {
    let matched = &content[span.0..span.1];
    let mut replacement = new.to_string();
    if !(new.ends_with('\n') || !matched.ends_with('\n')) {
        replacement.push('\n');
    }
    format!("{}{}{}", &content[..span.0], replacement, &content[span.1..])
}

// ── V4A parsing ──────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchHunk {
    /// "update" | "add" | "delete"
    pub op: String,
    pub path: String,
    pub context: String,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

/// Python's `repr()` of a string (single-quoted unless it holds a single quote only).
pub(crate) fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn parse_header(header: &str, line: &str) -> Result<(String, String), String> {
    let body = &header[4..];
    let (label, path) = if let Some((l, p)) = body.split_once(':') {
        (l.to_string(), p.to_string())
    } else {
        let mut parts = body.split_whitespace();
        let first = parts.next();
        let rest: Vec<&str> = parts.collect();
        match first {
            Some(f) if !rest.is_empty() => (f.to_string(), rest.join(" ")),
            _ => return Err(format!("malformed file header: {}", py_repr(line))),
        }
    };
    let op = label.trim().to_lowercase();
    let path = path.trim().to_string();
    if !matches!(op.as_str(), "update file" | "add file" | "delete file") {
        return Err(format!("unknown patch op {}; expected Update/Add/Delete File", py_repr(&label)));
    }
    if path.is_empty() {
        return Err(format!("file header missing a path: {}", py_repr(line)));
    }
    Ok((op.split_whitespace().next().unwrap().to_string(), path))
}

/// Parse V4A text into hunks; `Err` carries the message for the model.
pub fn parse_v4a_patch(text: &str) -> Result<Vec<PatchHunk>, String> {
    let lines = crate::util::splitlines(text);
    let mut hunks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let stripped = lines[i].trim();
        i += 1;
        if !stripped.starts_with("*** ") {
            continue;
        }
        let (op, path) = parse_header(stripped, lines[i - 1])?;
        let mut context = String::new();
        if i < lines.len() && lines[i].trim_start().starts_with("@@") && lines[i].trim_end().ends_with("@@") {
            context = lines[i].trim().to_string();
            i += 1;
        }
        let mut removed = Vec::new();
        let mut added = Vec::new();
        while i < lines.len() && !lines[i].starts_with("*** ") {
            let body = lines[i];
            if let Some(rest) = body.strip_prefix('-') {
                removed.push(rest.to_string());
            } else if let Some(rest) = body.strip_prefix('+') {
                added.push(rest.to_string());
            } else if !body.starts_with(' ') && !body.trim().is_empty() {
                return Err(format!("unexpected line in hunk for {path}: {}", py_repr(body)));
            }
            i += 1;
        }
        hunks.push(PatchHunk { op, path, context, removed, added });
    }
    if hunks.is_empty() {
        return Err("patch contains no file headers".into());
    }
    Ok(hunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_and_missing() {
        let m = find_tolerant_match("alpha\nbeta\n", "beta");
        assert_eq!(m.level, "exact");
        assert!(m.found);
        let m = find_tolerant_match("alpha\n", "zzz");
        assert!(!m.found);
        assert_eq!(m.matches, 0);
    }

    #[test]
    fn indentation_rung() {
        let content = "def f():\n    if x:\n        return 1\n";
        let m = find_tolerant_match(content, "if x:\n    return 1");
        assert!(m.found, "{m:?}");
        assert_eq!(m.level, "indent");
        let out = apply_replacement(content, m.span.unwrap(), "    if y:\n        return 2");
        assert_eq!(out, "def f():\n    if y:\n        return 2\n");
    }

    #[test]
    fn smart_quotes_and_trailing_ws() {
        let m = find_tolerant_match("say(\"hi\")\n", "say(\u{201c}hi\u{201d})");
        assert!(m.found);
        assert_eq!(m.level, "smart_quotes");
        let m = find_tolerant_match("a = 1   \nb = 2\n", "a = 1\nb = 2");
        assert!(m.found);
        assert_eq!(m.level, "trailing_ws");
        let m = find_tolerant_match("x = 1  \ny\nx = 1  \n", "x = 1\n");
        assert!(!m.found);
        assert_eq!(m.matches, 2);
    }

    #[test]
    fn blank_lines_rung() {
        let content = "one\n\n\n\ntwo\n";
        let m = find_tolerant_match(content, "one\n\ntwo");
        assert!(m.found);
        assert_eq!(m.level, "blank_lines");
    }

    #[test]
    fn v4a_parse() {
        let hunks =
            parse_v4a_patch("*** Update File: a.txt\n@@ ctx @@\n-old\n+new\n keep\n*** Delete File: b\n")
                .unwrap();
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].op, "update");
        assert_eq!(hunks[0].removed, vec!["old"]);
        assert_eq!(hunks[0].added, vec!["new"]);
        assert_eq!(hunks[1].op, "delete");
        assert!(parse_v4a_patch("nothing").is_err());
        assert!(parse_v4a_patch("*** Update File: a\nbogus\n").unwrap_err().contains("unexpected line"));
        assert!(parse_v4a_patch("*** Rename File: a\n").unwrap_err().contains("unknown patch op"));
    }
}
