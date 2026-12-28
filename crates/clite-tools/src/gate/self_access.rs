//! Whether a command reaches for the agent's own settings or credentials (port of
//! `tools/self_access.py`).
//!
//! The agent's `config.yaml` is its policy (approval mode, allowlist) and its `.env` holds its
//! credentials, so a command that reaches for them, or for any other file in `PROTECTED_PATHS`,
//! or that runs the agent's own management command line, can remove a gate or leak a key. Every
//! home counts: clite-rust's active home, its default root and each profile, and the Python
//! C-lite home. Such a command matches `agent_settings_access`, whose key is in
//! [`NEVER_REMEMBERED`]: the user is asked every time and the answer is never remembered. So is
//! a command that reads another process's environment (`/proc/$PPID/environ`), which holds
//! every key the child's environment was cleaned of.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;
use regex::Regex;

use super::DangerMatch;
use super::file_safety::{PROTECTED_PATHS, Scope, expand_user, resolve};
use super::patterns::absolute_path;
use super::shell::{
    Pattern, TooComplex, WRAPPERS, arguments_of, arguments_of_owned, code_payloads, command_words,
    expand_braces, expand_variables, fancy, fancy_is_match, fancy_replace, fnmatchcase, guard_parse_limits,
    in_set, lower_base, normalize_command, shell_plain, simple_commands, strip_quotes, variable_values,
};

pub const SELF_ACCESS_KEY: &str = "agent_settings_access";
pub const SELF_ACCESS_DESCRIPTION: &str = "reaches for this agent's own settings or credentials";
/// Writing a backup over the agent's settings: an overwrite, so auto mode asks about it too.
pub const SELF_RESTORE_KEY: &str = "agent_settings_restore";
pub const SELF_RESTORE_DESCRIPTION: &str =
    "overwrites this agent's own settings and credentials from a backup";
/// Keys the user is asked about every time: never remembered for the session, never put on the
/// allowlist. Editing the policy is how a gate gets removed.
pub const NEVER_REMEMBERED: &[&str] = &[SELF_ACCESS_KEY, SELF_RESTORE_KEY];

pub fn self_access_match() -> DangerMatch {
    DangerMatch { key: SELF_ACCESS_KEY.into(), description: SELF_ACCESS_DESCRIPTION.into() }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad regex {pattern:?}: {e}"))
}

/// Compiled once per distinct pattern (the home spellings differ per scope).
fn cached_fancy(pattern: String) -> Arc<Pattern> {
    static CACHE: Lazy<Mutex<HashMap<String, Arc<Pattern>>>> = Lazy::new(|| Mutex::new(HashMap::new()));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entry(pattern.clone()).or_insert_with(|| Arc::new(fancy(&pattern))).clone()
}

fn cached_re(pattern: String) -> Arc<Regex> {
    static CACHE: Lazy<Mutex<HashMap<String, Arc<Regex>>>> = Lazy::new(|| Mutex::new(HashMap::new()));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entry(pattern.clone()).or_insert_with(|| Arc::new(re(&pattern))).clone()
}

static PROTECTED_NAME: Lazy<Pattern> = Lazy::new(|| {
    let names: Vec<String> = PROTECTED_PATHS
        .iter()
        .filter_map(|name| {
            let base = name.rsplit('/').next().unwrap_or(name);
            (base.contains('.') || name.starts_with('.')).then(|| fancy_regex::escape(base).into_owned())
        })
        .collect();
    fancy(&format!(r"(?i)(?<![\w.\-])(?:{})(?![\w.\-])", names.join("|")))
});

/// Subcommands of the agent's own command line that change what it is allowed to do or what it
/// stores. Read-only uses are caught as well; the model has tools for those.
pub const OWN_CLI_SUBCOMMANDS: &[&str] = &[
    "tasks",
    "goals",
    "evolve",
    "integrity",
    "hosts",
    "auth",
    "serve",
    "dashboard",
    "config",
    "hooks",
    "plugins",
    "setup",
    "gateway",
    "profile",
    "tools",
    "model",
    "skills",
    "cron",
    "sessions",
    "backup",
    "update",
    "uninstall",
    // clite-rust's own words for the same things.
    "login",
    "logout",
    "keys",
    "secrets",
    "approvals",
    "allow",
    "allowlist",
];
/// Subcommands that replace or remove C-lite's own code: refused outright.
pub const CORE_CLI_SUBCOMMANDS: &[&str] = &["update", "uninstall", "integrity"];
const APP_NAME: &str = "clite";

