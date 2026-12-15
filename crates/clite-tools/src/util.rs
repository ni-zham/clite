//! Small helpers shared by the tools: argument reading the way the Python handlers read
//! them, Python's `str.splitlines`, character-based slicing, and result JSON.

use serde_json::{Map, Value, json};

/// `{"error": message, ...extra}`.
pub(crate) fn error_with(message: impl std::fmt::Display, extra: Value) -> String {
    let mut map = Map::new();
    map.insert("error".into(), Value::String(message.to_string()));
    if let Value::Object(extra) = extra {
        for (k, v) in extra {
            map.insert(k, v);
        }
    }
    Value::Object(map).to_string()
}

pub(crate) fn tool_ok(value: Value) -> String {
    value.to_string()
}

pub(crate) fn error(message: impl std::fmt::Display) -> String {
    json!({"error": message.to_string()}).to_string()
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// A boolean argument; `"true"`/`"false"` strings are read as booleans (models send both).
pub(crate) fn arg_bool(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        other => truthy(other),
    }
}

/// A string argument, `None` when missing or null. Numbers and booleans are rendered.
pub(crate) fn arg_str(args: &Value, key: &str) -> Option<String> {
    match args.get(key)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
        other => Some(other.to_string()),
    }
}

/// A non-empty string argument (Python's `args.get(key) or default`).
pub(crate) fn arg_nonempty(args: &Value, key: &str) -> Option<String> {
    arg_str(args, key).filter(|s| !s.is_empty())
}

/// `int(args.get(key) or default)`: a falsy value gives `None` (the caller's default), a
/// value that is not an integer gives `Err`.
pub(crate) fn arg_int(args: &Value, key: &str) -> Result<Option<i64>, ()> {
    let v = args.get(key);
    if !truthy(v) {
        return Ok(None);
    }
    match v.unwrap() {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i))
            } else if let Some(f) = n.as_f64() {
                Ok(Some(f.trunc() as i64))
            } else {
                Err(())
            }
        }
        Value::String(s) => s.trim().parse::<i64>().map(Some).map_err(|_| ()),
        Value::Bool(b) => Ok(Some(*b as i64)),
        _ => Err(()),
    }
}

/// Python's `str.splitlines()`: splits on `\n`, `\r\n`, `\r`, `\v`, `\f`, `\x1c`-`\x1e`,
/// `\x85`, ` `, ` `; no empty last line for a trailing break.
pub(crate) fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        let brk = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !brk {
            continue;
        }
        out.push(&text[start..i]);
        let mut next = i + c.len_utf8();
        if c == '\r' && bytes.get(next) == Some(&b'\n') {
            iter.next();
            next += 1;
        }
        start = next;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The first `n` characters of `s`.
pub(crate) fn take_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// `s[start:start+len]` in characters.
pub(crate) fn char_slice(s: &str, start: usize, len: usize) -> &str {
    let begin = s.char_indices().nth(start).map(|(i, _)| i).unwrap_or(s.len());
    let rest = &s[begin..];
    take_chars(rest, len)
}

/// The last `n` characters of `s`.
pub(crate) fn last_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let skip = count - n;
    let begin = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(s.len());
    &s[begin..]
}

pub(crate) fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// A unified diff as `difflib.unified_diff(..., fromfile="a/<name>", tofile="b/<name>", n=2)`.
pub(crate) fn unified_diff(before: &str, after: &str, name: &str) -> String {
    if before == after {
        return String::new();
    }
    let diff = similar::TextDiff::from_lines(before, after);
    diff.unified_diff().context_radius(2).header(&format!("a/{name}"), &format!("b/{name}")).to_string()
}

/// `difflib.SequenceMatcher(None, a, b).ratio()` (close enough: a character diff ratio).
pub(crate) fn similarity(a: &str, b: &str) -> f64 {
    similar::TextDiff::from_chars(a, b).ratio() as f64
}

/// `difflib.get_close_matches(word, possibilities, n, cutoff)`.
pub(crate) fn close_matches(word: &str, possibilities: &[String], n: usize, cutoff: f64) -> Vec<String> {
    let mut scored: Vec<(f64, &String)> =
        possibilities.iter().map(|p| (similarity(word, p), p)).filter(|(s, _)| *s >= cutoff).collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(b.1.cmp(a.1)));
    scored.into_iter().take(n).map(|(_, p)| p.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_like_python() {
        assert_eq!(splitlines("a\nb\r\nc\rd\n"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("\n\n"), vec!["", ""]);
        assert_eq!(splitlines("x"), vec!["x"]);
    }

    #[test]
    fn ints_like_python() {
        let a = json!({"a": 0, "b": "5", "c": "x", "d": 3.0});
        assert_eq!(arg_int(&a, "a"), Ok(None));
        assert_eq!(arg_int(&a, "b"), Ok(Some(5)));
        assert_eq!(arg_int(&a, "c"), Err(()));
        assert_eq!(arg_int(&a, "d"), Ok(Some(3)));
        assert_eq!(arg_int(&a, "zz"), Ok(None));
    }

    #[test]
    fn char_helpers() {
        assert_eq!(take_chars("héllo", 2), "hé");
        assert_eq!(char_slice("héllo", 1, 3), "éll");
        assert_eq!(last_chars("héllo", 2), "lo");
    }
}
