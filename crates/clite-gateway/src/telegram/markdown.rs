//! Ordinary model Markdown as Telegram MarkdownV2 (port of `format_telegram_markdown`).
//!
//! Code, links and emphasis are stashed behind placeholders first, then everything else is
//! escaped, then the placeholders come back. Telegram rejects a message with one stray
//! unescaped character, so the senders fall back to plain text when it still refuses.

use std::sync::LazyLock;

use regex::{Captures, Regex};

static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([_*\[\]()~`>#+\-=|{}.!\\])").unwrap());
static FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?ms)^(```[^`\n]*\n)(.*?)(^[ \t]*```)[ \t]*$").unwrap());
static CODE_SPAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`\n]+)`").unwrap());
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^()]*(?:\([^()]*\)[^()]*)*)\)").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());
static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*").unwrap());
static ITALIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*([^*\n]+)\*").unwrap());
static STRIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~~(.+?)~~").unwrap());
static SPOILER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\|\|(.+?)\|\|").unwrap());
static QUOTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^> ?(.*)$").unwrap());

/// Escape text outside MarkdownV2 entities.
pub fn escape(text: &str) -> String {
    ESCAPE.replace_all(text, r"\$1").into_owned()
}

struct Stash(Vec<String>);

impl Stash {
    fn put(&mut self, value: String) -> String {
        let key = format!("\u{0}P{}X\u{0}", self.0.len());
        self.0.push(value);
        key
    }
}

/// Render `text` as MarkdownV2.
pub fn format(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut stash = Stash(Vec::new());
    // Inside code only the backslash and the backtick are escaped.
    let rendered = FENCE
        .replace_all(text, |c: &Captures| {
            let body = c[2].replace('\\', "\\\\").replace('`', "\\`");
            stash.put(format!("{}{body}{}", &c[1], &c[3]))
        })
        .into_owned();
    let rendered = CODE_SPAN
        .replace_all(&rendered, |c: &Captures| stash.put(format!("`{}`", c[1].replace('\\', "\\\\"))))
        .into_owned();
    let rendered = LINK
        .replace_all(&rendered, |c: &Captures| {
            let url = c[2].replace('\\', "\\\\").replace(')', "\\)");
            stash.put(format!("[{}]({url})", escape(&c[1])))
        })
        .into_owned();
    let mut inline = |re: &Regex, text: &str, open: &str, close: &str| -> String {
        re.replace_all(text, |c: &Captures| stash.put(format!("{open}{}{close}", escape(c[1].trim()))))
            .into_owned()
    };
    let rendered = inline(&HEADING, &rendered, "*", "*");
    let rendered = inline(&BOLD, &rendered, "*", "*");
    let rendered = inline(&ITALIC, &rendered, "_", "_");
    let rendered = inline(&STRIKE, &rendered, "~", "~");
    let rendered = inline(&SPOILER, &rendered, "||", "||");
    let rendered =
        QUOTE.replace_all(&rendered, |c: &Captures| stash.put(format!("> {}", escape(&c[1])))).into_owned();
    let mut rendered = escape(&rendered);
    for (index, value) in stash.0.iter().enumerate().rev() {
        rendered = rendered.replace(&format!("\u{0}P{index}X\u{0}"), value);
    }
    rendered
}

/// Whether a Bot API error is MarkdownV2's parser refusing the text.
pub fn is_parse_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("parse") || lower.contains("entity") || lower.contains("markdown")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_is_escaped_and_markup_kept() {
        assert_eq!(format("Hello world."), "Hello world\\.");
        assert_eq!(format("**bold** and *it*"), "*bold* and _it_");
        assert_eq!(format("# Title"), "*Title*");
        assert_eq!(format("see [the docs](https://x.io/a_(b))"), "see [the docs](https://x.io/a_(b\\))");
        assert_eq!(format("> quoted!"), "> quoted\\!");
        assert_eq!(format("1+1=2"), "1\\+1\\=2");
    }

    #[test]
    fn code_is_left_alone_but_for_backslash_and_backtick() {
        assert_eq!(format("run `a_b.c`"), "run `a_b.c`");
        assert_eq!(format("```bash\nls -la *.rs\n```"), "```bash\nls -la *.rs\n```");
        assert_eq!(format("```\nx\\y\n```"), "```\nx\\\\y\n```");
    }
}
