//! Reading a command the way a shell would, for the gate's detectors (port of
//! `tools/shell_reading.py`).
//!
//! A shell ignores much of how a command is spelled: quotes, backslashes, line continuations,
//! `${NAME}` for `$NAME`, `$IFS` for a space, repeated slashes. So every detector reads a command
//! twice, as written and as [`shell_plain`] returns it, once [`normalize_command`] has undone the
//! cheap obfuscations (ANSI escapes, NUL bytes, full-width look-alikes). The same reading tells
//! the quoted runs that are only data (`git commit -m "rm -rf /"`) from those that are code an
//! executor runs (`bash -c "..."`, `python -c "..."`, `os.system("...")`); a code payload is read
//! again as a command of its own. A variable assigned on the same line (`d=/; rm -rf $d`) is read
//! as the value it holds.
//!
//! A command too long or too deeply nested to read is [`TooComplex`]. That is exactly where a
//! pattern match would go quiet, so the gate refuses it instead of reading less.
//!
//! Offsets in this module are byte offsets into the text they describe.

use std::collections::HashMap;

use fancy_regex::Regex as FancyRegex;
use once_cell::sync::Lazy;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const MAX_COMMAND_CHARS: usize = 20000;
pub const MAX_COMMAND_DEPTH: usize = 12;

/// A command that is too long or too deeply nested to read safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooComplex(pub String);

pub type Values = HashMap<String, String>;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad regex {pattern:?}: {e}"))
}

/// A compiled pattern: the `regex` crate (linear time) unless the pattern needs lookaround,
/// which only `fancy_regex` (backtracking) has. Routing every plain pattern through the linear
/// engine keeps a long command from costing cubic time in the backtracking one.
pub(crate) enum Pattern {
    Plain(Regex),
    Fancy(FancyRegex),
}

pub(crate) fn fancy(pattern: &str) -> Pattern {
    if pattern.contains("(?<!")
        || pattern.contains("(?<=")
        || pattern.contains("(?=")
        || pattern.contains("(?!")
    {
        Pattern::Fancy(FancyRegex::new(pattern).unwrap_or_else(|e| panic!("bad regex {pattern:?}: {e}")))
    } else {
        Pattern::Plain(Regex::new(pattern).unwrap_or_else(|e| panic!("bad regex {pattern:?}: {e}")))
    }
}

/// Every match of a pattern (a backtracking limit hit ends the scan).
pub(crate) fn fancy_find_iter(re: &Pattern, text: &str) -> Vec<(usize, usize)> {
    match re {
        Pattern::Plain(re) => re.find_iter(text).map(|m| (m.start(), m.end())).collect(),
        Pattern::Fancy(re) => {
            re.find_iter(text).map_while(|m| m.ok()).map(|m| (m.start(), m.end())).collect()
        }
    }
}

/// Whether the pattern matches (a backtracking limit hit counts as a match: fail closed).
pub(crate) fn fancy_is_match(re: &Pattern, text: &str) -> bool {
    match re {
        Pattern::Plain(re) => re.is_match(text),
        Pattern::Fancy(re) => re.is_match(text).unwrap_or(true),
    }
}

/// One group of a match.
#[derive(Clone, Copy)]
pub(crate) struct Group<'t> {
    start: usize,
    end: usize,
    text: &'t str,
}

impl<'t> Group<'t> {
    pub(crate) fn start(&self) -> usize {
        self.start
    }
    pub(crate) fn end(&self) -> usize {
        self.end
    }
    pub(crate) fn as_str(&self) -> &'t str {
        self.text
    }
}

/// The groups of one match.
pub(crate) struct Groups<'t>(Vec<Option<Group<'t>>>);

impl<'t> Groups<'t> {
    pub(crate) fn get(&self, index: usize) -> Option<Group<'t>> {
        self.0.get(index).copied().flatten()
    }
}