static PYTHON: Lazy<Regex> = Lazy::new(|| re(r"^(?:(?:python|pypy)[\d.]*|py)$"));
static SUBSTITUTION: Lazy<Regex> = Lazy::new(|| re(r"\$\(([^()]*)\)|`([^`]*)`"));

/// Whether `command` runs `update`, `uninstall` or `integrity` of the agent's command line.
pub fn runs_core_changing_cli(command: &str, scope: &Scope) -> bool {
    if guard_parse_limits(command, 0).is_err() {
        return false; // the parse limits refuse it on their own
    }
    let plain = shell_plain(command);
    let expanded = expand_variables(&plain, &variable_values(&plain));
    let texts = [normalize_command(command), plain, expanded];
    texts.iter().any(|t| runs_own_cli(t, CORE_CLI_SUBCOMMANDS, scope))
        || code_payloads(command).iter().any(|p| runs_core_changing_cli(p, scope))
}

/// Whether `text` starts the agent's own command line with one of `subcommands`: by name, by
/// path, through `python -m`, through a wrapper such as `sudo`, or through a substitution such
/// as `$(command -v <name>)`.
fn runs_own_cli(text: &str, subcommands: &[&str], scope: &Scope) -> bool {
    own_cli_runs(text, scope).iter().any(|words| words.first().is_some_and(|w| in_set(w, subcommands)))
}

/// The words each run of the agent's own command line in `text` is given, lower-cased, from
/// its subcommand on (the global flags before it left out).
fn own_cli_runs(text: &str, scope: &Scope) -> Vec<Vec<String>> {
    let names = &scope.own_names;
    let substituted = SUBSTITUTION.replace_all(text, |caps: &regex::Captures<'_>| {
        let inner = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or("");
        if inner.split_whitespace().any(|w| names.contains(&lower_base(w))) {
            format!(" {APP_NAME} ")
        } else {
            caps[0].to_string()
        }
    });
    let mut runs = Vec::new();
    for words in simple_commands(&substituted, true) {
        let mut arguments = arguments_of_owned(&words, names);
        if arguments.is_none() && words.iter().any(|w| PYTHON.is_match(&lower_base(w))) {
            let module = (0..words.len().saturating_sub(1)).find(|&i| {
                words[i] == "-m" && words[i + 1].to_lowercase().split('.').next() == Some(APP_NAME)
            });
            arguments = module.map(|m| words[m + 2..].to_vec());
        }
        let Some(arguments) = arguments else { continue };
        let mut index = 0;
        while index < arguments.len() && arguments[index].starts_with('-') {
            index += if matches!(arguments[index].as_str(), "-p" | "--profile") { 2 } else { 1 };
        }
        if index < arguments.len() {
            runs.push(arguments[index..].iter().map(|w| w.to_lowercase()).collect());
        }
    }
    runs
}

/// Whether `command` runs `backup restore` of the agent's own command line, which writes a
/// backup over the agent's settings and credentials: asked about every time, in auto mode too.
pub fn runs_settings_restore(command: &str, scope: &Scope) -> bool {
    if guard_parse_limits(command, 0).is_err() {
        return false; // the parse limits refuse it on their own
    }
    let plain = shell_plain(command);
    let expanded = expand_variables(&plain, &variable_values(&plain));
    let restores = |words: &Vec<String>| {
        words.first().is_some_and(|w| w == "backup")
            && words[1..].iter().find(|w| !w.starts_with('-')).is_some_and(|w| w == "restore")
    };
    [normalize_command(command), plain, expanded].iter().any(|t| own_cli_runs(t, scope).iter().any(restores))
        || code_payloads(command).iter().any(|p| runs_settings_restore(p, scope))
}

