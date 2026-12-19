//! A router command as the model writes it, and what it would do.
//!
//! The command text is a menu path and a verb, then parameters:
//!
//! ```text
//! /interface/print ?type=ether .proplist=name,running
//! /ip address add address=10.0.0.1/24 interface=ether1
//! /interface/monitor-traffic interface=ether1
//! ```
//!
//! `name=value` is a parameter, a bare word after the verb is a flag (`once`, `detail`),
//! `?name=value` (or `?name`, `?-name`, `?<name=5`, `?#|`) is a query word for `print`,
//! `.proplist=a,b` chooses the columns. The same can come as JSON in `params`, `query` and
//! `proplist`.

use serde_json::{Map, Value};

use crate::gate::DangerMatch;

/// Verbs that only read.
pub const READ_VERBS: &[&str] =
    &["print", "get", "getall", "monitor", "monitor-traffic", "export", "ping", "traceroute"];

/// Verbs that end a menu path. Anything not here and not a read verb counts as a change.
pub const CHANGE_VERBS: &[&str] = &[
    "add",
    "set",
    "remove",
    "enable",
    "disable",
    "move",
    "unset",
    "reset",
    "reset-counters",
    "reset-counters-all",
    "reset-configuration",
    "reboot",
    "shutdown",
    "upgrade",
    "install",
    "downgrade",
    "uninstall",
    "import",
    "run",
    "edit",
    "comment",
    "make-static",
    "check-for-updates",
    "download",
    "save",
    "load",
    "cancel",
    "release",
    "renew",
    "flush",
    "clear",
    "send",
    "fetch",
];

/// Attribute names whose values are secrets: masked in results and on approval cards.
const SECRET_PARTS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "pre-shared-key",
    "preshared-key",
    "private-key",
    "psk",
    "auth-key",
    "authentication-key",
    "key-passphrase",
];

/// Verbs whose first bare word names the item (`/interface/disable ether2` is `numbers=ether2`).
const ITEM_VERBS: &[&str] = &[
    "set",
    "remove",
    "enable",
    "disable",
    "move",
    "get",
    "comment",
    "unset",
    "reset-counters",
    "make-static",
    "run",
    "edit",
    "release",
    "renew",
];

pub const MASK: &str = "********";

/// Whether an attribute's value should be kept out of view.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_PARTS.iter().any(|p| name.contains(p))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterCommand {
    /// Menu segments before the verb (`["ip", "address"]`).
    pub menu: Vec<String>,
    pub verb: String,
    /// Parameters in order; a flag has an empty value.
    pub attrs: Vec<(String, String)>,
    /// Query words without the leading `?`.
    pub queries: Vec<String>,
    pub proplist: Vec<String>,
}

impl RouterCommand {
    /// `/ip/address/add`.
    pub fn path(&self) -> String {
        let mut segments = self.menu.clone();
        segments.push(self.verb.clone());
        format!("/{}", segments.join("/"))
    }

    /// `/ip/address` (the menu alone).
    pub fn menu_path(&self) -> String {
        format!("/{}", self.menu.join("/"))
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attrs.iter().any(|(k, _)| k == name)
    }

    /// The words of the API sentence (without the tag).
    pub fn api_words(&self) -> Vec<String> {
        let mut words = vec![self.path()];
        for (k, v) in &self.attrs {
            words.push(format!("={k}={v}"));
        }
        if !self.proplist.is_empty() {
            words.push(format!("=.proplist={}", self.proplist.join(",")));
        }
        for q in &self.queries {
            words.push(format!("?{q}"));
        }
        words
    }

    /// The command as one line for an approval card, secrets masked.
    pub fn display(&self) -> String {
        let mut out = self.path();
        for (k, v) in &self.attrs {
            out.push(' ');
            if v.is_empty() {
                out.push_str(k);
            } else if is_secret_name(k) {
                out.push_str(&format!("{k}={MASK}"));
            } else if v.chars().any(|c| c.is_whitespace() || c == '"') || v.is_empty() {
                out.push_str(&format!("{k}={v:?}"));
            } else {
                out.push_str(&format!("{k}={v}"));
            }
        }
        for q in &self.queries {
            out.push_str(&format!(" ?{q}"));
        }
        if !self.proplist.is_empty() {
            out.push_str(&format!(" .proplist={}", self.proplist.join(",")));
        }
        out
    }

    /// Fill in what keeps a read from running forever: `once` for monitors, a count for ping
    /// and traceroute.
    pub fn bound(&mut self) {
        match self.verb.as_str() {
            "monitor" | "monitor-traffic"
                if !self.has_attr("once") && !self.has_attr("duration") && !self.has_attr("count") =>
            {
                self.attrs.push(("once".into(), String::new()));
            }
            "ping" | "traceroute" if !self.has_attr("count") => {
                self.attrs.push(("count".into(), "4".into()));
            }
            _ => {}
        }
    }
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_attr_name(name: &str) -> Result<(), String> {
    if name == ".id" || name == ".proplist" {
        return Ok(());
    }
    if name.is_empty()
        || name.starts_with('.')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(format!("{name:?} is not a parameter name"));
    }
    Ok(())
}