/// `re.sub` with a function.
pub(crate) fn fancy_replace(re: &Pattern, text: &str, mut f: impl FnMut(&Groups<'_>) -> String) -> String {
    let all: Vec<Groups<'_>> = match re {
        Pattern::Plain(re) => re
            .captures_iter(text)
            .map(|c| {
                Groups(
                    c.iter()
                        .map(|m| m.map(|m| Group { start: m.start(), end: m.end(), text: m.as_str() }))
                        .collect(),
                )
            })
            .collect(),
        Pattern::Fancy(re) => re
            .captures_iter(text)
            .map_while(|c| c.ok())
            .map(|c| {
                Groups(
                    c.iter()
                        .map(|m| m.map(|m| Group { start: m.start(), end: m.end(), text: m.as_str() }))
                        .collect(),
                )
            })
            .collect(),
    };
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for groups in &all {
        let whole = groups.get(0).expect("group 0");
        out.push_str(&text[last..whole.start()]);
        out.push_str(&f(groups));
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Python's `\w` (Unicode word character).
pub(crate) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `posixpath.basename`.
pub(crate) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

pub(crate) fn lower_base(word: &str) -> String {
    basename(word).to_lowercase()
}

pub(crate) fn in_set(word: &str, set: &[&str]) -> bool {
    set.contains(&word)
}

static ANSI: Lazy<Regex> = Lazy::new(|| re(r"\x1b\[[0-9;?]*[ -/]*[@-~]"));
static LINE_CONTINUATION: Lazy<Regex> = Lazy::new(|| re(r"\\\r?\n"));

/// Undo the cheap obfuscations: ANSI escapes, NUL bytes, full-width look-alikes (NFKC).
pub fn normalize_command(command: &str) -> String {
    let text = ANSI.replace_all(command, "").replace('\0', "");
    text.nfkc().collect()
}

/// Remove both quote characters (Python's `translate(QUOTES)`).
pub(crate) fn strip_quotes(text: &str) -> String {
    text.chars().filter(|c| *c != '"' && *c != '\'').collect()
}

// Words that run the command named after them.
pub const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "exec", "nohup", "setsid", "time", "command", "builtin", "nice", "timeout",
    "stdbuf", "xargs", "uv", "uvx", "pipx", "poetry",
];

// Commands whose whole point is to run the text handed to them.
const CODE_COMMANDS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "ash",
    "eval",
    "source",
    "python",
    "python2",
    "python3",
    "pypy",
    "py",
    "node",
    "nodejs",
    "perl",
    "ruby",
    "php",
    "lua",
    "deno",
    "bun",
    "osascript",
    "sqlite3",
    "duckdb",
];
// Options that introduce a code payload for any command (`psql -c`, `redis-cli -e`, ...).
const CODE_OPTIONS: &[&str] = &["-c", "-e", "--command", "--eval", "--execute"];

fn nesting_depth(command: &str) -> usize {
    let chars: Vec<char> = command.chars().collect();
    let (mut depth, mut deepest, mut index) = (0usize, 0usize, 0usize);
    while index < chars.len() {
        let pair = chars[index] == '$' && chars.get(index + 1) == Some(&'(');
        if pair || chars[index] == '`' {
            depth += 1;
            deepest = deepest.max(depth);
            index += if pair { 2 } else { 1 };
            continue;
        }
        if chars[index] == ')' {
            depth = depth.saturating_sub(1);
        }
        index += 1;
    }
    deepest
}

/// Refuse a command past the size or nesting we are willing to read (fail closed).
pub fn guard_parse_limits(command: &str, depth: usize) -> Result<(), TooComplex> {
    if command.chars().count() > MAX_COMMAND_CHARS {
        return Err(TooComplex(format!(
            "the command is longer than the {MAX_COMMAND_CHARS}-character limit"
        )));
    }
    if depth + nesting_depth(command) > MAX_COMMAND_DEPTH {
        return Err(TooComplex(format!(
            "the command nests commands more than {MAX_COMMAND_DEPTH} levels deep"
        )));
    }
    Ok(())
}

/// `(start, end, segment_start)` of a quoted run in the plain text (bytes).
type Span3 = (usize, usize, usize);

/// `command` as a shell reads its spelling, plus where each quoted run came from. The segment
/// start is where the simple command that owns the run begins, which decides whether the run is
/// data or code.
fn shell_read(command: &str) -> (String, Vec<Span3>) {
    let normalized = normalize_command(command);
    let text: Vec<char> = LINE_CONTINUATION.replace_all(&normalized, "").chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    let mut quoted: Vec<bool> = Vec::with_capacity(text.len());
    let mut segment: Vec<usize> = Vec::with_capacity(text.len());
    let mut seg = 0usize;
    let mut index = 0usize;
    let length = text.len();
    while index < length {
        let character = text[index];
        if character == '\\' && index + 1 < length {
            out.push(text[index + 1]);
            quoted.push(false);
            segment.push(seg);
            index += 2;
            continue;
        }
        if character == '\'' || character == '"' {
            let quote = character;
            index += 1;
            while index < length && text[index] != quote {
                if quote == '"' && text[index] == '\\' && index + 1 < length {
                    out.push(text[index + 1]);
                    index += 2;
                } else {
                    out.push(text[index]);
                    index += 1;
                }
                quoted.push(true);
                segment.push(seg);
            }
            index += 1;
            continue;
        }
        if matches!(character, ';' | '&' | '|' | '\n') {
            out.push(character);
            quoted.push(false);
            segment.push(seg);
            seg += 1;
            index += 1;
            continue;
        }
        out.push(character);
        quoted.push(false);
        segment.push(seg);
        index += 1;
    }
    rebase(&out, &quoted, &segment)
}