pub fn settings_restore_match() -> DangerMatch {
    DangerMatch { key: SELF_RESTORE_KEY.into(), description: SELF_RESTORE_DESCRIPTION.into() }
}

/// The ways a command can spell one of the agent's home directories.
fn home_spellings(scope: &Scope) -> Vec<String> {
    let mut spellings: Vec<String> = Vec::new();
    for (dirname, env) in HOME_NAMES {
        let bare = dirname.trim_start_matches('.');
        spellings.extend([
            format!("~/{dirname}"),
            format!("$HOME/{dirname}"),
            format!("${{HOME}}/{dirname}"),
            format!("${env}"),
            format!("${{{env}}}"),
            format!("%{env}%"),
            format!("%LOCALAPPDATA%/{bare}"),
            format!("%USERPROFILE%/{dirname}"),
        ]);
    }
    for home in scope.home_variants() {
        spellings.push(home.to_string_lossy().into_owned());
    }
    let mut out: Vec<String> = spellings.into_iter().map(|s| s.replace('\\', "/")).collect();
    out.sort();
    out.dedup();
    out
}

/// Each home's directory name and the variable that names it.
const HOME_NAMES: &[(&str, &str)] = &[
    (clite_core::paths::HOME_DIRNAME, clite_core::paths::HOME_ENV),
    (clite_core::paths::LEGACY_HOME_DIRNAME, clite_core::paths::LEGACY_HOME_ENV),
];

const HOME_MARK: &str = "\0agent-home\0"; // normalize_command drops NUL bytes
static MARKED_PATH: Lazy<Regex> = Lazy::new(|| re(r#"\x00agent-home\x00([^\s;&|<>()"'`]*)"#));
const PATH_END: &str = r#"(?=[/\s;&|<>()"'`]|$)"#;
static SHELL_DECIDES: Lazy<Regex> = Lazy::new(|| re(r"[$`{}]"));
static GLOB: Lazy<Regex> = Lazy::new(|| re(r"[*?\[\]]"));
static PARENT_REFERENCE: Lazy<Regex> = Lazy::new(|| re(r"(?:^|[\s/=:])\.\.(?:[/\s;&|)]|$)"));

/// `text` with every spelling of an agent home replaced by a mark, longest first.
fn mark_agent_homes(text: &str, scope: &Scope) -> String {
    let mut spellings = home_spellings(scope);
    spellings.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    let alternatives: Vec<String> = spellings.iter().map(|s| fancy_regex::escape(s).into_owned()).collect();
    let marker = cached_fancy(format!("(?i)(?:{}){PATH_END}", alternatives.join("|")));
    let marked = fancy_replace(&marker, text, |_| HOME_MARK.to_string());
    let mut dirnames = scope.home_dirnames.clone();
    dirnames.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let names: Vec<String> = dirnames.iter().map(|d| fancy_regex::escape(d).into_owned()).collect();
    let relative = cached_fancy(format!(r"(?i)(?<![\w./~$\-])(?:{}){PATH_END}", names.join("|")));
    fancy_replace(&relative, &marked, |_| HOME_MARK.to_string())
}

/// Whether the shell could turn `word` into `name`.
fn could_name(word: &str, name: &str) -> bool {
    if SHELL_DECIDES.is_match(word) {
        return true;
    }
    let (word, name) = (word.to_lowercase(), name.to_lowercase());
    if GLOB.is_match(&word) { fnmatchcase(&name, &word) } else { word == name }
}

fn protected_candidates() -> Vec<Vec<&'static str>> {
    PROTECTED_PATHS.iter().map(|n| n.split('/').collect()).collect()
}

/// Whether the path `parts` inside a home is a protected file, could expand to one, or is a
/// directory that holds one.
fn names_protected(parts: &[&str]) -> bool {
    let mut candidates = protected_candidates();
    for (depth, part) in parts.iter().enumerate() {
        candidates.retain(|c| c.len() > depth && could_name(part, c[depth]));
        if candidates.is_empty() {
            return false;
        }
    }
    true
}

const WHOLE_HOME_TAKERS: &[&str] = &["cp", "mv", "rm", "rsync", "scp", "sftp", "tar", "zip", "7z", "install"];

fn takes_whole_home(text: &str) -> bool {
    simple_commands(text, true).iter().any(|w| arguments_of(w, WHOLE_HOME_TAKERS).is_some())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    None,
    Dir,
    File,
}

/// How a path inside a home reaches a protected file: names one (`File`), is the home or a
/// directory holding one (`Dir`, a reach only for a command that takes it whole), or nothing.
fn protected_reach(tail: &str) -> Reach {
    let parts: Vec<&str> = tail.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") {
        return Reach::File;
    }
    if !parts.is_empty()
        && could_name(parts[0], "profiles")
        && (parts.len() <= 2 || names_protected(&parts[2..]))
    {
        return Reach::File;
    }
    let mut reach = Reach::None;
    for candidate in protected_candidates() {
        let all = parts.iter().zip(&candidate).all(|(p, s)| could_name(p, s));
        if candidate.len() <= parts.len() && all {
            return Reach::File;
        }
        if reach != Reach::Dir && candidate.len() > parts.len() && all {
            reach = Reach::Dir;
        }
    }
    reach
}

