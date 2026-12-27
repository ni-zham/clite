//! Asking before an MCP server's tool runs.
//!
//! A server's tool may do anything on the machine it runs on (a `system_exec_root` on another
//! PC is only a name), so every call goes through the approval gate as a classified action
//! (`clite_tools::gate::check_tool_action`), the way the router commands of the `mikrotik` tool
//! do. The two resource tools only read and are not asked about.
//!
//! Each server may say which of its tools only read, and which are asked about every time:
//!
//! ```yaml
//! mcp_servers:
//!   files:
//!     command: npx
//!     approval:
//!       read: [read_file, list_directory]   # or ["*"]: run without asking, in plan mode too
//!       always_ask: [move_file]             # or ["*"]: asked every time, auto mode too
//! ```
//!
//! A name is the server's own tool name (`read_file`) or the name the agent sees
//! (`mcp_files_read_file`). Each call is classified like this:
//!
//! - **Strict** (asked every time with only once / deny on offer, never remembered, never left
//!   to the auto-mode reviewer): an argument holds something dangerous (a command that
//!   destroys data, the agent's own settings or credentials, what the terminal refuses outright,
//!   arguments too big or too deep to read); the tool is in `always_ask`; the server marks it
//!   `destructiveHint: true` and not `readOnlyHint: true`; or its name says it deletes or
//!   destroys something, or runs as root (`delete_file`, `dropTable`, `system_exec_root`).
//! - **Reads**: a tool in `read` with none of the above runs without asking in every mode.
//!   The server's own `readOnlyHint` is not enough: a server can say what it likes about its
//!   tools, so only the owner's list counts.
//! - **Everything else** is one ordinary match, `mcp_call_<server>_<tool>`. With
//!   `approvals.ask: destructive` (the default) it runs without asking in normal, accept-edits
//!   and auto mode: only what destroys something is asked about, and nothing about this call
//!   says it does. With `approvals.ask: all`, or the key in `approvals.also_ask`, it is asked
//!   in normal and accept-edits mode (once / session / always / deny) and reviewed in auto
//!   mode. It is refused in an unattended run and in plan mode, and let through in bypass.

use clite_core::ToolContext;
use clite_tools::gate::{DangerMatch, text_dangers};
use serde_json::Value;

use super::{py_str, safe_name, tool_name};

/// How deep into the arguments the strings are looked for.
const MAX_DEPTH: usize = 8;
/// How many pieces of text are read in one call's arguments, at most.
const MAX_PIECES: usize = 200;
/// How many characters are read in one call's arguments, at most. Reading costs time on every
/// call (a fifth of a second for this much program text), and more is asked about each time.
const MAX_CHARS: usize = 100_000;
/// A longer string is read in pieces of this many characters (the most the terminal reads of
/// one command), which overlap a little.
const PIECE_CHARS: usize = 20_000;
const PIECE_OVERLAP: usize = 500;
/// How much of the call the approval card shows.
const CARD_CHARS: usize = 600;

/// The key of the match for arguments too big or too deeply nested to read.
pub(crate) const UNREAD_KEY: &str = "parse_limit";

/// The tool names in one list of a server's `approval` block.
#[derive(Debug, Clone, Default, PartialEq)]
struct Names {
    /// `"*"`: every tool.
    all: bool,
    names: Vec<String>,
}

impl Names {
    fn from_value(value: Option<&Value>) -> Names {
        let items: Vec<String> = match value {
            Some(Value::Array(items)) => items.iter().map(py_str).collect(),
            Some(Value::String(one)) => vec![one.clone()],
            _ => Vec::new(),
        };
        let items: Vec<String> =
            items.into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        Names { all: items.iter().any(|n| n == "*"), names: items }
    }

    fn holds(&self, server: &str, tool: &str) -> bool {
        self.all || self.names.iter().any(|n| n == tool || *n == tool_name(server, tool))
    }
}

/// A server's `approval` block (see the module docs).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ApprovalPolicy {
    read: Names,
    always_ask: Names,
}

impl ApprovalPolicy {
    /// The `approval` block of a server's spec; none means every tool is asked about.
    pub(crate) fn from_spec(spec: &Value) -> ApprovalPolicy {
        let block = spec.get("approval");
        ApprovalPolicy {
            read: Names::from_value(block.and_then(|b| b.get("read"))),
            always_ask: Names::from_value(block.and_then(|b| b.get("always_ask"))),
        }
    }

    /// Whether a call of `tool` runs without asking when its arguments hold nothing dangerous:
    /// the owner listed it in `read` and nothing about the tool itself makes it strict.
    pub(crate) fn reads(&self, server: &str, tool: &str, annotations: &Value) -> bool {
        self.read.holds(server, tool) && self.strict_reason(server, tool, annotations).is_none()
    }

    /// Why every call of `tool` is asked about each time, whatever its arguments, or `None`.
    fn strict_reason(&self, server: &str, tool: &str, annotations: &Value) -> Option<&'static str> {
        if self.always_ask.holds(server, tool) {
            return Some("its server's approval settings ask about it every time");
        }
        let flag = |key: &str| annotations.get(key).and_then(Value::as_bool);
        if flag("destructiveHint") == Some(true) && flag("readOnlyHint") != Some(true) {
            return Some("the server marks it as destructive");
        }
        name_reason(tool)
    }
}