/// At `index`: `${IFS...}` or `$IFS` (word-bounded); the end of the match.
fn match_ifs(plain: &[char], index: usize) -> Option<usize> {
    let starts = |s: &str| s.chars().enumerate().all(|(i, c)| plain.get(index + i) == Some(&c));
    let bounded = |at: usize| plain.get(at).is_none_or(|c| !is_word(*c));
    if starts("${IFS") && bounded(index + 5) {
        let mut j = index + 5;
        while j < plain.len() {
            if plain[j] == '}' {
                return Some(j + 1);
            }
            j += 1;
        }
    }
    if starts("$IFS") && bounded(index + 4) {
        return Some(index + 4);
    }
    None
}

/// At `index`: `${NAME}`; the index of the closing brace.
fn match_braced(plain: &[char], index: usize) -> Option<usize> {
    if plain.get(index) != Some(&'$') || plain.get(index + 1) != Some(&'{') {
        return None;
    }
    let mut j = index + 2;
    while j < plain.len() && is_word(plain[j]) {
        j += 1;
    }
    (j > index + 2 && plain.get(j) == Some(&'}')).then_some(j)
}

/// `${NAME}` to `$NAME`, `$IFS` to a space, `//` to `/`, keeping the quote spans.
fn rebase(plain: &[char], quoted: &[bool], segment: &[usize]) -> (String, Vec<Span3>) {
    let mut out: Vec<char> = Vec::with_capacity(plain.len());
    let mut flags: Vec<bool> = Vec::with_capacity(plain.len());
    let mut owners: Vec<usize> = Vec::with_capacity(plain.len());
    let mut index = 0;
    while index < plain.len() {
        if let Some(end) = match_ifs(plain, index) {
            out.push(' ');
            flags.push(quoted[index]);
            owners.push(segment[index]);
            index = end;
            continue;
        }
        if let Some(close) = match_braced(plain, index) {
            let replacement: Vec<char> =
                std::iter::once('$').chain(plain[index + 2..close].iter().copied()).collect();
            for (offset, ch) in replacement.into_iter().enumerate() {
                out.push(ch);
                flags.push(quoted[index + offset]);
                owners.push(segment[index + offset]);
            }
            index = close + 1;
            continue;
        }
        if plain[index] == '/'
            && plain.get(index + 1) == Some(&'/')
            && (index == 0 || !matches!(plain[index - 1], ':' | '/'))
        {
            out.push('/');
            flags.push(quoted[index]);
            owners.push(segment[index]);
            index += 2;
            continue;
        }
        out.push(plain[index]);
        flags.push(quoted[index]);
        owners.push(segment[index]);
        index += 1;
    }
    // Byte offsets of each character, and where each segment begins.
    let mut offsets = Vec::with_capacity(out.len() + 1);
    let mut text = String::with_capacity(out.len());
    let mut first_of_segment: HashMap<usize, usize> = HashMap::new();
    for (i, ch) in out.iter().enumerate() {
        offsets.push(text.len());
        first_of_segment.entry(owners[i]).or_insert(text.len());
        text.push(*ch);
    }
    offsets.push(text.len());
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (position, is_quoted) in flags.iter().enumerate() {
        if *is_quoted && start.is_none() {
            start = Some(position);
        } else if !*is_quoted && let Some(s) = start.take() {
            spans.push((offsets[s], offsets[position], first_of_segment[&owners[s]]));
        }
    }
    if let Some(s) = start {
        spans.push((offsets[s], offsets[flags.len()], first_of_segment[&owners[s]]));
    }
    (text, spans)
}

static ASSIGNMENT: Lazy<Regex> = Lazy::new(|| re(r"^[A-Za-z_]\w*="));

fn head_of(segment_text: &str) -> Option<String> {
    let words: Vec<&str> = segment_text.split_whitespace().collect();
    let index = words.iter().take_while(|w| ASSIGNMENT.is_match(w)).count();
    words.get(index).map(|w| lower_base(w))
}