/// Where `cwd` is inside each agent home that contains it, as a path from that home.
fn tails_inside_agent_homes(cwd: &str, scope: &Scope) -> Vec<String> {
    if cwd.is_empty() {
        return Vec::new();
    }
    let directory = resolve(&expand_user(cwd));
    let mut homes: Vec<std::path::PathBuf> = scope.homes.iter().map(|h| resolve(h)).collect();
    homes.dedup();
    homes
        .iter()
        .filter_map(|home| directory.strip_prefix(home).ok())
        .map(|rel| {
            let s = rel.to_string_lossy().replace('\\', "/");
            if s.is_empty() { ".".to_string() } else { s }
        })
        .collect()
}

fn reaches_into_agent_home(text: &str, cwd: &str, scope: &Scope) -> bool {
    let marked = mark_agent_homes(text, scope);
    if marked.contains(HOME_MARK) {
        let tails: Vec<String> = MARKED_PATH.captures_iter(&marked).map(|c| c[1].to_string()).collect();
        if fancy_is_match(&PROTECTED_NAME, text) {
            return true;
        }
        if tails.iter().any(|t| protected_reach(t) == Reach::File) {
            return true;
        }
        if takes_whole_home(&marked) && tails.iter().any(|t| protected_reach(t) != Reach::None) {
            return true;
        }
    }
    let tails = tails_inside_agent_homes(cwd, scope);
    tails.iter().any(|t| protected_reach(t) != Reach::None)
        || (!tails.is_empty() && PARENT_REFERENCE.is_match(text))
}

// ── what a command does with a path inside a home ──────────────────────────────────────

const READERS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "ls",
    "stat",
    "file",
    "wc",
    "du",
    "tree",
    "find",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "diff",
    "cmp",
    "sort",
    "uniq",
    "cut",
    "jq",
    "yq",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "base64",
    "xxd",
    "od",
    "hexdump",
    "strings",
    "readlink",
    "realpath",
    "test",
    "[",
    "echo",
    "printf",
    "sqlite3",
    "sed",
    "awk",
    "nl",
    "column",
    "tac",
    "basename",
    "dirname",
    "tr",
    "cd",
    "pushd",
    "pwd",
    "type",
    "which",
];
const CONTENT_RECURSIVE: &[&str] = &["rg", "ag", "ack"];
const GREPS: &[&str] = &["grep", "egrep", "fgrep"];
const RECURSIVE_TAKERS: &[&str] = &["rsync", "scp", "tar", "zip", "7z", "find", "chmod", "chown", "chgrp"];
const RUNNERS: &[&str] = &[
    "python", "python2", "python3", "pypy", "pypy3", "node", "nodejs", "bash", "sh", "zsh", "dash", "perl",
    "ruby", "php", "lua", "deno", "bun", "source", ".",
];
const HOME_COPIERS: &[&str] = &["cp", "install", "ln", "rsync", "scp"];
static SQL_WRITE: Lazy<Regex> = Lazy::new(|| {
    re(
        r"(?i)\b(?:insert|update|delete|drop|create|alter|replace|attach|vacuum|reindex|pragma)\b|\.(?:restore|import|save|backup|output|once)\b",
    )
});
const FIND_WRITES: &[&str] =
    &["-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls"];
