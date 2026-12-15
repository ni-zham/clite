//! Session titles: a short label generated after the first exchange (port of `title.py`).

use once_cell::sync::Lazy;
use regex::Regex;

pub const MAX_TITLE_CHARS: usize = 60;

pub const TITLE_PROMPT: &str = "Write a title of at most six words for a conversation that starts with the message below. \
Reply with the title only: no quotes, no trailing punctuation.\n\n<message>\n{message}\n</message>";

/// A title cut from the user's own words, for when no model writes one.
pub fn fallback_title(user_text: &str) -> String {
    let text = user_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > MAX_TITLE_CHARS {
        let cut: String = text.chars().take(MAX_TITLE_CHARS).collect();
        let cut = match cut.rsplit_once(' ') {
            Some((head, _)) if !head.is_empty() => head.to_string(),
            _ => cut,
        };
        return format!("{cut}…");
    }
    if text.is_empty() { "Untitled session".into() } else { text }
}

static TITLE_LABEL: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(title\s*:\s*)").unwrap());

pub fn clean_title(raw: &str) -> String {
    let first = raw.trim().lines().next().unwrap_or("");
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let unlabeled = TITLE_LABEL.replace(&collapsed, "");
    let trimmed = unlabeled.trim_matches(|c: char| "\"'`*# .".contains(c));
    trimmed.chars().take(MAX_TITLE_CHARS).collect()
}

pub fn title_prompt(user_text: &str) -> String {
    let message: String = user_text.chars().take(2000).collect();
    TITLE_PROMPT.replace("{message}", &message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_and_falls_back() {
        assert_eq!(clean_title("Title: \"Fixing the build.\"\nmore"), "Fixing the build");
        assert_eq!(fallback_title("  hello   world "), "hello world");
        assert_eq!(fallback_title(""), "Untitled session");
        let long = "word ".repeat(30);
        let t = fallback_title(&long);
        assert!(t.ends_with('…') && t.chars().count() <= MAX_TITLE_CHARS + 1);
    }
}
