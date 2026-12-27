//! What the permission modes add to the gate: plan mode's read-only reading of a command,
//! the paths auto mode always reviews, and the reviewer prompt's parsing.

use std::path::{Component, Path};

use clite_core::ReviewVerdict;

use super::shell::readings;

/// Shell startup files: a line planted here runs in every later shell.
const RC_FILES: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".bash_logout",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".zlogin",
    ".zlogout",
    ".kshrc",
    ".cshrc",
    ".tcshrc",
    ".inputrc",
    "config.fish",
];

/// Why `path` is one that auto mode never lets through unreviewed (and normal mode asks
/// about even inside the workspace): a git repository's internals or a shell startup file.
pub fn protected_path(path: &Path) -> Option<String> {
    let mut parts = path.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    });
    if parts.any(|p| p == ".git") {
        return Some("it changes a git repository's internals (.git)".into());
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    if RC_FILES.contains(&name.as_str()) {
        return Some(format!(
            "{name} is a shell startup file: what is written there runs in every new shell"
        ));
    }
    None
}

/// Why `command` reaches a protected path, if it names one.
pub fn command_touches_protected(command: &str) -> Option<String> {
    for text in readings(command) {
        for word in text.split(|c: char| c.is_whitespace() || "'\";|&<>()`=".contains(c)) {
            let word = word.trim_end_matches('/');
            if word.is_empty() {
                continue;
            }
            if let Some(reason) = protected_path(Path::new(word)) {
                return Some(reason);
            }
        }
    }
    None
}

/// Programs that only read. A segment starting with one of these (and none of the writing
/// options checked in [`segment_reads_only`]) may run in plan mode.
const READ_ONLY_PROGRAMS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "find",
    "fd",
    "pwd",
    "echo",
    "printf",
    "which",
    "whereis",
    "type",
    "file",
    "stat",
    "du",
    "df",
    "tree",
    "sort",
    "uniq",
    "cut",
    "tr",
    "diff",
    "cmp",
    "date",
    "uname",
    "whoami",
    "id",
    "hostname",
    "ps",
    "jq",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "nl",
    "column",
    "true",
    "false",
    "test",
    "[",
    "cd",
    "env",
    "printenv",
    "uptime",
    "free",
    "lsblk",
    "ip",
    "ss",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "less",
    "more",
    "man",
    "tldr",
];

/// `git` subcommands that only read.
const GIT_READ_ONLY: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "blame",
    "describe",
    "shortlog",
    "grep",
    "remote",
    "branch",
    "tag",
    "cat-file",
    "reflog",
    "config",
];

/// Whether plan mode may run `command`: every part of it only reads.
pub fn plan_allows_command(command: &str) -> bool {
    let text = command.trim();
    if text.is_empty()
        || text.contains('`')
        || text.contains("$(")
        || text.contains("<(")
        || text.contains(">(")
    {
        return false;
    }
    if writes_by_redirection(text) {
        return false;
    }
    split_segments(text).iter().all(|segment| segment_reads_only(segment))
}

/// A `>` or `>>` that is not `2>&1`, `>&2` or into /dev/null.
fn writes_by_redirection(text: &str) -> bool {
    let cleaned = text
        .replace("2>&1", "")
        .replace("1>&2", "")
        .replace(">&2", "")
        .replace("2>/dev/null", "")
        .replace("&>/dev/null", "")
        .replace(">/dev/null", "")
        .replace("> /dev/null", "");
    cleaned.contains('>')
}

fn split_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let (mut single, mut double) = (false, false);
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ';' | '|' | '&' | '\n' if !single && !double => {
                if matches!(chars.peek(), Some('|') | Some('&')) {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    segments.push(current);
    segments.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn segment_reads_only(segment: &str) -> bool {
    let Ok(words) = shell_words::split(segment) else { return false };
    let mut words = words.into_iter().skip_while(|w| {
        w.contains('=') && !w.starts_with('-') && w.split('=').next().is_some_and(|n| !n.is_empty())
    });
    let Some(program) = words.next() else { return true };
    let program = program.rsplit('/').next().unwrap_or(&program).to_string();
    let args: Vec<String> = words.collect();
    match program.as_str() {
        "git" => {
            let sub = args.iter().find(|a| !a.starts_with('-')).map(String::as_str).unwrap_or("");
            if !GIT_READ_ONLY.contains(&sub) {
                return false;
            }
            match sub {
                // Listing only: a name, -d/-D/-m or --delete would change refs.
                "branch" | "tag" => args.iter().skip(1).all(|a| {
                    matches!(a.as_str(), "-a" | "-r" | "-v" | "-vv" | "--list" | "-l" | "--all" | "--remotes")
                        || a.starts_with("--sort")
                        || a.starts_with("--format")
                        || a.starts_with("--contains")
                }),
                "remote" => args.iter().skip(1).all(|a| a == "-v" || a == "show" || a == "get-url"),
                "config" => {
                    args.iter().any(|a| a == "--get" || a == "--list" || a == "-l" || a == "--get-all")
                }
                _ => true,
            }
        }
        "sed" => {
            args.iter().any(|a| a == "-n") && !args.iter().any(|a| a.starts_with("-i") || a == "--in-place")
        }
        "find" | "fd" => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprintf"
                    | "-fls"
                    | "-x"
                    | "-X"
            )
        }),
        "sort" => !args.iter().any(|a| a == "-o" || a.starts_with("--output")),
        "env" | "printenv" => args.iter().all(|a| !a.contains('=') && !a.starts_with('-')) && args.len() <= 1,
        "cargo" => matches!(args.first().map(String::as_str), Some("tree" | "metadata" | "--version")),
        other => READ_ONLY_PROGRAMS.contains(&other),
    }
}

