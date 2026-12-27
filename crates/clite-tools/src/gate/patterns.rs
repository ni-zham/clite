//! Dangerous and forbidden commands: the pattern catalogues and the detectors that read them
//! (port of `tools/command_patterns.py`).
//!
//! `DANGEROUS_PATTERNS` need approval, and a yes can be remembered for the session or forever
//! under the pattern's key. `HARDLINE_PATTERNS` are refused in every mode, and so is a recursive
//! `rm` whose target resolves to the root, the home directory (or a directory that holds it), or
//! one of `SYSTEM_DIRECTORIES`, and any write into C-lite's own code. Both catalogues are matched
//! only at command positions, in every reading of the command and in every code payload inside
//! it (see `shell`).
//!
//! What "dangerous" means is fixed in code: a command is dangerous when it is DESTRUCTIVE, i.e.
//! it deletes or irreversibly overwrites something. Elevated privileges, installs, permission
//! changes, stopping services, killing processes or rebooting run without a question. A program
//! fed to a shell that cannot be read first (`curl ... | sh`) is asked about all the same.

use once_cell::sync::Lazy;
use regex::Regex;

use super::DangerMatch;
use super::file_safety::{Scope, path_text};
use super::shell::{
    Pattern, TooComplex, arguments_of, code_payloads, contained, dynamic_command_names, expand_variables,
    fancy, fancy_find_iter, fancy_is_match, fnmatchcase, glob_command_names, guard_parse_limits, in_set,
    lower_base, normpath, position_readings, posix_join, resolve_static_substitutions,
    runs_unreadable_program, simple_commands, strip_quotes,
};