fn valid_value(name: &str, value: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("the value of {name} contains a NUL byte"));
    }
    Ok(())
}

fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "yes" } else { "no" }.to_string()),
        Value::Array(items) => {
            let parts: Option<Vec<String>> = items.iter().map(json_text).collect();
            parts.map(|p| p.join(","))
        }
        Value::Object(_) => None,
    }
}

fn push_query(queries: &mut Vec<String>, q: &str) -> Result<(), String> {
    let q = q.trim().trim_start_matches('?');
    if q.is_empty() || q.contains('\0') {
        return Err(format!("{q:?} is not a query word"));
    }
    queries.push(q.to_string());
    Ok(())
}

fn push_attr(attrs: &mut Vec<(String, String)>, name: &str, value: String) -> Result<(), String> {
    valid_attr_name(name)?;
    valid_value(name, &value)?;
    if let Some(slot) = attrs.iter_mut().find(|(k, _)| k == name) {
        slot.1 = value;
    } else {
        attrs.push((name.to_string(), value));
    }
    Ok(())
}

fn split_proplist(text: &str) -> Vec<String> {
    text.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Read a command and its JSON extras.
pub fn parse(
    text: &str,
    params: Option<&Map<String, Value>>,
    query: Option<&Value>,
    proplist: Option<&Value>,
) -> Result<RouterCommand, String> {
    let tokens = shell_words::split(text.trim()).map_err(|e| format!("could not read the command: {e}"))?;
    let mut segments: Vec<String> = Vec::new();
    let mut rest = tokens.into_iter().peekable();
    // The path: bare words until a parameter, a query or a known verb.
    while let Some(token) = rest.peek() {
        if token.contains('=') || token.starts_with('?') {
            break;
        }
        let token = rest.next().unwrap();
        // A path written with slashes is taken whole; its last part is the verb.
        for part in token.split('/').filter(|p| !p.is_empty()) {
            if !valid_segment(part) {
                return Err(format!("{part:?} is not a menu or command name"));
            }
            segments.push(part.to_string());
        }
        let last = segments.last().map(String::as_str).unwrap_or("");
        if READ_VERBS.contains(&last) || CHANGE_VERBS.contains(&last) {
            break;
        }
    }
    let Some(verb) = segments.pop() else {
        return Err("the command has no path, e.g. /interface/print".into());
    };
    let mut cmd =
        RouterCommand { menu: segments, verb, attrs: Vec::new(), queries: Vec::new(), proplist: Vec::new() };
    let mut item_named = false;
    for token in rest {
        if token == "where" {
            return Err("`where` is a console filter; use query words such as ?type=ether instead".into());
        }
        if let Some(q) = token.strip_prefix('?') {
            push_query(&mut cmd.queries, q)?;
        } else if let Some((name, value)) = token.split_once('=') {
            if name == ".proplist" {
                cmd.proplist.extend(split_proplist(value));
            } else {
                push_attr(&mut cmd.attrs, name, value.to_string())?;
            }
        } else if !item_named && ITEM_VERBS.contains(&cmd.verb.as_str()) && !cmd.has_attr("numbers") {
            item_named = true;
            push_attr(&mut cmd.attrs, "numbers", token)?;
        } else {
            push_attr(&mut cmd.attrs, &token, String::new())?;
        }
    }
    if let Some(params) = params {
        for (name, value) in params {
            let text = json_text(value)
                .ok_or_else(|| format!("the value of {name} must be text, a number or a list"))?;
            if name == ".proplist" {
                cmd.proplist.extend(split_proplist(&text));
            } else {
                push_attr(&mut cmd.attrs, name, text)?;
            }
        }
    }
    match query {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            for q in s.split_whitespace() {
                push_query(&mut cmd.queries, q)?;
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                let Some(q) = item.as_str() else { return Err("query must be a list of words".into()) };
                push_query(&mut cmd.queries, q)?;
            }
        }
        Some(_) => return Err("query must be a list of words".into()),
    }
    match proplist {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => cmd.proplist.extend(split_proplist(s)),
        Some(Value::Array(items)) => {
            for item in items {
                let Some(p) = item.as_str() else { return Err("proplist must be a list of names".into()) };
                cmd.proplist.extend(split_proplist(p));
            }
        }
        Some(_) => return Err("proplist must be a list of names".into()),
    }
    if let Some(bad) = cmd.proplist.iter().find(|p| valid_attr_name(p).is_err()) {
        return Err(format!("{bad:?} is not a property name"));
    }
    Ok(cmd)
}

// ── classification ───────────────────────────────────────────────────────────────────────

/// What a command would do, for the approval gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// Nothing to ask about.
    pub read_only: bool,
    /// Asked every time, never remembered, never decided by the auto-mode reviewer.
    pub strict: bool,
    pub matches: Vec<DangerMatch>,
}

