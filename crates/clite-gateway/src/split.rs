//! Splitting a long reply to fit a platform's message limit (port of `platforms/base.py`).

/// How many characters from the start of `text` fit in `limit` as `measure` counts them
/// (at least one, so a split always moves on).
pub fn fitting_prefix(chars: &[char], limit: usize, measure: &dyn Fn(&str) -> usize) -> usize {
    let end = chars.len().min(limit);
    let text_of = |n: usize| chars[..n].iter().collect::<String>();
    if measure(&text_of(end)) <= limit {
        return end.max(1);
    }
    let (mut low, mut high) = (0usize, end);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if measure(&text_of(middle)) <= limit {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low.max(1)
}

fn rfind(window: &[char], needle: &[char]) -> usize {
    if needle.len() > window.len() {
        return 0;
    }
    (0..=window.len() - needle.len()).rev().find(|&i| &window[i..i + needle.len()] == needle).unwrap_or(0)
}

/// Split a reply at paragraph, then line, then word boundaries, each piece at most `limit`
/// long as `measure` counts it.
pub fn split_message(text: &str, limit: usize, measure: &dyn Fn(&str) -> usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut remaining: Vec<char> = text.trim().chars().collect();
    let limit = limit.max(1);
    while measure(&remaining.iter().collect::<String>()) > limit {
        let window = &remaining[..fitting_prefix(&remaining, limit, measure)];
        let mut cut = rfind(window, &['\n', '\n']);
        if cut == 0 {
            cut = rfind(window, &['\n']);
        }
        if cut == 0 {
            cut = rfind(window, &[' ']);
        }
        if cut == 0 {
            cut = window.len();
        }
        let head: String = remaining[..cut].iter().collect();
        chunks.push(head.trim_end().to_string());
        let rest: String = remaining[cut..].iter().collect();
        remaining = rest.trim_start().chars().collect();
    }
    if !remaining.is_empty() {
        chunks.push(remaining.into_iter().collect());
    }
    chunks
}

/// Characters, the default unit.
pub fn char_count(text: &str) -> usize {
    text.chars().count()
}

/// UTF-16 code units, the unit Telegram counts its 4096 limit in.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}
