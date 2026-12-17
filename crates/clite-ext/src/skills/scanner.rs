//! A deeper scan for a skill or plugin that came from outside (port of `skills/scanner.py`).
//!
//! `clite_state::threats::scan_text` finds the injection patterns in one piece of text. A
//! bundle is more than its `SKILL.md`: it can carry scripts, and a script runs with the
//! user's own rights once the agent calls it. This reads the whole bundle and reports what
//! would be written before anything is written: every text file, the commands each script
//! contains, and the hosts the bundle talks to.
//!
//! A finding is a refusal, not a rewrite: the bundle is installed only if the user reads the
//! report and says yes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use clite_state::threats::{describe, scan_text};
use once_cell::sync::Lazy;
use regex::Regex;

/// Files under a directory named `scripts` are reported command by command.
const SCRIPT_DIR: &str = "scripts";
const COMMANDS: &[(&str, &str)] = &[
    (r"subprocess\.(?:run|call|check_call|check_output|Popen)\s*\(", "subprocess"),
    (r"os\.system\s*\(", "os.system"),
    (r"os\.popen\s*\(", "os.popen"),
    (r"\bshell\s*=\s*True\b", "shell=True"),
    (r"\bsh\s+-c\b", "sh -c"),
    (r"\bbash\s+-c\b", "bash -c"),
    (r"\beval\s*\(", "eval"),
    (r"\bexec\s*\(", "exec"),
    (r"\b(?:curl|wget)\b", "download"),
    (r"\b(?:nc|netcat|ncat)\b", "netcat"),
    (r"\brm\s+-rf\b", "rm -rf"),
    (r"\bchmod\s+\+x\b", "chmod +x"),
    (r"\b(?:pip|pip3)\s+install\b", "pip install"),
    (r"\bnpm\s+(?:install|i)\b", "npm install"),
];
static COMPILED: Lazy<Vec<(Regex, &'static str)>> =
    Lazy::new(|| COMMANDS.iter().map(|(p, n)| (Regex::new(p).expect("command pattern"), *n)).collect());
static URL: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b(?:https?|ftp|ssh)://([A-Za-z0-9.\-]+)").unwrap());
/// `curl evil.test` with no scheme is common enough to be worth naming.
static BARE_HOST: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b(?:curl|wget|nc|ncat|ssh|scp)\s+(?:-\S+\s+)*([A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b").unwrap()
});
const SCRIPT_SUFFIXES: &[&str] = &["py", "sh", "bash", "zsh", "js", "mjs", "cjs", "rb", "pl", "ps1"];
/// A NUL byte in the first block is the classic sign of a binary file.
const BINARY_SNIFF: usize = 8192;

/// What a bundle from outside contains, ready to be shown to a person.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanReport {
    /// path -> the threat ids found in it.
    pub threats: BTreeMap<String, String>,
    /// path -> the commands a script contains.
    pub scripts: BTreeMap<String, Vec<String>>,
    pub hosts: Vec<String>,
    pub binaries: Vec<String>,
    pub text_files: usize,
}

impl ScanReport {
    /// True when the bundle may not be installed on the user's own say-so alone.
    pub fn blocked(&self) -> bool {
        !self.threats.is_empty() || !self.binaries.is_empty()
    }

    /// True when there is nothing to refuse but something worth reading first.
    pub fn review(&self) -> bool {
        !self.scripts.is_empty() || !self.hosts.is_empty()
    }

    pub fn clean(&self) -> bool {
        !self.blocked() && !self.review()
    }

    /// The report as plain lines, one finding per line.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.threats.iter().map(|(p, w)| format!("refused  {p}: {w}")).collect();
        out.extend(self.binaries.iter().map(|p| format!("refused  {p}: not a text file")));
        out.extend(self.scripts.iter().map(|(p, c)| format!("script   {p}: {}", c.join(", "))));
        if !self.hosts.is_empty() {
            out.push(format!("hosts    {}", self.hosts.join(", ")));
        }
        out
    }

    /// One line for a caller that has no room for the whole report.
    pub fn summary(&self) -> String {
        if self.blocked() {
            format!("{} flagged file(s), {} binary file(s)", self.threats.len(), self.binaries.len())
        } else if self.review() {
            format!("{} script(s), {} host(s)", self.scripts.len(), self.hosts.len())
        } else {
            "nothing to report".into()
        }
    }
}

/// True when the bytes are not text: a NUL byte in the head is the usual giveaway.
pub fn looks_binary(content: &[u8]) -> bool {
    content[..content.len().min(BINARY_SNIFF)].contains(&0)
}

/// The command names a script contains, in pattern order.
pub fn extract_commands(text: &str) -> Vec<String> {
    COMPILED.iter().filter(|(re, _)| re.is_match(text)).map(|(_, n)| (*n).to_string()).collect()
}

fn is_script(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let in_scripts = parts[..parts.len().saturating_sub(1)].contains(&SCRIPT_DIR);
    let suffix = Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    in_scripts || SCRIPT_SUFFIXES.contains(&suffix.as_str())
}

/// Read every file in a bundle and report what it holds.
pub fn scan_bundle(files: &BTreeMap<String, Vec<u8>>) -> ScanReport {
    let mut report = ScanReport::default();
    let mut hosts: BTreeSet<String> = BTreeSet::new();
    for (path, content) in files {
        if looks_binary(content) {
            report.binaries.push(path.clone());
            continue;
        }
        let text = String::from_utf8_lossy(content);
        report.text_files += 1;
        let threats = scan_text(&text);
        if !threats.is_empty() {
            report.threats.insert(path.clone(), describe(&threats));
        }
        hosts.extend(URL.captures_iter(&text).map(|c| c[1].to_string()));
        hosts.extend(BARE_HOST.captures_iter(&text).map(|c| c[1].to_string()));
        if is_script(path) {
            let commands = extract_commands(&text);
            if !commands.is_empty() {
                report.scripts.insert(path.clone(), commands);
            }
        }
    }
    report.hosts = hosts.into_iter().collect();
    report
}