/// Whether the quoted run at `span` is code an executor will run, not data.
fn owns_code(plain: &str, span: Span3) -> bool {
    let (start, _end, segment_start) = span;
    let before = &plain[segment_start.min(start)..start];
    let Some(head) = head_of(before) else { return false };
    if in_set(&head, CODE_COMMANDS) {
        return true;
    }
    before.split_whitespace().last().is_some_and(|w| in_set(w, CODE_OPTIONS))
}

/// The quoted runs of the command as written, with the quotes themselves included.
pub fn written_quoted_spans(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let at = |i: usize| chars.get(i).map(|(b, _)| *b).unwrap_or(text.len());
    let mut spans = Vec::new();
    let (mut index, length) = (0usize, chars.len());
    while index < length {
        let character = chars[index].1;
        if character == '\\' && index + 1 < length {
            index += 2;
            continue;
        }
        if character == '\'' || character == '"' {
            let (quote, start) = (character, index);
            index += 1;
            while index < length && chars[index].1 != quote {
                if quote == '"' && chars[index].1 == '\\' && index + 1 < length {
                    index += 2;
                } else {
                    index += 1;
                }
            }
            index += 1;
            spans.push((at(start), at(index.min(length))));
            continue;
        }
        index += 1;
    }
    spans
}

/// Whether a match lies wholly inside one quoted data run, and so is only a mention.
pub fn contained(span: (usize, usize), text: &str, data_spans: &[(usize, usize)]) -> bool {
    let body = &text[span.0..span.1];
    let start = span.0 + (body.len() - body.trim_start().len());
    let end = span.1 - (body.len() - body.trim_end().len());
    data_spans.iter().any(|(low, high)| start >= *low && end <= *high)
}

static SEGMENT_SPLIT: Lazy<Regex> = Lazy::new(|| re(r"&&|\|\||[;&|\n]"));
static ASSIGNMENT_FULL: Lazy<Regex> = Lazy::new(|| re(r"(?s)^([A-Za-z_]\w*)=(.*)$"));
static VARIABLE_USE: Lazy<Regex> = Lazy::new(|| re(r"\$\{(\w+)\}|\$(\w+)"));

/// `NAME=value` assignments on the line, in order, so a later mention can be resolved.
pub fn variable_values(plain: &str) -> Values {
    let mut values = Values::new();
    for segment in SEGMENT_SPLIT.split(plain) {
        let segment = segment.trim();
        if let Some(caps) = ASSIGNMENT_FULL.captures(segment) {
            values.insert(caps[1].to_string(), caps[2].to_string());
        }
    }
    values
}

static STATIC_SUBSTITUTION: Lazy<Regex> = Lazy::new(|| {
    re(concat!(
        r#"\$\(\s*(?:(?:echo|printf)\s+(?:-[ne]+\s+)?|which\s+|command\s+-v\s+|type\s+-p\s+)['"]?([\w./+-]+)['"]?\s*\)"#,
        r#"|`\s*(?:(?:echo|printf)\s+(?:-[ne]+\s+)?|which\s+|command\s+-v\s+|type\s+-p\s+)['"]?([\w./+-]+)['"]?\s*`"#
    ))
});
static PRINTED_SUBSTITUTION: Lazy<Regex> = Lazy::new(|| {
    re(concat!(
        r"\$\(\s*(?:echo|printf)\s+(?:-[ne]+\s+)?([^$`()]*?)\s*\)",
        r"|`\s*(?:echo|printf)\s+(?:-[ne]+\s+)?([^$`()]*?)\s*`"
    ))
});

/// Substitutions whose output is plain to see, replaced by that output.
pub fn resolve_static_substitutions(text: &str) -> String {
    let text = STATIC_SUBSTITUTION.replace_all(text, |caps: &regex::Captures<'_>| {
        caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str().to_string()).unwrap_or_default()
    });
    PRINTED_SUBSTITUTION
        .replace_all(&text, |caps: &regex::Captures<'_>| {
            printed(caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or(""))
        })
        .into_owned()
}

/// What `echo`/`printf` print for `arguments` (quotes gone, `\n` a line break).
fn printed(arguments: &str) -> String {
    strip_quotes(arguments).replace("\\n", "\n").replace("\\t", " ")
}

static GLOB_NAME: Lazy<Regex> = Lazy::new(|| re(r"^[\w./-]*[*?][\w./*?-]*$"));
static ASCII_LETTER: Lazy<Regex> = Lazy::new(|| re(r"[A-Za-z]"));