pub const KEY_CHANGE: &str = "mikrotik_change";
pub const KEY_CREDENTIALS: &str = "mikrotik_credentials";
pub const KEY_FIREWALL: &str = "mikrotik_firewall";
pub const KEY_SYSTEM: &str = "mikrotik_system";
pub const KEY_SCRIPTS: &str = "mikrotik_scripts";
pub const KEY_ACCESS: &str = "mikrotik_access";
pub const KEY_SENSITIVE: &str = "mikrotik_sensitive";
/// A change that takes something away (remove, unset, reset, disable): asked about even when
/// only destructive actions are (`approvals.ask: destructive`).
pub const KEY_REMOVE: &str = "mikrotik_remove";

fn starts(menu: &[String], prefix: &[&str]) -> bool {
    menu.len() >= prefix.len() && menu.iter().zip(prefix).all(|(a, b)| a == b)
}

fn danger(key: &str, description: impl Into<String>) -> DangerMatch {
    DangerMatch { key: key.to_string(), description: description.into() }
}

/// The strict classes a change falls into.
fn strict_matches(cmd: &RouterCommand) -> Vec<DangerMatch> {
    let menu = &cmd.menu;
    let verb = cmd.verb.as_str();
    let mut out = Vec::new();
    let credentials = starts(menu, &["user"])
        || (menu.is_empty() && verb == "password")
        || starts(menu, &["password"])
        || starts(menu, &["ppp", "secret"])
        || starts(menu, &["ip", "hotspot", "user"])
        || starts(menu, &["radius"])
        || starts(menu, &["snmp", "community"])
        || cmd.attrs.iter().any(|(k, _)| is_secret_name(k));
    if credentials {
        out.push(danger(KEY_CREDENTIALS, "it changes the router's users, passwords or keys"));
    }
    if starts(menu, &["ip", "firewall"])
        || starts(menu, &["ipv6", "firewall"])
        || starts(menu, &["interface", "bridge", "filter"])
        || starts(menu, &["interface", "bridge", "nat"])
    {
        out.push(danger(KEY_FIREWALL, "it changes the router's firewall"));
    }
    let system_verb = matches!(
        verb,
        "reboot" | "shutdown" | "reset-configuration" | "upgrade" | "install" | "downgrade" | "uninstall"
    );
    if system_verb
        || starts(menu, &["system", "package"])
        || starts(menu, &["system", "routerboard"])
        || starts(menu, &["system", "backup"])
        || starts(menu, &["system", "license"])
        || starts(menu, &["system", "device-mode"])
    {
        out.push(danger(KEY_SYSTEM, "it reboots, resets, upgrades or restores the router"));
    }
    if matches!(verb, "import" | "run" | "fetch")
        || starts(menu, &["system", "script"])
        || starts(menu, &["system", "scheduler"])
        || starts(menu, &["tool", "fetch"])
        || starts(menu, &["tool", "netwatch"])
        || starts(menu, &["file"])
        || starts(menu, &["container"])
    {
        out.push(danger(KEY_SCRIPTS, "it runs or stores scripts, imports or transfers files"));
    }
    if starts(menu, &["ip", "service"])
        || starts(menu, &["ip", "ssh"])
        || starts(menu, &["tool", "mac-server"])
        || starts(menu, &["certificate"])
    {
        out.push(danger(KEY_ACCESS, "it changes how the router is reached and managed"));
    }
    out
}

/// Classify a command. `reveal_secrets` asks for secret values unmasked in the result.
pub fn classify(cmd: &RouterCommand, reveal_secrets: bool) -> Classification {
    let verb = cmd.verb.as_str();
    let read_verb = READ_VERBS.contains(&verb);
    // A read that writes a file on the router is a change.
    let writes_file = cmd.has_attr("file");
    let shows_sensitive = verb == "export" && (cmd.has_attr("show-sensitive") || cmd.has_attr("verbose"));
    if read_verb && !writes_file {
        let mut matches = Vec::new();
        if reveal_secrets || shows_sensitive {
            matches.push(danger(KEY_SENSITIVE, "it shows the router's passwords and keys"));
        }
        let strict = !matches.is_empty();
        return Classification { read_only: matches.is_empty(), strict, matches };
    }
    let mut matches = strict_matches(cmd);
    let strict = !matches.is_empty();
    if reveal_secrets {
        matches.push(danger(KEY_SENSITIVE, "it shows the router's passwords and keys"));
    }
    let description = if CHANGE_VERBS.contains(&verb) || read_verb {
        "it changes the router's configuration".to_string()
    } else {
        format!("{verb:?} is not a known read-only command, so it counts as a change")
    };
    matches.insert(0, danger(KEY_CHANGE, description));
    if matches!(verb, "remove" | "unset" | "reset" | "disable") {
        matches.insert(1, danger(KEY_REMOVE, format!("it {verb}s something on the router")));
    }
    Classification { read_only: false, strict: strict || reveal_secrets, matches }
}
