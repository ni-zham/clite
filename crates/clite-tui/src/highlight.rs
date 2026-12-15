//! A small, fast syntax highlighter for fenced code blocks: one pass per line, keywords,
//! strings, comments and numbers, a block comment carried across lines. Not a parser; just
//! enough colour to make code easy to scan.

use crate::text::Seg;
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lang {
    pub keywords: &'static [&'static str],
    pub line_comment: &'static [&'static str],
    pub block_comment: Option<(&'static str, &'static str)>,
    pub quotes: &'static [char],
}

const RUST: Lang = Lang {
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
        "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
        "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use",
        "where", "while", "Some", "None", "Ok", "Err",
    ],
    line_comment: &["//"],
    block_comment: Some(("/*", "*/")),
    quotes: &['"'],
};

const PYTHON: Lang = Lang {
    keywords: &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else",
        "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "None",
        "nonlocal", "not", "or", "pass", "raise", "return", "True", "try", "while", "with", "yield", "self",
    ],
    line_comment: &["#"],
    block_comment: None,
    quotes: &['"', '\''],
};

const JS: Lang = Lang {
    keywords: &[
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "of",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "void",
        "while",
        "yield",
        "enum",
        "implements",
        "readonly",
        "private",
        "public",
        "protected",
        "as",
    ],
    line_comment: &["//"],
    block_comment: Some(("/*", "*/")),
    quotes: &['"', '\'', '`'],
};

const GO: Lang = Lang {
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
        "nil",
        "true",
        "false",
    ],
    line_comment: &["//"],
    block_comment: Some(("/*", "*/")),
    quotes: &['"', '`', '\''],
};

const C_LIKE: Lang = Lang {
    keywords: &[
        "auto",
        "break",
        "case",
        "char",
        "class",
        "const",
        "continue",
        "default",
        "do",
        "double",
        "else",
        "enum",
        "extern",
        "false",
        "float",
        "for",
        "if",
        "int",
        "long",
        "namespace",
        "new",
        "nullptr",
        "private",
        "protected",
        "public",
        "return",
        "short",
        "signed",
        "sizeof",
        "static",
        "struct",
        "switch",
        "template",
        "this",
        "true",
        "typedef",
        "union",
        "unsigned",
        "using",
        "void",
        "volatile",
        "while",
        "final",
        "import",
        "package",
        "extends",
        "implements",
        "throws",
        "try",
        "catch",
        "null",
        "boolean",
        "String",
    ],
    line_comment: &["//"],
    block_comment: Some(("/*", "*/")),
    quotes: &['"', '\''],
};

const SHELL: Lang = Lang {
    keywords: &[
        "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "in",
        "function", "return", "export", "local", "readonly", "set", "unset", "echo", "cd", "exit", "source",
        "sudo",
    ],
    line_comment: &["#"],
    block_comment: None,
    quotes: &['"', '\''],
};

const SQL: Lang = Lang {
    keywords: &[
        "select", "from", "where", "and", "or", "not", "insert", "into", "values", "update", "set", "delete",
        "create", "table", "drop", "alter", "index", "join", "left", "right", "inner", "outer", "on",
        "group", "by", "order", "having", "limit", "offset", "as", "distinct", "null", "is", "in", "primary",
        "key", "with", "union", "case", "when", "then", "else", "end",
    ],
    line_comment: &["--"],
    block_comment: Some(("/*", "*/")),
    quotes: &['\''],
};

const DATA: Lang = Lang {
    keywords: &["true", "false", "null", "yes", "no", "on", "off"],
    line_comment: &["#"],
    block_comment: None,
    quotes: &['"', '\''],
};

const JSON: Lang =
    Lang { keywords: &["true", "false", "null"], line_comment: &[], block_comment: None, quotes: &['"'] };

/// The language for a fence's tag, or None (plain code).
pub fn lang_for(tag: &str) -> Option<Lang> {
    let tag = tag.trim().trim_start_matches('.').to_ascii_lowercase();
    Some(match tag.as_str() {
        "rust" | "rs" => RUST,
        "python" | "py" | "python3" => PYTHON,
        "js" | "javascript" | "ts" | "typescript" | "jsx" | "tsx" | "mjs" | "cjs" => JS,
        "go" | "golang" => GO,
        "c" | "h" | "cpp" | "c++" | "cc" | "hpp" | "java" | "kotlin" | "kt" | "cs" | "csharp" | "swift" => {
            C_LIKE
        }
        "sh" | "bash" | "zsh" | "shell" | "console" | "fish" => SHELL,
        "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => SQL,
        "yaml" | "yml" | "toml" | "ini" => DATA,
        "json" | "jsonc" | "json5" => JSON,
        _ => return None,
    })
}

/// What a line leaves open for the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HlState {
    pub in_block_comment: bool,
}