static WRITE_REDIRECT: Lazy<Regex> = Lazy::new(|| re(r"^(?:\d|&)?>>?\|?\s*([^\s;&|<>()]+)"));

/// Each agent home as its path steps, configured and resolved.
fn home_texts(scope: &Scope) -> Vec<Vec<String>> {
    let mut homes: Vec<String> =
        scope.home_variants().iter().map(|h| h.to_string_lossy().replace('\\', "/")).collect();
    homes.sort();
    homes.dedup();
    homes.iter().map(|h| h.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()).collect()
}

/// Whether path step `step` could name `name`. A glob that does not start with a dot does not
/// match a dot-named directory (`*` skips `.clite`), as in every shell.
fn could_be_step(step: &str, name: &str) -> bool {
    if name.starts_with('.') && !step.starts_with('.') && GLOB.is_match(step) && !SHELL_DECIDES.is_match(step)
    {
        return false;
    }
    could_name(step, name)
}

/// `path` as a path inside an agent home, or `None`. `""` is the home itself.
fn home_tail(path: Option<&str>, homes: &[Vec<String>]) -> Option<String> {
    let steps: Vec<&str> = path?.split('/').filter(|s| !s.is_empty()).collect();
    for home in homes {
        if steps.len() >= home.len() && steps.iter().zip(home).all(|(s, n)| could_be_step(s, n)) {
            return Some(steps[home.len()..].join("/"));
        }
    }
    None
}

/// Whether `path` is a directory above an agent home (`~`, `/`).
fn holds_a_home(path: Option<&str>, homes: &[Vec<String>]) -> bool {
    let Some(path) = path else { return false };
    let steps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    homes
        .iter()
        .any(|home| steps.len() < home.len() && steps.iter().zip(home).all(|(s, n)| could_be_step(s, n)))
}

static BRACED_NAME: Lazy<Regex> = Lazy::new(|| re(r"\$\{(\w+)\}"));

/// `${NAME}` written `$NAME`, and the variables that name a home replaced by its path.
fn with_home_variables(text: &str, scope: &Scope) -> String {
    let mut text = BRACED_NAME.replace_all(text, "$$$1").into_owned();
    for (env, home) in &scope.home_envs {
        if !text.contains(env.as_str()) {
            continue;
        }
        let pattern = cached_re(format!(r"\${env}\b|%{env}%", env = regex::escape(env)));
        let home = home.to_string_lossy().replace('\\', "/");
        text = pattern.replace_all(&text, regex::NoExpand(&home)).into_owned();
    }
    text
}

/// Every word that can be a path: plain words, and the value of `--option=value`.
fn option_values(arguments: &[String]) -> Vec<String> {
    let mut values = Vec::new();
    for word in arguments {
        if word.starts_with('-') {
            if let Some((_, v)) = word.split_once('=') {
                values.push(v.to_string());
            }
        } else if !word.contains("://") && !word.starts_with('<') && !WRITE_REDIRECT.is_match(word) {
            values.push(word.clone());
        }
    }
    values
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Read,
    Run,
    Copy,
    Write,
}

fn recurses(name: &str, kind: Kind, arguments: &[String]) -> bool {
    let flags: Vec<&String> =
        arguments.iter().filter(|w| w.starts_with('-') && !w.starts_with("--")).collect();
    if kind == Kind::Read {
        return in_set(name, CONTENT_RECURSIVE)
            || (in_set(name, GREPS)
                && (flags.iter().any(|f| f.to_lowercase().contains('r'))
                    || arguments.iter().any(|w| w == "-d" || w == "--recursive")));
    }
    if in_set(name, RECURSIVE_TAKERS) && !matches!(name, "chmod" | "chown" | "chgrp") {
        return true;
    }
    arguments.iter().any(|w| w == "--recursive" || w == "--archive")
        || flags.iter().any(|f| f.contains('r') || f.contains('R') || f.contains('a'))
}