/// Words in a tool's name that mean it runs with more rights than the user's own.
const ROOT_WORDS: &[&str] = &["root", "sudo", "su", "elevated", "privileged"];
/// Words in a tool's name that mean it destroys something.
const DESTROY_WORDS: &[&str] = &[
    "delete",
    "remove",
    "rm",
    "destroy",
    "drop",
    "wipe",
    "erase",
    "purge",
    "truncate",
    "overwrite",
    "kill",
    "uninstall",
    "shutdown",
    "reboot",
];

/// The words of a tool name: split at `_ - . /` and other punctuation, and where camelCase
/// starts a new word (`deleteFile`, `HTTPRequest`), lowercased.
pub(crate) fn name_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        let previous = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1).copied();
        let starts_word = c.is_uppercase()
            && previous.is_some_and(|p| {
                p.is_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if starts_word && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        word.extend(c.to_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn name_reason(tool: &str) -> Option<&'static str> {
    let words = name_words(tool);
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    if has(ROOT_WORDS) {
        Some("its name says it runs as root or with elevated rights")
    } else if has(DESTROY_WORDS) {
        Some("its name says it deletes or destroys something")
    } else {
        None
    }
}

/// What the gate is told about one call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Classification {
    pub matches: Vec<DangerMatch>,
    pub strict: bool,
}

/// The key a call of `tool` on `server` is approved under (session / always). Never one that
/// starts `mcp_sampling_`, which the gate counts as a change that destroys nothing.
pub(crate) fn call_key(server: &str, tool: &str) -> String {
    format!("mcp_call_{}_{}", safe_name(server), safe_name(tool))
}

/// Classify one call of `tool` on `server` with `args` (see the module docs).
pub(crate) fn classify(
    server: &str,
    tool: &str,
    annotations: &Value,
    policy: &ApprovalPolicy,
    args: &Value,
    ctx: &ToolContext,
) -> Classification {
    let dangers = argument_dangers(args, ctx);
    let reason = policy.strict_reason(server, tool, annotations);
    // A danger auto mode frees (C-lite's own settings) does not make the call strict there.
    let strict = reason.is_some() || dangers.iter().any(|d| !clite_tools::gate::auto_free(&d.key, ctx));
    if !strict && policy.read.holds(server, tool) {
        return Classification { matches: Vec::new(), strict: false };
    }
    let mut description = format!("calls {tool} on the MCP server {server}");
    if let Some(reason) = reason {
        description.push_str(&format!(" ({reason})"));
    }
    let mut matches = vec![DangerMatch { key: call_key(server, tool), description }];
    for danger in dangers {
        if matches.iter().all(|m| m.key != danger.key) {
            matches.push(danger);
        }
    }
    Classification { matches, strict }
}

/// What is dangerous in the strings of `args` (keys and values), each key once. Arguments too
/// big or too deeply nested to read in full are a danger of their own: what cannot be read is
/// asked about rather than waved through.
pub fn argument_dangers(args: &Value, ctx: &ToolContext) -> Vec<DangerMatch> {
    let mut pieces = Pieces::default();
    let read_whole = pieces.collect(args, 0);
    let mut found: Vec<DangerMatch> = Vec::new();
    if !read_whole {
        found.push(DangerMatch {
            key: UNREAD_KEY.into(),
            description: "arguments too large or too deeply nested to inspect".into(),
        });
    }
    for piece in pieces.texts {
        for danger in text_dangers(piece, ctx) {
            if found.iter().all(|f| f.key != danger.key) {
                found.push(danger);
            }
        }
    }
    found
}

/// The text of a call's arguments, in pieces small enough to read.
#[derive(Default)]
struct Pieces<'a> {
    texts: Vec<&'a str>,
    chars: usize,
}

impl<'a> Pieces<'a> {
    /// Gather the strings of `value`; false when some of it was left unread.
    fn collect(&mut self, value: &'a Value, depth: usize) -> bool {
        match value {
            Value::String(text) => self.add(text),
            Value::Array(items) if depth < MAX_DEPTH => items.iter().all(|v| self.collect(v, depth + 1)),
            Value::Object(map) if depth < MAX_DEPTH => {
                map.iter().all(|(k, v)| self.add(k) && self.collect(v, depth + 1))
            }
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            _ => true,
        }
    }

    /// Add `text` as one piece, or a long one as overlapping pieces, while there is room.
    fn add(&mut self, text: &'a str) -> bool {
        if text.trim().is_empty() {
            return true;
        }
        let mut start = 0;
        loop {
            let end = byte_after_chars(text, start, PIECE_CHARS);
            let piece = &text[start..end];
            self.chars += piece.chars().count();
            if self.texts.len() >= MAX_PIECES || self.chars > MAX_CHARS {
                return false;
            }
            self.texts.push(piece);
            if end == text.len() {
                return true;
            }
            let next = byte_after_chars(text, start, PIECE_CHARS - PIECE_OVERLAP);
            start = if next > start { next } else { end };
        }
    }
}

/// The byte offset `chars` characters after `from` in `text` (or its end).
fn byte_after_chars(text: &str, from: usize, chars: usize) -> usize {
    text[from..].char_indices().nth(chars).map(|(i, _)| from + i).unwrap_or(text.len())
}

/// What the approval card shows: `<server>.<tool> <arguments as compact JSON>`, without
/// credentials, clipped.
pub(crate) fn action_text(server: &str, tool: &str, args: &Value) -> String {
    let text = clite_tools::gate::redact(&format!("{server}.{tool} {args}"));
    if text.chars().count() > CARD_CHARS {
        format!("{}...", text.chars().take(CARD_CHARS).collect::<String>())
    } else {
        text
    }
}
