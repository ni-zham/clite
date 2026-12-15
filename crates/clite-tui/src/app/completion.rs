//! Slash command catalog and completion.

/// One slash command, from the runtime's catalog or the TUI's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandEntry {
    pub name: String,
    pub aliases: Vec<String>,
    pub args_hint: String,
    pub help: String,
    /// May run while a turn is running.
    pub busy_allowed: bool,
    /// Answered by the TUI itself.
    pub client: bool,
}

impl CommandEntry {
    pub fn new(name: &str, args_hint: &str, help: &str, busy_allowed: bool) -> Self {
        CommandEntry {
            name: name.into(),
            aliases: Vec::new(),
            args_hint: args_hint.into(),
            help: help.into(),
            busy_allowed,
            client: false,
        }
    }
    pub fn aliases(mut self, aliases: &[&str]) -> Self {
        self.aliases = aliases.iter().map(|a| a.to_string()).collect();
        self
    }
    fn client(mut self) -> Self {
        self.client = true;
        self
    }
    pub fn matches(&self, word: &str) -> bool {
        self.name.eq_ignore_ascii_case(word) || self.aliases.iter().any(|a| a.eq_ignore_ascii_case(word))
    }
}

/// The commands the TUI answers itself (or opens a view for), added to the runtime's catalog
/// when the runtime does not list them.
pub fn client_commands() -> Vec<CommandEntry> {
    vec![
        CommandEntry::new("help", "", "List commands and keys", true).aliases(&["?"]).client(),
        CommandEntry::new("model", "[provider:model]", "Choose a model from a list, or switch to one", false)
            .client(),
        CommandEntry::new("sessions", "", "Choose a session to resume", true).client(),
        CommandEntry::new("resume", "[id | title]", "Resume a session (a list without an argument)", false)
            .client(),
        CommandEntry::new("tasks", "", "Show this session's todo list", true).client(),
        CommandEntry::new("usage", "", "Show token usage for this session", true).client(),
        CommandEntry::new("copy", "", "Copy the last answer to the clipboard", true).client(),
        CommandEntry::new("stop", "", "Interrupt the running turn", true).client(),
        CommandEntry::new("mouse", "", "Toggle mouse capture (wheel scrolling vs. text selection)", true)
            .client(),
        CommandEntry::new("clear", "", "Clear the screen (the session keeps its history)", true).client(),
        CommandEntry::new("quit", "", "Exit", true).aliases(&["exit", "q"]).client(),
    ]
}

/// The runtime's catalog with the TUI's own commands it lacks appended. A runtime entry keeps
/// its text but is marked client-handled when the TUI answers it itself.
pub fn merge_catalog(runtime: Vec<CommandEntry>) -> Vec<CommandEntry> {
    let mut out = runtime;
    for c in client_commands() {
        if let Some(existing) = out.iter_mut().find(|e| e.name == c.name) {
            existing.client = true;
            if existing.help.is_empty() {
                existing.help = c.help;
            }
            continue;
        }
        let aliases: Vec<String> =
            c.aliases.iter().filter(|a| !out.iter().any(|e| e.matches(a))).cloned().collect();
        out.push(CommandEntry { aliases, ..c });
    }
    out
}