/// Whether a simple command outside quotes is named by a glob (`/bin/r? -rf data`).
pub fn glob_command_names(text: &str) -> bool {
    let mut bytes = text.as_bytes().to_vec();
    for (low, high) in written_quoted_spans(text) {
        for b in &mut bytes[low..high] {
            *b = b'_';
        }
    }
    let blanked = String::from_utf8(bytes).unwrap_or_default();
    simple_commands(&blanked, false)
        .iter()
        .any(|words| GLOB_NAME.is_match(&words[0]) && ASCII_LETTER.is_match(&words[0]))
}

/// Whether a simple command's name is only known when it runs: a substitution or a variable
/// that this line does not assign.
pub fn dynamic_command_names(text: &str) -> bool {
    let values = variable_values(text);
    for words in simple_commands(text, true) {
        let head = &words[0];
        if head.starts_with("$(") || head.starts_with('`') {
            return true;
        }
        let name = head.trim_start_matches('$').trim_matches(|c| c == '{' || c == '}');
        if head.starts_with('$') && !values.contains_key(name) {
            return true;
        }
    }
    false
}

/// `$NAME` and `${NAME}` replaced by the value assigned to them on the same line.
pub fn expand_variables(text: &str, values: &Values) -> String {
    if values.is_empty() {
        return text.to_string();
    }
    VARIABLE_USE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let name = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or("");
            values.get(name).cloned().unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

static SHELL_CALL: Lazy<Regex> = Lazy::new(|| {
    re(concat!(
        r"\b(?:os\.(?:system|popen)|subprocess\.(?:run|call|check_call|check_output|Popen)|commands\.getoutput",
        r"|system|exec|popen|shell_exec|passthru|IO\.popen|execSync|spawnSync|child_process\.exec)",
        r#"\s*\(?\s*["']([^"']+)["']"#
    ))
});

/// The text handed to a code executor: the argument of `sh -c`, an interpreter, or an
/// `os.system`/`subprocess` call, and the text `echo`/`printf` pipe into a shell.
pub fn code_payloads(command: &str) -> Vec<String> {
    let (plain, spans) = shell_read(command);
    let mut payloads: Vec<String> = spans
        .iter()
        .filter(|span| owns_code(&plain, **span))
        .map(|(s, e, _)| plain[*s..*e].to_string())
        .collect();
    let normalized = normalize_command(command);
    payloads.extend(SHELL_CALL.captures_iter(&normalized).map(|c| c[1].to_string()));
    payloads.extend(piped_programs(command).0);
    payloads
}

// ── programs a shell or interpreter reads from somewhere other than its arguments ──────

const STDIN_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash", "mksh", "fish"];
const STDIN_INTERPRETERS_EXTRA: &[&str] = &[
    "python", "python2", "python3", "pypy", "pypy3", "perl", "ruby", "node", "nodejs", "php", "lua", "eval",
    "source", ".",
];
static VERSIONED_PYTHON: Lazy<Regex> = Lazy::new(|| re(r"^(?:python|pypy)[\d.]*$"));
const RUN_TIME_TEXT: &[&str] = &["$(", "`", "<("];

fn run_time_text(word: &str) -> bool {
    RUN_TIME_TEXT.iter().any(|p| word.starts_with(p))
}

/// `&&`, `||`, `;`, a newline, and `&` except inside `2>&1`, `&>` and `|&`.
fn split_list(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if (c == '&' && next == Some('&')) || (c == '|' && next == Some('|')) {
            parts.push(std::mem::take(&mut current));
            i += 2;
            continue;
        }
        if c == '&' {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            if !matches!(prev, Some('|') | Some('>')) && next != Some('>') {
                parts.push(std::mem::take(&mut current));
                i += 1;
                continue;
            }
        }
        if c == ';' || c == '\n' {
            parts.push(std::mem::take(&mut current));
            i += 1;
            continue;
        }
        current.push(c);
        i += 1;
    }
    parts.push(current);
    parts
}

static PIPE: Lazy<Regex> = Lazy::new(|| re(r"\|&?"));

/// The interpreter `words` runs (directly or through a wrapper) and its arguments.
fn interpreter_arguments(words: &[String]) -> Option<(String, Vec<String>)> {
    let mut names: Vec<&str> = STDIN_SHELLS.to_vec();
    names.extend_from_slice(STDIN_INTERPRETERS_EXTRA);
    let arguments = match arguments_of(words, &names) {
        Some(a) => a,
        None => {
            if !VERSIONED_PYTHON.is_match(&lower_base(&words[0])) {
                return None;
            }
            words[1..].to_vec()
        }
    };
    let name = lower_base(&words[words.len() - arguments.len() - 1]);
    Some((name, arguments))
}