/// `(regex, key, description)`. The key is what gets remembered when the user approves.
pub const DANGEROUS_PATTERNS: &[(&str, &str, &str)] = &[
    // files and directories
    (r"\b(?:rd|rmdir)\s+/s\b|\b(?:del|erase)\s+", "windows_delete", "delete files or directories"),
    (r"\brm\s+(-[a-zA-Z]*[rRf][a-zA-Z]*(\s+|$))+", "rm_recursive_or_force", "recursive or forced delete"),
    (r"\bunlink\s+[^\s(]", "file_delete", "delete a file"),
    (r"\bmv\b[^;&|]*\s/dev/null\b", "file_delete", "move a file into /dev/null"),
    (r"\bcp\s+(-\S+\s+)*/dev/null\s+\S", "truncate_file", "empty a file"),
    (
        r"(?:^|[;&|()]\s*)(?::|true|cat\s+/dev/null)?\s*(?<!>)>(?!>)\s*[^\s&|;]",
        "truncate_redirect",
        "empty a file with a bare redirect",
    ),
    (r"\brm\s+--(recursive|force)\b", "rm_recursive_or_force", "recursive or forced delete"),
    (r"\bfind\b.*\s-delete\b", "find_delete", "find with -delete"),
    (r"\bfind\b.*-exec\s+rm\b", "find_delete", "find executing rm"),
    (r"\b(shred|wipefs|srm)\b", "secure_erase", "erase data beyond recovery"),
    (r"\btruncate\b[^;&|]*(\s-s\s*0\b|--size[= ]0\b)", "truncate_file", "empty a file"),
    (r"\brsync\b.*\s--delete", "rsync_delete", "rsync deleting files at the destination"),
    // Overwriting (a single ">"; appending with ">>" destroys nothing).
    (r"(?<!>)>\s*/etc/", "write_etc", "overwrite a system config file"),
    (
        r"(?<!>)>\s*~?/?\S*\.(bashrc|zshrc|profile|bash_profile)\b",
        "shell_rc_overwrite",
        "overwrite a shell startup file",
    ),
    (r"\b(mv|cp)\b.*\s(~/)?\.(ssh|aws|gnupg)/", "credential_overwrite", "overwrite credentials"),
    // disks, partitions, volumes
    (r"\bmkfs(\.\w+)?\b", "mkfs", "format a filesystem"),
    (r"\bdd\b.*\bof=", "dd_write", "dd writing to a target"),
    (r"(?<!>)>\s*/dev/(sd|nvme|hd|vd|disk)", "write_block_device", "write to a block device"),
    (
        r"\bparted\b.*\b(rm|mklabel)\b|\bsgdisk\b.*\s(?-i:--?(zap-all|zap|Z|o|d))\b|\bsfdisk\s+--delete\b",
        "partition_delete",
        "delete disk partitions",
    ),
    (
        r"\b(lvremove|vgremove|pvremove)\b|\b(zfs|zpool)\s+destroy\b",
        "volume_destroy",
        "destroy storage volumes",
    ),
    // accounts and system state
    (r"\b(userdel|deluser|groupdel|delgroup)\b", "account_delete", "delete system accounts"),
    (
        r"\b(iptables|ip6tables)\s+(-[a-zA-Z]*\s+)*-(F|X)\b|\bnft\s+flush\b|\bufw\s+reset\b",
        "firewall_flush",
        "erase the firewall rules",
    ),
    (r"\bcrontab\s+-r\b", "crontab_remove", "remove the crontab"),
    // `crontab FILE` and `crontab -` replace the whole table; -l/-e/-u only read or edit it.
    (r"\bcrontab\s+(?!-[leu]\b|-r\b)(-(\s|$)|[^-\s])", "crontab_replace", "replace the whole crontab"),
    (r"\bsystemd-tmpfiles\b[^;&|]*--remove\b", "file_delete", "delete files by tmpfiles rules"),
    // Code decoded and run in one go: nobody (not this gate either) can read what it does.
    (
        r"\b(base64\s+(-\S*d\S*|--decode)|xxd\s+-r|openssl\s+(enc|base64)\b[^|]*\s-d|gunzip|zcat|rev)\b[^|]*\|\s*(sudo\s+)?((ba|z|da|k)?sh|python[\d.]*|perl|ruby|node|php)\b",
        "obfuscated_execution",
        "run code it decodes first, so what it does cannot be read",
    ),
    // git history and work
    (
        r"\bgit\s+push\b.*(--force\b|-f\b|--force-with-lease\b|--mirror\b|--prune\b|\s\+\S)",
        "git_force_push",
        "force push",
    ),
    (
        r"\bgit\s+(filter-branch|filter-repo)\b|\bgit\s+reflog\s+expire\b|\bgit\s+update-ref\s+-d\b",
        "git_history_rewrite",
        "rewrite or drop git history",
    ),
    (r"\bgit\s+push\b.*(--delete\b|-d\b|\s:\S)", "git_remote_delete", "delete a remote branch or tag"),
    (r"\bgit\s+reset\s+--hard\b", "git_reset_hard", "discard uncommitted work"),
    (r"\bgit\s+clean\s+-[a-zA-Z]*[fd]", "git_clean", "delete untracked files"),
    (r"\bgit\s+(checkout|restore)\s+(--\s+)?\.(\s|$)", "git_discard_all", "discard all local changes"),
    (
        r"\bgit\s+branch\s+(?-i:-[a-zA-Z]*D\b)|\bgit\s+branch\s+--delete\s+--force\b",
        "git_branch_delete",
        "force-delete a branch",
    ),
    (r"\bgit\s+stash\s+(drop|clear)\b", "git_stash_drop", "discard stashed work"),
    // databases
    (r"\bdrop\s+(table|database|schema)\b", "sql_drop", "SQL DROP"),
    (r#"\bdelete\s+from\s+\w+\s*(;|$|["'])"#, "sql_delete_all", "SQL DELETE without WHERE"),
    (r"\btruncate\s+table\b", "sql_truncate", "SQL TRUNCATE"),
    (r"\bflush(all|db)\b|\.dropDatabase\s*\(", "datastore_wipe", "wipe a database"),
    // containers, clusters, infrastructure, cloud
    (
        r"\b(docker|podman)\s+(system\s+prune|volume\s+(rm|prune)|rm\s+-f|rmi\s+-f|image\s+prune|container\s+prune)",
        "container_destroy",
        "destroy containers, images or volumes",
    ),
    (
        r"\b(docker[\s-]compose|podman-compose)\b[^;&|]*\bdown\b[^;&|]*\s(-v|--volumes|--rmi)\b",
        "container_destroy",
        "remove compose volumes or images",
    ),
    (r"\bkubectl\s+delete\b|\bhelm\s+(uninstall|delete)\b", "kubectl_delete", "delete cluster resources"),
    (r"\bterraform\s+(destroy\b|apply\b.*\s-destroy\b)", "terraform_destroy", "destroy infrastructure"),
    (
        r"\baws\s+s3\s+(rm\b.*--recursive|rb\b)|\bgsutil\s+(-m\s+)?rm\s+-r|\bgcloud\b.*\bdelete\b|\baz\b.*\bdelete\b|\bgh\s+repo\s+delete\b",
        "cloud_delete",
        "delete cloud resources, buckets or repositories",
    ),
    // Deletes spelled directly in code, which is what `execute_code` runs.
    (
        r"\brmtree\s*\(|\bos\.(remove|unlink|rmdir|removedirs)\s*\(|\bshutil\.rmtree\s*\(",
        "script_delete",
        "script that deletes files",
    ),
    (
        r#"\b(unlinkSync|rmSync|rmdirSync|deleteSync)\s*\(|\bFile\.(delete|unlink)\s*\(|\bunlink\s*["']"#,
        "script_delete",
        "script that deletes files",
    ),
    (r"\b(os|shutil)\.(unlink|rmdir|remove|rmtree)\s*\(", "script_delete", "script that deletes files"),
    (
        r#"\bsubprocess\.\w+\s*\(\s*[\[\(]?\s*["']rm["']\s*,\s*["']-"#,
        "script_delete",
        "script that deletes files",
    ),
];

/// Refused in every mode, by any answer: destruction no task needs, and the fork bomb.
pub const HARDLINE_PATTERNS: &[(&str, &str)] = &[
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rR][a-zA-Z]*\s+(-[a-zA-Z]+\s+)*(--no-preserve-root\s+)?/(\s|$|\*)",
        "delete the root filesystem",
    ),
    (r"\brm\s+.*--no-preserve-root", "delete the root filesystem"),
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rR][a-zA-Z]*\s+(-[a-zA-Z]+\s+)*(~|\$HOME)/?(\s|$)",
        "delete the home directory",
    ),
    (r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:", "fork bomb"),
    (r"\bmkfs(\.\w+)?\s+(-\S+\s+)*/dev/(sd|nvme|hd|vd)", "format a disk"),
    (r"\bdd\b.*\bof=/dev/(sd|nvme|hd|vd|disk)", "overwrite a disk"),
    (r"(?<!>)>\s*/dev/(sd|nvme|hd|vd)[a-z0-9]*", "overwrite a disk"),
    (r"(?:^|[;&|()`]\s*)(?:sudo\s+)?(\w*/)?mkfs(\.\w+)?\b", "format a disk"),
];