/// Highlight one line of code.
pub fn highlight_line(line: &str, lang: Option<&Lang>, state: &mut HlState, theme: &Theme) -> Vec<Seg> {
    let Some(lang) = lang else {
        return vec![Seg::new(line, theme.code_text)];
    };
    let case_insensitive = std::ptr::eq(lang.keywords, SQL.keywords);
    let mut out: Vec<Seg> = Vec::new();
    let push = |out: &mut Vec<Seg>, text: &str, style| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last.style == style
        {
            last.text.push_str(text);
            return;
        }
        out.push(Seg::new(text, style));
    };
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let n = chars.len();
    let byte_at = |i: usize| if i < n { chars[i].0 } else { line.len() };
    let mut i = 0usize;
    while i < n {
        let rest = &line[byte_at(i)..];
        if state.in_block_comment {
            let (_, close) = lang.block_comment.unwrap_or(("", "*/"));
            match rest.find(close) {
                Some(at) => {
                    let end = byte_at(i) + at + close.len();
                    push(&mut out, &line[byte_at(i)..end], theme.code_comment);
                    state.in_block_comment = false;
                    i = chars.iter().position(|(b, _)| *b >= end).unwrap_or(n);
                }
                None => {
                    push(&mut out, rest, theme.code_comment);
                    i = n;
                }
            }
            continue;
        }
        if lang.line_comment.iter().any(|c| rest.starts_with(c)) {
            // `#` only starts a comment at a word boundary in shell (not `$#` or `a#b`).
            let prev = if i > 0 { Some(chars[i - 1].1) } else { None };
            if !(rest.starts_with('#') && prev.is_some_and(|p| !p.is_whitespace())) {
                push(&mut out, rest, theme.code_comment);
                break;
            }
        }
        if let Some((open, _)) = lang.block_comment
            && rest.starts_with(open)
        {
            state.in_block_comment = true;
            push(&mut out, open, theme.code_comment);
            i += open.chars().count();
            continue;
        }
        let c = chars[i].1;
        if lang.quotes.contains(&c) {
            let mut j = i + 1;
            while j < n {
                if chars[j].1 == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j].1 == c {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let j = j.min(n);
            push(&mut out, &line[byte_at(i)..byte_at(j)], theme.code_string);
            i = j;
            continue;
        }
        if c.is_ascii_digit() && (i == 0 || !is_word(chars[i - 1].1)) {
            let mut j = i;
            while j < n && (chars[j].1.is_ascii_alphanumeric() || chars[j].1 == '.' || chars[j].1 == '_') {
                j += 1;
            }
            push(&mut out, &line[byte_at(i)..byte_at(j)], theme.code_number);
            i = j;
            continue;
        }
        if is_word(c) {
            let mut j = i;
            while j < n && is_word(chars[j].1) {
                j += 1;
            }
            let word = &line[byte_at(i)..byte_at(j)];
            let kw = if case_insensitive {
                lang.keywords.iter().any(|k| k.eq_ignore_ascii_case(word))
            } else {
                lang.keywords.contains(&word)
            };
            push(&mut out, word, if kw { theme.code_keyword } else { theme.code_text });
            i = j;
            continue;
        }
        let start = i;
        i += 1;
        push(&mut out, &line[byte_at(start)..byte_at(i)], theme.code_text);
    }
    if out.is_empty() {
        out.push(Seg::new("", theme.code_text));
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled(line: &str, tag: &str) -> Vec<(String, ratatui::style::Style)> {
        let theme = Theme::default_dark();
        let lang = lang_for(tag);
        let mut st = HlState::default();
        highlight_line(line, lang.as_ref(), &mut st, &theme).into_iter().map(|s| (s.text, s.style)).collect()
    }

    #[test]
    fn keywords_strings_comments() {
        let t = Theme::default_dark();
        let segs = styled("let x = \"hi\"; // note", "rust");
        assert!(segs.contains(&("let".into(), t.code_keyword)));
        assert!(segs.contains(&("\"hi\"".into(), t.code_string)));
        assert!(segs.contains(&("// note".into(), t.code_comment)));
        let text: String = segs.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(text, "let x = \"hi\"; // note");
    }

    #[test]
    fn block_comment_spans_lines() {
        let t = Theme::default_dark();
        let lang = lang_for("c");
        let mut st = HlState::default();
        highlight_line("int a; /* start", lang.as_ref(), &mut st, &t);
        assert!(st.in_block_comment);
        let segs = highlight_line("still */ int b;", lang.as_ref(), &mut st, &t);
        assert_eq!(segs[0].style, t.code_comment);
        assert!(!st.in_block_comment);
    }

    #[test]
    fn unknown_language_is_plain() {
        let t = Theme::default_dark();
        let segs = styled("whatever here", "brainfuck");
        assert_eq!(segs, vec![("whatever here".to_string(), t.code_text)]);
    }

    #[test]
    fn shell_hash_inside_word_is_not_a_comment() {
        let t = Theme::default_dark();
        let segs = styled("echo $# # count", "sh");
        assert!(segs.iter().any(|s| s.0 == "# count" && s.1 == t.code_comment));
    }

    #[test]
    fn sql_keywords_any_case() {
        let t = Theme::default_dark();
        let segs = styled("SELECT a FROM b", "sql");
        assert!(segs.contains(&("SELECT".into(), t.code_keyword)));
    }
}