#[derive(PartialEq, Eq, Debug)]
enum Source {
    Stdin,
    Arguments,
    RunTime,
}

/// Where interpreter `name` takes its program from.
fn program_source(name: &str, arguments: &[String]) -> Source {
    if matches!(name, "eval" | "source" | ".") {
        return if arguments.first().is_some_and(|a| run_time_text(a)) {
            Source::RunTime
        } else {
            Source::Arguments
        };
    }
    let code_letters: &[char] = if in_set(name, STDIN_SHELLS) { &['c'] } else { &['c', 'e'] };
    let following_source = |index: usize| {
        let following = arguments.get(index + 1).map(String::as_str).unwrap_or("");
        if run_time_text(following) { Source::RunTime } else { Source::Arguments }
    };
    for (index, word) in arguments.iter().enumerate() {
        if run_time_text(word) {
            return Source::RunTime;
        }
        if word == "-" || word == "-s" {
            return Source::Stdin;
        }
        if word.starts_with("--") || !word.starts_with('-') {
            if matches!(word.as_str(), "--command" | "--eval" | "--execute") {
                return following_source(index);
            }
            if word.starts_with("--") {
                continue;
            }
            return Source::Arguments;
        }
        if word == "-m" || word[1..].chars().any(|c| code_letters.contains(&c)) {
            return following_source(index);
        }
    }
    Source::Stdin
}

static ECHO_FLAGS: Lazy<Regex> = Lazy::new(|| re(r"^-[neE]+$"));

/// The text a pipeline stage prints, when it is `echo`/`printf` of plain words.
fn printed_by(words: &[String]) -> Option<String> {
    let head = lower_base(&words[0]);
    if head != "echo" && head != "printf" {
        return None;
    }
    let mut arguments = &words[1..];
    while head == "echo" && arguments.first().is_some_and(|a| ECHO_FLAGS.is_match(a)) {
        arguments = &arguments[1..];
    }
    let text = arguments.join(" ");
    if text.contains('$') || text.contains('`') { None } else { Some(printed(&text)) }
}

/// Programs a shell or interpreter reads from a pipe, and whether any of them is unknown.
fn piped_programs(command: &str) -> (Vec<String>, bool) {
    let plain = shell_plain(command);
    let mut programs = Vec::new();
    let mut unknown = false;
    for part in split_list(&plain) {
        let stages: Vec<Vec<String>> =
            PIPE.split(&part).map(|stage| stage.split_whitespace().map(str::to_string).collect()).collect();
        for (index, words) in stages.iter().enumerate() {
            if words.is_empty() {
                continue;
            }
            let Some((name, arguments)) = interpreter_arguments(words) else { continue };
            match program_source(&name, &arguments) {
                Source::RunTime => unknown = true,
                Source::Stdin if index > 0 => {
                    let previous = &stages[index - 1];
                    match if previous.is_empty() { None } else { printed_by(previous) } {
                        None => unknown = true,
                        Some(text) => programs.push(text),
                    }
                }
                _ => {}
            }
        }
    }
    (programs, unknown)
}

/// Whether `command` feeds a shell or interpreter a program only the run can tell.
pub fn runs_unreadable_program(command: &str) -> bool {
    piped_programs(command).1
}

static BRACE_LIST: Lazy<Pattern> = Lazy::new(|| {
    fancy(
        r#"(?<![\w$])([^\s{}'"`;&|()<>$]*)\{([^{}\s'"`;&|()<>$]*,[^{}\s'"`;&|()<>$]*)\}([^\s{}'"`;&|()<>]*)"#,
    )
});

/// `text` with the brace lists a shell expands outside quotes written out: `{rm,-rf,data}` is
/// `rm -rf data`, `/{usr,etc}` is `/usr /etc`.
pub fn expand_braces(text: &str) -> String {
    let mut text = text.to_string();
    for _round in 0..4 {
        let spans = written_quoted_spans(&text);
        let expanded = fancy_replace(&BRACE_LIST, &text, |caps| {
            let whole = caps.get(0).expect("group 0");
            if spans.iter().any(|(low, high)| *low <= whole.start() && whole.start() < *high) {
                return whole.as_str().to_string();
            }
            let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let body = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let suffix = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            body.split(',').map(|alt| format!("{prefix}{alt}{suffix}")).collect::<Vec<_>>().join(" ")
        });
        if expanded == text {
            break;
        }
        text = expanded;
    }
    text
}

/// `command` without the spellings a shell ignores.
pub fn shell_plain(command: &str) -> String {
    shell_read(command).0
}