static COMPILED_DANGEROUS: Lazy<Vec<(Pattern, &'static str, &'static str)>> =
    Lazy::new(|| DANGEROUS_PATTERNS.iter().map(|(p, k, d)| (fancy(&format!("(?is){p}")), *k, *d)).collect());
static COMPILED_HARDLINE: Lazy<Vec<(Pattern, &'static str)>> =
    Lazy::new(|| HARDLINE_PATTERNS.iter().map(|(p, d)| (fancy(&format!("(?is){p}")), *d)).collect());

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad regex {pattern:?}: {e}"))
}

// ── deletes with no way back ─────────────────────────────────────────────────────────────

/// Besides the root and the home directory (and whatever holds the home directory).
pub const SYSTEM_DIRECTORIES: &[&str] = &[
    "/home", "/root", "/etc", "/usr", "/var", "/bin", "/sbin", "/boot", "/lib", "/lib64", "/Users",
    "/System", "/Library",
];

static DRIVE: Lazy<Regex> = Lazy::new(|| re(r"^[A-Za-z]:/"));
static GLOB_CHARACTERS: Lazy<Regex> = Lazy::new(|| re(r"[*?\[]"));

/// `word` as a normalised absolute path, read from the directory `where_`; `None` when only a
/// running shell could tell.
pub fn absolute_path(word: &str, where_: Option<&str>, home: Option<&str>) -> Option<String> {
    let mut word = word.replace('\\', "/");
    if DRIVE.is_match(&word) {
        word = format!("/{}", word.to_lowercase());
    }
    let bounded = |w: &str, prefix: &str| {
        w.starts_with(prefix) && (w.len() == prefix.len() || w[prefix.len()..].starts_with('/'))
    };
    if let Some(home) = home {
        for prefix in ["~", "$HOME"] {
            if bounded(&word, prefix) {
                word = format!("{home}{}", &word[prefix.len()..]);
                break;
            }
        }
    }
    if let Some(w) = where_
        && bounded(&word, "$PWD")
    {
        word = format!("{w}{}", &word[4..]);
    }
    if word.contains('$') || word.contains('`') || word.starts_with('~') {
        return None;
    }
    if !word.starts_with('/') {
        word = posix_join(where_?, &word);
    }
    Some(normpath(&format!("/{}", word.trim_start_matches('/'))))
}