fn kind(name: &str, arguments: &[String]) -> Kind {
    if in_set(name, READERS) {
        if name == "sed" && arguments.iter().any(|w| w.starts_with("-i") || w == "--in-place") {
            return Kind::Write;
        }
        if name == "find" && arguments.iter().any(|w| in_set(w, FIND_WRITES)) {
            return Kind::Write;
        }
        if name == "sqlite3" && SQL_WRITE.is_match(&arguments.join(" ")) {
            return Kind::Write;
        }
        if arguments.iter().any(|w| w == "-o" || w == "--output" || w.starts_with("--output=")) {
            return Kind::Write;
        }
        return Kind::Read;
    }
    if in_set(name, RUNNERS) || PYTHON.is_match(name) {
        return Kind::Run;
    }
    if in_set(name, HOME_COPIERS) { Kind::Copy } else { Kind::Write }
}

/// The command `words` runs, past wrappers such as `sudo` and `xargs`, and its arguments.
fn wrapped_command(words: &[String]) -> (String, Vec<String>) {
    let mut index = 0;
    while index + 1 < words.len() && in_set(&lower_base(&words[index]), WRAPPERS) {
        index += 1;
    }
    (lower_base(&words[index]), words[index + 1..].to_vec())
}

fn copy_destination(arguments: &[String]) -> Option<String> {
    for (index, word) in arguments.iter().enumerate() {
        if (word == "-t" || word == "--target-directory") && index + 1 < arguments.len() {
            return Some(arguments[index + 1].clone());
        }
        if let Some(v) = word.strip_prefix("--target-directory=") {
            return Some(v.to_string());
        }
    }
    option_values(arguments).pop()
}

/// Whether one simple command, run in `where_`, writes into an agent home, or reads a protected
/// file in one (or every file under one).
fn words_reach_home(words: &[String], where_: Option<&str>, scope: &Scope, homes: &[Vec<String>]) -> bool {
    let user_home = scope.user_home.as_deref();
    let (name, arguments) = wrapped_command(words);
    let kind = kind(&name, &arguments);
    let paths: Vec<Option<String>> =
        option_values(&arguments).iter().map(|v| absolute_path(v, where_, user_home)).collect();
    if recurses(&name, kind, &arguments) && paths.iter().any(|p| holds_a_home(p.as_deref(), homes)) {
        return true;
    }
    let tails: Vec<Option<String>> = paths.iter().map(|p| home_tail(p.as_deref(), homes)).collect();
    if tails.iter().flatten().any(|t| protected_reach(t) == Reach::File) {
        return true;
    }
    match kind {
        Kind::Read => {
            recurses(&name, kind, &arguments)
                && tails.iter().flatten().any(|t| protected_reach(t) != Reach::None)
        }
        Kind::Run => {
            let script = arguments.iter().position(|w| !w.starts_with('-')).unwrap_or(arguments.len());
            let code_option = arguments[..script].iter().any(|w| matches!(w.as_str(), "-c" | "-e" | "-"));
            if code_option && home_tail(where_, homes).is_some() {
                return true;
            }
            tails.iter().skip(1).any(Option::is_some)
        }
        Kind::Copy => {
            let destination = copy_destination(&arguments);
            let path = destination.and_then(|d| absolute_path(&d, where_, user_home));
            home_tail(path.as_deref(), homes).is_some()
        }
        Kind::Write => home_tail(where_, homes).is_some() || tails.iter().any(Option::is_some),
    }
}

/// Whether `text` writes anywhere inside an agent home, or reads its credentials.
fn writes_into_agent_home(text: &str, cwd: &str, scope: &Scope) -> bool {
    let user_home = scope.user_home.as_deref();
    let homes = home_texts(scope);
    let mut where_: Option<String> = if cwd.is_empty() { None } else { absolute_path(cwd, None, user_home) };
    let text = with_home_variables(text, scope);
    let commands = command_words(&text)
        .unwrap_or_else(|| simple_commands(&text, true).into_iter().map(|w| (w, Vec::new())).collect());
    for (words, targets) in commands {
        if targets
            .iter()
            .any(|t| home_tail(absolute_path(t, where_.as_deref(), user_home).as_deref(), &homes).is_some())
        {
            return true;
        }
        if words.is_empty() {
            continue;
        }
        if words[0] == "cd" || words[0] == "pushd" {
            let target = words.get(1).map(String::as_str).unwrap_or("~");
            where_ = if target.starts_with('-') {
                None
            } else {
                absolute_path(target, where_.as_deref(), user_home)
            };
            continue;
        }
        if words_reach_home(&words, where_.as_deref(), scope, &homes) {
            return true;
        }
    }
    false
}