/// The command a line names (`/model gpt` -> ("model", "gpt")), or None for a prompt.
pub fn parse_command(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    let rest = t.strip_prefix('/')?;
    let (word, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    if word.is_empty() || word.contains('/') {
        // "/usr/bin/x" is a path, not a command.
        return None;
    }
    Some((word.to_ascii_lowercase(), args.to_string()))
}

/// Candidates for what is typed: only while the draft is a bare `/word` (no space yet).
/// Name prefix matches first, then alias prefix, then names containing the word.
pub fn candidates(catalog: &[CommandEntry], input: &str) -> Vec<usize> {
    let Some(word) = input.strip_prefix('/') else { return Vec::new() };
    if word.chars().any(char::is_whitespace) || input.contains('\n') {
        return Vec::new();
    }
    let word = word.to_ascii_lowercase();
    let mut by_name: Vec<usize> = Vec::new();
    let mut by_alias: Vec<usize> = Vec::new();
    let mut by_infix: Vec<usize> = Vec::new();
    for (i, c) in catalog.iter().enumerate() {
        let name = c.name.to_ascii_lowercase();
        if name.starts_with(&word) {
            by_name.push(i);
        } else if c.aliases.iter().any(|a| a.to_ascii_lowercase().starts_with(&word)) {
            by_alias.push(i);
        } else if !word.is_empty() && name.contains(&word) {
            by_infix.push(i);
        }
    }
    let key = |i: &usize| catalog[*i].name.clone();
    by_name.sort_by_key(key);
    by_alias.sort_by_key(key);
    by_infix.sort_by_key(key);
    by_name.into_iter().chain(by_alias).chain(by_infix).collect()
}

/// What completing to a command puts in the draft.
pub fn completion_text(entry: &CommandEntry) -> String {
    format!("/{} ", entry.name)
}

/// The longest common prefix of the candidates' names.
pub fn common_prefix(catalog: &[CommandEntry], cands: &[usize]) -> String {
    let mut iter = cands.iter().map(|i| catalog[*i].name.as_str());
    let Some(first) = iter.next() else { return String::new() };
    let mut prefix = first.to_string();
    for name in iter {
        while !name.starts_with(&prefix) {
            prefix.pop();
        }
    }
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CommandEntry> {
        merge_catalog(vec![
            CommandEntry::new("model", "[name]", "Show or switch the model", false),
            CommandEntry::new("new", "", "Start a fresh session", false).aliases(&["reset"]),
            CommandEntry::new("retry", "", "Send your last message again", false),
            CommandEntry::new("undo", "", "Remove the last exchange", false),
            CommandEntry::new("status", "", "Show status", true),
        ])
    }

    fn names(c: &[CommandEntry], idx: &[usize]) -> Vec<String> {
        idx.iter().map(|i| c[*i].name.clone()).collect()
    }

    #[test]
    fn prefix_then_alias_then_infix() {
        let c = catalog();
        assert_eq!(names(&c, &candidates(&c, "/re")), vec!["resume", "retry", "new"]);
        assert_eq!(names(&c, &candidates(&c, "/mo")), vec!["model", "mouse"]);
        assert_eq!(names(&c, &candidates(&c, "/do")), vec!["undo"]);
    }

    #[test]
    fn a_space_closes_the_menu() {
        let c = catalog();
        assert!(candidates(&c, "/model gpt").is_empty());
        assert!(candidates(&c, "hello").is_empty());
        assert!(!candidates(&c, "/").is_empty());
    }

    #[test]
    fn client_commands_are_merged_once() {
        let c = catalog();
        assert_eq!(c.iter().filter(|e| e.name == "model").count(), 1);
        assert!(c.iter().find(|e| e.name == "model").unwrap().client);
        assert!(c.iter().any(|e| e.name == "help" && e.aliases == vec!["?".to_string()]));
    }

    #[test]
    fn parsing_commands() {
        assert_eq!(parse_command("/Model  gpt-4o "), Some(("model".into(), "gpt-4o".into())));
        assert_eq!(parse_command("/usr/bin/env"), None);
        assert_eq!(parse_command("hello"), None);
        assert_eq!(parse_command("/"), None);
    }

    #[test]
    fn common_prefixes() {
        let c = catalog();
        let cands = candidates(&c, "/se");
        assert_eq!(names(&c, &cands), vec!["sessions", "mouse"]);
        let cands = candidates(&c, "/st");
        assert_eq!(names(&c, &cands), vec!["status", "stop"]);
        assert_eq!(common_prefix(&c, &cands), "st");
    }
}