/// The texts every detector looks at: the command as written, and as a shell reads it.
pub fn readings(command: &str) -> Vec<String> {
    let (written, plain) = (normalize_command(command), shell_plain(command));
    if plain == written { vec![written] } else { vec![written, plain] }
}

pub type PositionReading = (String, Vec<(usize, usize)>, Values);

/// Each reading with the quoted runs patterns must not see inside, and the line's variables.
pub fn position_readings(command: &str) -> Vec<PositionReading> {
    let written = normalize_command(command);
    let (plain, plain_spans) = shell_read(command);
    let mut pairs: Vec<(String, Vec<(usize, usize)>)> =
        vec![(written.clone(), written_quoted_spans(&written))];
    if plain != written {
        pairs.push((plain.clone(), plain_spans.iter().map(|(s, e, _)| (*s, *e)).collect()));
    }
    let braced = expand_braces(&written);
    if braced != written {
        pairs.push((braced.clone(), written_quoted_spans(&braced)));
        let (braced_plain, braced_spans) = shell_read(&braced);
        if braced_plain != braced {
            pairs.push((braced_plain, braced_spans.iter().map(|(s, e, _)| (*s, *e)).collect()));
        }
    }
    let values = variable_values(&plain);
    pairs.into_iter().map(|(text, spans)| (text, spans, values.clone())).collect()
}

static COMMAND_BREAK: Lazy<Regex> = Lazy::new(|| re(r"&&|\|\||[;&|(){}\n`]|\$\("));
static COMMAND_BREAK_NO_PARENS: Lazy<Regex> = Lazy::new(|| re(r"&&|\|\||[;&|\n]"));

/// The words of each simple command in `text`, leading `NAME=value` words dropped. With
/// `break_on_parens` false, `(`/`)`/backticks do not start a new command.
pub fn simple_commands(text: &str, break_on_parens: bool) -> Vec<Vec<String>> {
    let splitter = if break_on_parens { &*COMMAND_BREAK } else { &*COMMAND_BREAK_NO_PARENS };
    let mut commands = Vec::new();
    for segment in splitter.split(text) {
        let words: Vec<String> =
            segment.split_whitespace().skip_while(|w| ASSIGNMENT.is_match(w)).map(str::to_string).collect();
        if !words.is_empty() {
            commands.push(words);
        }
    }
    commands
}

/// The words after the command when `words` runs one of `names`, directly, by path, or through
/// a wrapper such as `sudo`; `None` when it runs something else.
pub fn arguments_of(words: &[String], names: &[&str]) -> Option<Vec<String>> {
    let first = lower_base(words.first()?);
    if in_set(&first, names) {
        return Some(words[1..].to_vec());
    }
    if in_set(&first, WRAPPERS) {
        for (index, word) in words.iter().enumerate().skip(1) {
            if in_set(&lower_base(word), names) {
                return Some(words[index + 1..].to_vec());
            }
        }
    }
    None
}

/// Like [`arguments_of`] with a set of owned names.
pub fn arguments_of_owned(words: &[String], names: &[String]) -> Option<Vec<String>> {
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    arguments_of(words, &refs)
}

/// Each simple command of `text` as a POSIX shell lexer splits it into words (Python's
/// `shlex` with punctuation characters), with the files its output is redirected into. `None`
/// when the text does not split (an unbalanced quote).
pub fn command_words(text: &str) -> Option<Vec<(Vec<String>, Vec<String>)>> {
    let tokens = shlex_tokens(&text.replace('\n', " ; "))?;
    let is_separator = |t: &str| !t.is_empty() && t.chars().all(|c| matches!(c, ';' | '&' | '|' | '(' | ')'));
    let is_output =
        |t: &str| !t.is_empty() && t.contains('>') && t.chars().all(|c| matches!(c, '<' | '>' | '&' | '|'));
    let is_input = |t: &str| t.starts_with('<') && t[1..].chars().all(|c| matches!(c, '<' | '&'));
    let mut commands: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let (mut words, mut targets): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if is_separator(&token.text) {
            commands.push((std::mem::take(&mut words), std::mem::take(&mut targets)));
        } else if is_output(&token.text) || is_input(&token.text) {
            let following = tokens.get(index + 1).map(|t| t.text.clone()).unwrap_or_default();
            if is_output(&token.text) && !token.text.ends_with('&') && !following.is_empty() {
                targets.push(following);
            }
            index += 1;
        } else {
            words.push(token.text.clone());
        }
        index += 1;
    }
    commands.push((words, targets));
    Some(commands.into_iter().filter(|(w, t)| !w.is_empty() || !t.is_empty()).collect())
}