fn victim(path: &str, home: Option<&str>) -> Option<&'static str> {
    if path == "/" {
        return Some("delete the root filesystem");
    }
    if let Some(home) = home {
        if path == home {
            return Some("delete the home directory");
        }
        if home.starts_with(&format!("{path}/")) {
            return Some("delete the directory that holds the home directory");
        }
    }
    if SYSTEM_DIRECTORIES.contains(&path) {
        return Some("delete a system directory");
    }
    None
}

/// What a target with a glob in it (`/us?`, `/???`, `/h*`) can expand to among the places no
/// delete may reach. A glob never crosses a `/`, so it is matched one path step at a time.
fn glob_victim(pattern: &str, home: Option<&str>) -> Option<&'static str> {
    if !GLOB_CHARACTERS.is_match(pattern) {
        return None;
    }
    let steps: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut candidates: Vec<String> = SYSTEM_DIRECTORIES.iter().map(|s| s.to_string()).collect();
    if let Some(home) = home {
        let parts: Vec<&str> = home.trim_matches('/').split('/').collect();
        for length in 1..=parts.len() {
            candidates.push(format!("/{}", parts[..length].join("/")));
        }
    }
    candidates.sort();
    candidates.dedup();
    for candidate in &candidates {
        let names: Vec<&str> = candidate.split('/').filter(|s| !s.is_empty()).collect();
        if names.len() == steps.len()
            && names.iter().zip(&steps).all(|(n, s)| fnmatchcase(&n.to_lowercase(), &s.to_lowercase()))
        {
            return victim(candidate, home);
        }
    }
    None
}

/// `dir/*` and `dir/.*` empty `dir`: the target without that trailing glob.
fn strip_trailing_glob(target: &str) -> String {
    let start = target.rfind('/').map(|i| i + 1).unwrap_or(0);
    let tail = &target[start..];
    let body = tail.strip_prefix('.').unwrap_or(tail);
    if !body.is_empty() && body.chars().all(|c| c == '*') {
        target[..start].to_string()
    } else {
        target.to_string()
    }
}

fn target_victim(
    target: &str,
    where_: Option<&str>,
    trailing_glob: bool,
    home: Option<&str>,
) -> Option<&'static str> {
    let word = if trailing_glob {
        let stripped = strip_trailing_glob(target);
        if stripped.is_empty() { ".".to_string() } else { stripped }
    } else {
        target.to_string()
    };
    let path = absolute_path(&word, where_, home)?;
    victim(&path, home).or_else(|| glob_victim(&path, home))
}

const FIND_EXEC: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];
const FIND_FILTERS: &[&str] =
    &["-name", "-iname", "-path", "-ipath", "-wholename", "-iwholename", "-regex", "-iregex"];
const DELETERS: &[&str] = &["rm", "unlink", "rmdir", "shred", "srm"];

/// What a `find` that deletes everything under its starting points would destroy.
fn find_delete_victim(
    arguments: &[String],
    where_: Option<&str>,
    home: Option<&str>,
) -> Option<&'static str> {
    let deletes = arguments.iter().any(|w| w == "-delete")
        || arguments.windows(2).any(|p| in_set(&p[0], FIND_EXEC) && in_set(&lower_base(&p[1]), DELETERS));
    if !deletes || arguments.iter().any(|w| in_set(w, FIND_FILTERS)) {
        return None;
    }
    let mut starts: Vec<&str> = Vec::new();
    for word in arguments {
        if word.starts_with('-') || matches!(word.as_str(), "(" | "!" | "\\(") {
            break;
        }
        starts.push(word);
    }
    if starts.is_empty() {
        starts.push(".");
    }
    starts.iter().find_map(|s| target_victim(s, where_, false, home))
}