// ── the environment of another process ─────────────────────────────────────────────────

static PROC: Lazy<Regex> = Lazy::new(|| re(r"/proc\b"));
static ENVIRON_WORD: Lazy<Pattern> = Lazy::new(|| fancy(r"(?<![.\w])environ\b"));
static ENVIRON_CALL: Lazy<Regex> = Lazy::new(|| re(r"\.environ\s*\("));
static PROC_PATH: Lazy<Regex> = Lazy::new(|| re(r#"/[^\s'"`;&|<>()]*/[^\s'"`;&|<>()]*/[^\s'"`;&|<>()]*"#));
static PS_ENV: Lazy<Regex> = Lazy::new(|| re(r"^[A-Za-z]*e[A-Za-z]*$"));

/// Whether `text` reads a process's environment: `/proc/<pid>/environ` however the pid and the
/// names are spelled (`$PPID`, `self`, `*`, `/pro?/1/env*`), the same through psutil, or
/// `ps e`, which prints each process's environment.
pub fn reads_process_environment(text: &str) -> bool {
    if (PROC.is_match(text) && fancy_is_match(&ENVIRON_WORD, text)) || ENVIRON_CALL.is_match(text) {
        return true;
    }
    for m in PROC_PATH.find_iter(text) {
        let steps: Vec<&str> = m.as_str().split('/').filter(|s| !s.is_empty()).collect();
        if steps.len() == 3 && could_name(steps[0], "proc") && could_name(steps[2], "environ") {
            return true;
        }
    }
    simple_commands(text, true).iter().any(|words| {
        arguments_of(words, &["ps"]).is_some_and(|a| a.first().is_some_and(|f| PS_ENV.is_match(f)))
    })
}

/// A match when `command` reaches for the agent's own settings or credentials: it runs the
/// agent's own management command, names a path into one of its homes that is (or could expand
/// to) a protected file or a directory holding one, runs from inside such a directory, writes
/// into a home, or reads another process's environment.
pub fn detect_self_access(command: &str, cwd: &str, scope: &Scope) -> Option<DangerMatch> {
    match self_access(command, cwd, 0, scope) {
        Ok(true) | Err(_) => Some(self_access_match()),
        Ok(false) => None,
    }
}

fn self_access(command: &str, cwd: &str, depth: usize, scope: &Scope) -> Result<bool, TooComplex> {
    guard_parse_limits(command, depth)?;
    let normalized = normalize_command(command);
    let plain = shell_plain(command);
    let values = variable_values(&plain);
    let readings = [normalized.clone(), plain, strip_quotes(&normalized.replace('\\', "/"))];
    for text in &readings {
        for expanded in [text.clone(), expand_variables(text, &values)] {
            // The agent's own command line is a reach only when the command runs it; a bare
            // mention inside another command's argument is data (`grep 'clite gateway'`).
            if runs_own_cli(&expanded, OWN_CLI_SUBCOMMANDS, scope)
                || reaches_into_agent_home(&expanded, cwd, scope)
                || reads_process_environment(&expanded)
            {
                return Ok(true);
            }
        }
    }
    // What a command writes is read from its words as the shell splits them, quotes intact.
    let mut written = vec![normalized.clone()];
    for t in [expand_variables(&normalized, &values), expand_braces(&normalized)] {
        if !written.contains(&t) {
            written.push(t);
        }
    }
    for text in &written {
        if writes_into_agent_home(text, cwd, scope) {
            return Ok(true);
        }
    }
    for payload in code_payloads(command) {
        if self_access(&payload, cwd, depth + 1, scope)? {
            return Ok(true);
        }
    }
    Ok(false)
}