struct Token {
    text: String,
}

/// POSIX `shlex` with `punctuation_chars=";&|()<>"`, `whitespace_split`, no comments.
fn shlex_tokens(text: &str) -> Option<Vec<Token>> {
    const PUNCT: &[char] = &[';', '&', '|', '(', ')', '<', '>'];
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut word: Option<String> = None;
    let mut i = 0;
    let flush = |word: &mut Option<String>, tokens: &mut Vec<Token>| {
        if let Some(w) = word.take() {
            tokens.push(Token { text: w });
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            flush(&mut word, &mut tokens);
            i += 1;
        } else if PUNCT.contains(&c) {
            flush(&mut word, &mut tokens);
            let mut run = String::new();
            while i < chars.len() && PUNCT.contains(&chars[i]) {
                run.push(chars[i]);
                i += 1;
            }
            tokens.push(Token { text: run });
        } else if c == '\'' {
            let w = word.get_or_insert_with(String::new);
            i += 1;
            loop {
                let ch = *chars.get(i)?;
                i += 1;
                if ch == '\'' {
                    break;
                }
                w.push(ch);
            }
        } else if c == '"' {
            let w = word.get_or_insert_with(String::new);
            i += 1;
            loop {
                let ch = *chars.get(i)?;
                i += 1;
                if ch == '"' {
                    break;
                }
                if ch == '\\' {
                    let next = *chars.get(i)?;
                    if next == '"' || next == '\\' {
                        w.push(next);
                        i += 1;
                        continue;
                    }
                }
                w.push(ch);
            }
        } else if c == '\\' {
            let next = *chars.get(i + 1)?;
            word.get_or_insert_with(String::new).push(next);
            i += 2;
        } else {
            word.get_or_insert_with(String::new).push(c);
            i += 1;
        }
    }
    flush(&mut word, &mut tokens);
    // shlex drops a word that is empty because its quotes held nothing only when nothing else
    // was in it; an explicit `""` stays. Both are harmless here.
    Some(tokens)
}

/// `fnmatch.fnmatchcase(name, pattern)`: `*`, `?` and `[...]` (with `!` negation).
pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fn class_end(p: &[char], start: usize) -> Option<usize> {
        // `start` is just past `[`. Python: a `!` and then a `]` right away are part of the set.
        let mut j = start;
        if j < p.len() && p[j] == '!' {
            j += 1;
        }
        if j < p.len() && p[j] == ']' {
            j += 1;
        }
        while j < p.len() && p[j] != ']' {
            j += 1;
        }
        (j < p.len()).then_some(j)
    }
    fn class_matches(set: &[char], c: char) -> bool {
        let (negate, set) = match set.first() {
            Some('!') => (true, &set[1..]),
            _ => (false, set),
        };
        let mut found = false;
        let mut k = 0;
        while k < set.len() {
            if k + 2 < set.len() && set[k + 1] == '-' {
                if set[k] <= c && c <= set[k + 2] {
                    found = true;
                }
                k += 3;
            } else {
                if set[k] == c {
                    found = true;
                }
                k += 1;
            }
        }
        found != negate
    }
    fn go(n: &[char], p: &[char]) -> bool {
        let Some(&first) = p.first() else { return n.is_empty() };
        match first {
            '*' => {
                let rest = &p[1..];
                (0..=n.len()).any(|k| go(&n[k..], rest))
            }
            '?' => !n.is_empty() && go(&n[1..], &p[1..]),
            '[' => match class_end(p, 1) {
                Some(end) => !n.is_empty() && class_matches(&p[1..end], n[0]) && go(&n[1..], &p[end + 1..]),
                None => n.first() == Some(&'[') && go(&n[1..], &p[1..]),
            },
            c => n.first() == Some(&c) && go(&n[1..], &p[1..]),
        }
    }
    // Collapse runs of `*` so the matcher stays linear in practice.
    let mut compact: Vec<char> = Vec::with_capacity(p.len());
    for c in p {
        if c == '*' && compact.last() == Some(&'*') {
            continue;
        }
        compact.push(c);
    }
    go(&n, &compact)
}

/// `posixpath.normpath`.
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") { 2 } else { 1 }
    } else {
        0
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && parts.is_empty()) || parts.last() == Some(&"..") {
            parts.push(comp);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let joined = parts.join("/");
    let out = format!("{}{}", "/".repeat(initial), joined);
    if out.is_empty() { ".".into() } else { out }
}

/// `posixpath.join(a, b)` for two parts.
pub fn posix_join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}