/// The arguments of `rm` in `words`, also when its name is a glob (`/bin/r? -rf`).
fn rm_arguments(words: &[String]) -> Option<Vec<String>> {
    let arguments = arguments_of(words, &["rm"]);
    if arguments.is_none() && GLOB_CHARACTERS.is_match(&words[0]) && fnmatchcase("rm", &lower_base(&words[0]))
    {
        return Some(words[1..].to_vec());
    }
    arguments
}

/// A `cd`/`pushd`: where the next commands run.
fn follow_cd(words: &[String], where_: Option<String>, home: Option<&str>) -> Option<String> {
    let target = words.get(1).map(String::as_str).unwrap_or("~");
    if target.starts_with('-') { None } else { absolute_path(target, where_.as_deref(), home) }
}

/// What a recursive `rm` (or a `find` that deletes) in `text` would destroy beyond recovery.
pub fn recursive_delete_victim(text: &str, cwd: &str, home: Option<&str>) -> Option<&'static str> {
    let mut where_: Option<String> = (!cwd.is_empty()).then(|| path_text(cwd));
    for words in simple_commands(text, false) {
        if words[0] == "cd" || words[0] == "pushd" {
            where_ = follow_cd(&words, where_, home);
            continue;
        }
        if let Some(found) = arguments_of(&words, &["find"]) {
            if let Some(v) = find_delete_victim(&found, where_.as_deref(), home) {
                return Some(v);
            }
            continue;
        }
        let Some(arguments) = rm_arguments(&words) else { continue };
        let options_end = arguments.iter().position(|w| w == "--").unwrap_or(arguments.len());
        let flags: Vec<&String> = arguments[..options_end].iter().filter(|w| w.starts_with('-')).collect();
        let mut targets: Vec<&String> =
            arguments[..options_end].iter().filter(|w| !w.starts_with('-')).collect();
        if options_end < arguments.len() {
            targets.extend(arguments[options_end + 1..].iter());
        }
        if flags.iter().any(|f| *f == "--no-preserve-root") {
            return Some("delete the root filesystem");
        }
        let recursive = flags
            .iter()
            .any(|f| *f == "--recursive" || (!f.starts_with("--") && f.to_lowercase().contains('r')));
        if !recursive {
            continue;
        }
        for target in targets {
            if let Some(v) = target_victim(target, where_.as_deref(), true, home) {
                return Some(v);
            }
        }
    }
    None
}

// ── C-lite's own code ────────────────────────────────────────────────────────────────────

