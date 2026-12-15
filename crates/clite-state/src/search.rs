//! Message search helpers: the text a message is indexed by, and turning user text into a
//! query that can never be read as FTS5 or `LIKE` syntax.
//!
//! Port of `clite/state/search.py`. Every FTS term is quoted (embedded quotes doubled), so
//! `AND`, `NOT`, `*`, `col:` and parentheses are plain words. Terms with no letter or digit
//! (a lone `-`, an emoji) are left out of the FTS expression: the `unicode61` tokenizer
//! would turn them into an empty phrase, which matches nothing and would sink the whole
//! query. Such terms are still honoured by the `LIKE` fallback.

use clite_core::Message;
use serde_json::Value;

/// Snippet markers around a match (same as the Python build).
pub const MARK_OPEN: &str = ">>";
pub const MARK_CLOSE: &str = "<<";
pub const ELLIPSIS: &str = " … ";

/// The plain text of a message for the search index: its content plus the `text` parts of
/// a multimodal message. Image data never enters the index. `None` when there are no words.
pub fn search_text_of(message: &Message) -> Option<String> {
    let mut pieces: Vec<&str> = Vec::new();
    if let Some(content) = message.content.as_deref().filter(|c| !c.is_empty()) {
        pieces.push(content);
    }
    if let Some(parts) = &message.parts {
        let texts = parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str));
        for text in texts {
            if !text.is_empty() && !pieces.contains(&text) {
                pieces.push(text);
            }
        }
    }
    if pieces.is_empty() { None } else { Some(pieces.join("\n")) }
}

/// Tool call names and arguments, for the index (no JSON keys, so "name" or "id" do not
/// match every assistant message that called a tool).
pub fn tool_text_of(message: &Message) -> Option<String> {
    if message.tool_calls.is_empty() {
        return None;
    }
    Some(
        message
            .tool_calls
            .iter()
            .map(|call| format!("{} {}", call.name, call.arguments))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Whitespace-separated terms of `query`.
pub fn terms(query: &str) -> Vec<&str> {
    query.split_whitespace().collect()
}

/// A term the FTS tokenizer can see at least one token in.
fn indexable(term: &str) -> bool {
    term.chars().any(char::is_alphanumeric)
}

/// Quote every term so user text can never be read as FTS5 syntax.
///
/// Terms are implicitly ANDed, or joined with `OR` when `match_any` is set. With
/// `prefix_from > 0`, a term at least that many characters long also matches longer words.
/// Returns `""` when no term has anything to index (the caller then uses `LIKE`).
pub fn fts_query(query: &str, match_any: bool, prefix_from: usize) -> String {
    let quoted: Vec<String> = terms(query)
        .into_iter()
        .filter(|term| indexable(term))
        .map(|term| {
            let star = if prefix_from > 0 && term.chars().count() >= prefix_from { "*" } else { "" };
            format!("\"{}\"{star}", term.replace('"', "\"\""))
        })
        .collect();
    quoted.join(if match_any { " OR " } else { " " })
}

/// `text` as a literal inside a `LIKE` pattern that declares `ESCAPE '\'`.
pub fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// A short excerpt of `text` around the first of `terms` it contains (ASCII-case-insensitive,
/// as `LIKE` is), with the match wrapped in [`MARK_OPEN`]/[`MARK_CLOSE`]. Used for hits the
/// `LIKE` fallback found, where FTS5's `snippet()` is not available.
pub fn like_snippet(text: &str, terms: &[&str], context_chars: usize) -> String {
    let lowered = text.to_ascii_lowercase(); // same byte offsets as `text`
    let found = terms
        .iter()
        .filter(|t| !t.is_empty())
        .filter_map(|t| lowered.find(&t.to_ascii_lowercase()).map(|at| (at, t.len())))
        .min_by_key(|(at, _)| *at);
    let Some((start, len)) = found else {
        let head: String = text.chars().take(context_chars * 2).collect();
        return if head.len() < text.len() { format!("{head}{ELLIPSIS}") } else { head };
    };
    let end = start + len;
    let before: String = {
        let chars: Vec<char> = text[..start].chars().collect();
        let from = chars.len().saturating_sub(context_chars);
        let s: String = chars[from..].iter().collect();
        if from > 0 { format!("{ELLIPSIS}{}", s.trim_start()) } else { s }
    };
    let after: String = {
        let rest = &text[end..];
        let s: String = rest.chars().take(context_chars).collect();
        if s.len() < rest.len() { format!("{}{ELLIPSIS}", s.trim_end()) } else { s }
    };
    format!("{before}{MARK_OPEN}{}{MARK_CLOSE}{after}", &text[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_term_is_quoted() {
        assert_eq!(fts_query("deploy AND rollback", false, 0), r#""deploy" "AND" "rollback""#);
        assert_eq!(fts_query(r#"say "hi""#, false, 0), r#""say" """hi""""#);
        assert_eq!(fts_query("a b", true, 0), r#""a" OR "b""#);
        assert_eq!(fts_query("work answer x", false, 4), r#""work"* "answer"* "x""#);
        assert_eq!(fts_query("col:on (paren", false, 0), r#""col:on" "(paren""#);
    }

    #[test]
    fn terms_without_words_are_left_to_like() {
        assert_eq!(fts_query("- 🎉 ()", false, 0), "");
        assert_eq!(fts_query("party 🎉", false, 0), r#""party""#);
        assert_eq!(fts_query("東京", false, 0), r#""東京""#);
        assert_eq!(fts_query("   ", false, 0), "");
    }

    #[test]
    fn like_wildcards_are_literal() {
        assert_eq!(escape_like(r"50%_\x"), r"50\%\_\\x");
    }

    #[test]
    fn like_snippets_mark_the_match_on_char_boundaries() {
        assert_eq!(like_snippet("我喜欢东京塔", &["东京"], 10), "我喜欢>>东京<<塔");
        let long = format!("{}needle{}", "é".repeat(50), "ü".repeat(50));
        let snip = like_snippet(&long, &["NEEDLE"], 5);
        assert_eq!(snip, format!("{ELLIPSIS}ééééé>>needle<<üüüüü{ELLIPSIS}"));
        assert_eq!(like_snippet("abc", &["zzz"], 10), "abc");
    }

    #[test]
    fn search_text_takes_text_parts_and_skips_images() {
        let mut m = Message::user("");
        m.content = None;
        m.parts = Some(vec![
            serde_json::json!({"type": "text", "text": "a chart"}),
            serde_json::json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}),
        ]);
        assert_eq!(search_text_of(&m).as_deref(), Some("a chart"));
        assert_eq!(search_text_of(&Message::assistant("")), None);
    }
}