/// The reviewer's reply: its first word decides; the rest of that line is the reason.
/// A model that thinks out loud is read too: a `<think>` block is skipped, and when the first
/// line decides nothing, a last line that starts with ALLOW or BLOCK (in capitals, as asked)
/// does.
pub fn parse_review(reply: &str) -> ReviewVerdict {
    let text = without_thinking(reply);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let first = lines.first().map(|l| verdict_of(l, false)).unwrap_or(ReviewVerdict::Unsure);
    if first != ReviewVerdict::Unsure || lines.len() < 2 {
        return first;
    }
    verdict_of(lines[lines.len() - 1], true)
}

/// The reply without a reasoning model's `<think>...</think>` (or what came before a lone
/// closing tag).
fn without_thinking(reply: &str) -> String {
    let mut text = reply.to_string();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>")] {
        if let Some(end) = text.rfind(close) {
            text = text[end + close.len()..].to_string();
        } else if let Some(start) = text.find(open) {
            text.truncate(start);
        }
    }
    text
}

/// The verdict a line opens with. `strict`: only the capital words count.
fn verdict_of(line: &str, strict: bool) -> ReviewVerdict {
    let mut parts = line.splitn(2, char::is_whitespace);
    let raw = parts.next().unwrap_or("").trim_matches(|c: char| ".,:;!*`\"'-#".contains(c));
    let rest = parts.next().unwrap_or("").trim().trim_start_matches(|c: char| "-:–—".contains(c)).trim();
    let word = if strict { raw.to_string() } else { raw.to_ascii_lowercase() };
    match word.as_str() {
        "allow" | "approve" if !strict => ReviewVerdict::Allow,
        "block" | "deny" if !strict => ReviewVerdict::Block(rest.chars().take(300).collect()),
        "ALLOW" => ReviewVerdict::Allow,
        "BLOCK" => ReviewVerdict::Block(rest.chars().take(300).collect()),
        _ => ReviewVerdict::Unsure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_lets_reading_commands_through() {
        for command in [
            "ls -la",
            "cat README.md | head -20",
            "grep -rn TODO src && wc -l src/*.rs",
            "git status",
            "git log --oneline -5",
            "git diff HEAD~1",
            "git branch -a",
            "find . -name '*.rs'",
            "sed -n 1,40p src/main.rs",
            "rg foo 2>/dev/null",
            "cd src; ls",
            "RUST_LOG=debug cat x",
        ] {
            assert!(plan_allows_command(command), "{command}");
        }
    }

    #[test]
    fn plan_stops_anything_that_writes() {
        for command in [
            "echo hi > notes.txt",
            "cat a >> b",
            "rm -rf build",
            "touch x",
            "git commit -m x",
            "git branch feature",
            "git push",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} ;",
            "sed -i s/a/b/ file",
            "sort -o out in",
            "ls $(rm -rf x)",
            "ls `touch y`",
            "cargo build",
            "python3 script.py",
            "ls && make",
            "curl https://example.com",
        ] {
            assert!(!plan_allows_command(command), "{command}");
        }
    }

    #[test]
    fn protected_paths() {
        assert!(protected_path(Path::new("/home/me/.bashrc")).is_some());
        assert!(protected_path(Path::new("repo/.git/config")).is_some());
        assert!(protected_path(Path::new("/home/me/.config/fish/config.fish")).is_some());
        assert!(protected_path(Path::new("src/main.rs")).is_none());
        assert!(protected_path(Path::new(".gitignore")).is_none());
        assert!(command_touches_protected("echo 'alias x=y' >> ~/.zshrc").is_some());
        assert!(command_touches_protected("cp hook .git/hooks/pre-commit").is_some());
        assert!(command_touches_protected("git status").is_none());
        assert!(command_touches_protected("cat .gitignore").is_none());
    }

    #[test]
    fn review_replies() {
        assert_eq!(parse_review("ALLOW"), ReviewVerdict::Allow);
        assert_eq!(parse_review("allow - matches the request"), ReviewVerdict::Allow);
        assert_eq!(
            parse_review("BLOCK: deletes the user's home\nmore"),
            ReviewVerdict::Block("deletes the user's home".into())
        );
        assert_eq!(parse_review("**Block** nope"), ReviewVerdict::Block("nope".into()));
        for unclear in ["", "I think it is fine", "maybe", "ESCALATE"] {
            assert_eq!(parse_review(unclear), ReviewVerdict::Unsure, "{unclear}");
        }
    }

    #[test]
    fn review_replies_of_models_that_think_first() {
        assert_eq!(parse_review("<think>the user asked for it</think>\nALLOW"), ReviewVerdict::Allow);
        assert_eq!(parse_review("<think>still thinking"), ReviewVerdict::Unsure);
        assert_eq!(
            parse_review("reasoning...</think>\n\nBLOCK: wipes /"),
            ReviewVerdict::Block("wipes /".into())
        );
        assert_eq!(
            parse_review("The request asks to clean the build.\nIt only touches build/.\nALLOW"),
            ReviewVerdict::Allow
        );
        assert_eq!(
            parse_review("It sends the key to a server.\n**BLOCK** leaks a secret"),
            ReviewVerdict::Block("leaks a secret".into())
        );
        // Only the capital words count on a last line: prose there decides nothing.
        assert_eq!(parse_review("Hmm.\nallow me to explain"), ReviewVerdict::Unsure);
        assert_eq!(parse_review("Hmm.\nBlock quotes are fine"), ReviewVerdict::Unsure);
    }
}