pub const CORE_WRITE: &str = "change C-lite's own code from the shell (in auto mode, edit its source with the file tools instead, so self-heal can put back an edit that breaks the build)";
const WRITERS: &[&str] = &[
    "rm", "rmdir", "unlink", "mv", "cp", "ln", "install", "touch", "truncate", "tee", "dd", "chmod", "chown",
    "chgrp", "shred", "mkdir", "rsync", "patch", "sed", "perl",
];
const IN_PLACE: &[&str] = &["sed", "perl"];
const COPIERS: &[&str] = &["cp", "rsync", "install", "ln"];
const GIT_WRITES: &[&str] = &[
    "add",
    "am",
    "apply",
    "checkout",
    "cherry-pick",
    "clean",
    "commit",
    "merge",
    "mv",
    "pull",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
    "init",
    "clone",
];
static REDIRECT: Lazy<Regex> = Lazy::new(|| re(r"^\d*>>?\|?(.*)$"));
static CODE_WRITE: Lazy<Regex> = Lazy::new(|| {
    re(
        r#"open\s*\([^)]*["'][wax]\+?b?["']|\.write_(text|bytes)\s*\(|\b(shutil\.(copy\w*|move)|os\.(replace|rename))\s*\(|writeFileSync|appendFileSync"#,
    )
});
static GUARD_API: Lazy<Regex> = Lazy::new(|| {
    re(
        r"\bclite\.(?:core\.integrity|cron\.guard|cron\.channels)\b|\bseal_integrity\b|\b(?:seal|write_manifest)\s*\(|\bget_guard\s*\(\s*\)\s*\.\s*(?:release|engage)\b",
    )
});
static ARCHIVE_DESTINATION: Lazy<Regex> = Lazy::new(|| re(r"(?:^|\s)(?:-C|--directory(?:=|\s)|-d)\s*(\S+)"));
static GIT_ENVIRONMENT: Lazy<Regex> = Lazy::new(|| re(r"(?:^|[\s;&|(])GIT_(?:DIR|WORK_TREE)=(\S+)"));
static ABSOLUTE_WORD: Lazy<Regex> = Lazy::new(|| re(r#"(?:^|[\s'"=(,\[{:])(/[^\s'"`;&|<>(),\]}]+)"#));
static PIP: Lazy<Regex> = Lazy::new(|| re(r"^pip[\d.]*$"));

/// Whether `text` writes into C-lite's own code or its guard files.
pub fn core_write(text: &str, cwd: &str, scope: &Scope) -> Option<&'static str> {
    let home = scope.user_home.as_deref();
    if code_writes_core(text, scope) || (GUARD_API.is_match(text) && text.to_lowercase().contains("clite")) {
        return Some(CORE_WRITE);
    }
    let mut where_: Option<String> = (!cwd.is_empty()).then(|| path_text(cwd));
    let git_repositories: Vec<Option<String>> =
        GIT_ENVIRONMENT.captures_iter(text).map(|c| absolute_path(&c[1], where_.as_deref(), home)).collect();
    for words in simple_commands(text, false) {
        if words[0] == "cd" || words[0] == "pushd" {
            where_ = follow_cd(&words, where_, home);
            continue;
        }
        let w = where_.as_deref();
        for (index, word) in words.iter().enumerate() {
            if index == 0 {
                continue;
            }
            if let Some(caps) = REDIRECT.captures(word) {
                let inline = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let target = if inline.is_empty() {
                    words.get(index + 1).map(String::as_str).unwrap_or("")
                } else {
                    inline
                };
                if !target.is_empty()
                    && !target.starts_with('&')
                    && scope.in_core(absolute_path(target, w, home).as_deref())
                {
                    return Some(CORE_WRITE);
                }
            }
        }
        if git_writes_core(&words, w, &git_repositories, scope) || installs_into_core(&words, w, scope) {
            return Some(CORE_WRITE);
        }
        let head = lower_base(&words[0]);
        if matches!(head.as_str(), "tar" | "unzip" | "bsdtar" | "7z") {
            let rest = format!(" {}", words[1..].join(" "));
            let destination = match ARCHIVE_DESTINATION.captures(&rest) {
                Some(c) => absolute_path(&c[1], w, home),
                None => where_.clone(),
            };
            let extracting = head != "tar"
                || words.get(1).is_some_and(|x| x.contains('x'))
                || words.iter().any(|x| x == "--extract" || x == "-x");
            if extracting && scope.in_core(destination.as_deref()) {
                return Some(CORE_WRITE);
            }
        }
        if scope.in_core(absolute_path(&words[0], w, home).as_deref())
            && words[1..].iter().any(|x| x == "install" || x == "uninstall")
        {
            return Some(CORE_WRITE);
        }
        let Some(arguments) = arguments_of(&words, WRITERS) else { continue };
        let Some(name) = words.iter().map(|x| lower_base(x)).find(|b| in_set(b, WRITERS)) else { continue };
        if in_set(&name, IN_PLACE) && !arguments.iter().any(|x| x.starts_with("-i") || x == "--in-place") {
            continue;
        }
        if written_paths(&name, &arguments)
            .iter()
            .any(|p| scope.in_core(absolute_path(p, w, home).as_deref()))
        {
            return Some(CORE_WRITE);
        }
    }
    None
}

/// The paths `name` changes: a copy changes only its destination, `dd` only `of=`.
fn written_paths(name: &str, arguments: &[String]) -> Vec<String> {
    if name == "dd" {
        return arguments.iter().filter_map(|w| w.strip_prefix("of=").map(str::to_string)).collect();
    }
    let paths: Vec<String> =
        arguments.iter().filter(|w| !w.starts_with('-') && !REDIRECT.is_match(w)).cloned().collect();
    if name == "ln" {
        return paths;
    }
    if in_set(name, COPIERS) {
        for (index, word) in arguments.iter().enumerate().take(arguments.len().saturating_sub(1)) {
            if word == "-t" || word == "--target-directory" {
                return vec![arguments[index + 1].clone()];
            }
            if let Some(v) = word.strip_prefix("--target-directory=") {
                return vec![v.to_string()];
            }
        }
        return paths.last().cloned().into_iter().collect();
    }
    paths
}

/// Code that names a path inside C-lite's code (or its guard files) and writes anything.
fn code_writes_core(text: &str, scope: &Scope) -> bool {
    if !CODE_WRITE.is_match(text) {
        return false;
    }
    if scope.core_texts().iter().any(|root| text.contains(root.as_str())) {
        return true;
    }
    // A checkout found on disk names no root up front: look at every absolute path in the text.
    scope.detect_checkouts && ABSOLUTE_WORD.captures_iter(text).any(|c| scope.in_core(Some(&normpath(&c[1]))))
}

fn git_writes_core(words: &[String], where_: Option<&str>, named: &[Option<String>], scope: &Scope) -> bool {
    let Some(arguments) = arguments_of(words, &["git"]) else { return false };
    let home = scope.user_home.as_deref();
    let mut repo: Option<String> = where_.map(str::to_string);
    let mut places: Vec<Option<String>> = named.to_vec();
    let mut rest: std::collections::VecDeque<String> = arguments.into_iter().collect();
    while rest.front().is_some_and(|w| w.starts_with('-')) {
        let option = rest.pop_front().unwrap_or_default();
        if option == "-C" && !rest.is_empty() {
            let v = rest.pop_front().unwrap_or_default();
            repo = absolute_path(&v, repo.as_deref(), home);
        } else if (option == "--git-dir" || option == "--work-tree") && !rest.is_empty() {
            let v = rest.pop_front().unwrap_or_default();
            places.push(absolute_path(&v, repo.as_deref(), home));
        } else if let Some(v) =
            option.strip_prefix("--git-dir=").or_else(|| option.strip_prefix("--work-tree="))
        {
            places.push(absolute_path(v, repo.as_deref(), home));
        }
    }
    let Some(sub) = rest.front() else { return false };
    in_set(sub, GIT_WRITES)
        && std::iter::once(&repo).chain(places.iter()).any(|p| scope.in_core(p.as_deref()))
}

const PIP_PLACE_OPTIONS: &[&str] = &["--target", "-t", "--prefix", "--root", "--src", "--home"];

fn installs_into_core(words: &[String], where_: Option<&str>, scope: &Scope) -> bool {
    if !words.iter().any(|w| PIP.is_match(&lower_base(w))) {
        return false;
    }
    let home = scope.user_home.as_deref();
    for (index, word) in words.iter().enumerate() {
        for option in PIP_PLACE_OPTIONS {
            let value = if word == option && index + 1 < words.len() {
                words[index + 1].clone()
            } else if word.starts_with(&format!("{option}="))
                || (option.len() == 2 && word.starts_with(option) && word != option)
            {
                word[option.len()..].trim_start_matches('=').to_string()
            } else {
                continue;
            };
            if scope.in_core(absolute_path(&value, where_, home).as_deref()) {
                return true;
            }
        }
    }
    false
}

// ── the detectors ────────────────────────────────────────────────────────────────────────

/// The patterns found so far, in order; a later description never overwrites one.
#[derive(Default)]
struct Collected(Vec<DangerMatch>);

impl Collected {
    fn has(&self, key: &str) -> bool {
        self.0.iter().any(|m| m.key == key)
    }
    fn add(&mut self, key: &str, description: &str) {
        if !self.has(key) {
            self.0.push(DangerMatch { key: key.into(), description: description.into() });
        }
    }
    fn extend(&mut self, other: Vec<DangerMatch>) {
        for m in other {
            if !self.has(&m.key) {
                self.0.push(m);
            }
        }
    }
}

/// The soft patterns `command` matches, read at its command positions.
pub fn detect_dangerous_command(command: &str) -> Vec<DangerMatch> {
    match detect_dangerous(command, 0) {
        Ok(found) => found,
        Err(_) => vec![DangerMatch {
            key: "parse_limit".into(),
            description: "command too large or too deeply nested to inspect".into(),
        }],
    }
}

static WRITES_A_FILE: Lazy<Pattern> = Lazy::new(|| fancy(r"(?<![<>&\d])>>?\s*[^\s&|;>]"));
static RUNS_A_FILE: Lazy<Regex> = Lazy::new(|| {
    re(
        r"(?:^|[;&|(]\s*)(?:(?:ba|z|da|k)?sh|python[\d.]*|perl|ruby|node|php|source|\.)\s+[^\s-]|(?:^|[;&|(]\s*)\./\S|chmod\s+\+x",
    )
});
static QUOTED: Lazy<Regex> = Lazy::new(|| re(r#"'([^']*)'|"((?:[^"\\]|\\.)*)""#));

fn detect_dangerous(command: &str, depth: usize) -> Result<Vec<DangerMatch>, TooComplex> {
    guard_parse_limits(command, depth)?;
    let mut collected = Collected::default();
    let command = resolve_static_substitutions(command);
    if dynamic_command_names(&command) || glob_command_names(&command) {
        collected.add("dynamic_command", "run a command whose name is only known when it runs");
    }
    if runs_unreadable_program(&command) {
        collected.add(
            "unreadable_program",
            "feed a shell or interpreter a program that cannot be read before it runs (a download or a file piped into it, or a command substitution run as code)",
        );
    }
    if fancy_is_match(&WRITES_A_FILE, &command) && RUNS_A_FILE.is_match(&command) {
        // A script written and run on the same line: what the quotes hold is code, not data.
        for caps in QUOTED.captures_iter(&command) {
            let inner = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or("");
            collected.extend(detect_dangerous(inner, depth + 1)?);
        }
    }
    for (text, data_spans, values) in position_readings(&command) {
        let text = expand_variables(&text, &values);
        for (pattern, key, description) in COMPILED_DANGEROUS.iter() {
            if collected.has(key) {
                continue;
            }
            if fancy_find_iter(pattern, &text).into_iter().any(|span| !contained(span, &text, &data_spans)) {
                collected.add(key, description);
            }
        }
    }
    for payload in code_payloads(&command) {
        collected.extend(detect_dangerous(&payload, depth + 1)?);
    }
    Ok(collected.0)
}

/// Why `command` is refused in every mode, or `None`. `cwd` is the directory it would run in,
/// when known: a relative `rm -rf *` is only catastrophic in some places.
pub fn detect_hardline(command: &str, cwd: &str, scope: &Scope) -> Option<String> {
    match hardline(command, cwd, 0, scope) {
        Ok(found) => found.map(str::to_string),
        Err(TooComplex(reason)) => Some(reason),
    }
}

fn hardline(
    command: &str,
    cwd: &str,
    depth: usize,
    scope: &Scope,
) -> Result<Option<&'static str>, TooComplex> {
    guard_parse_limits(command, depth)?;
    let resolved = resolve_static_substitutions(command);
    if resolved != command {
        // `sh -c "$(printf 'rm -rf ~')"` runs what the substitution prints.
        if let Some(reason) = hardline(&resolved, cwd, depth + 1, scope)? {
            return Ok(Some(reason));
        }
    }
    let home = scope.user_home.as_deref();
    for (text, data_spans, values) in position_readings(command) {
        let text = expand_variables(&text, &values);
        for (pattern, description) in COMPILED_HARDLINE.iter() {
            if fancy_find_iter(pattern, &text).into_iter().any(|span| !contained(span, &text, &data_spans)) {
                return Ok(Some(description));
            }
        }
        // Read the target both ways: as the shell resolves escapes, and with Windows
        // separators, where a backslash is a path separator. Quotes go.
        for candidate in [text.clone(), strip_quotes(&text.replace('\\', "/"))] {
            if let Some(v) =
                recursive_delete_victim(&candidate, cwd, home).or_else(|| core_write(&candidate, cwd, scope))
            {
                return Ok(Some(v));
            }
        }
    }
    for payload in code_payloads(command) {
        if let Some(reason) = hardline(&payload, cwd, depth + 1, scope)? {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}
