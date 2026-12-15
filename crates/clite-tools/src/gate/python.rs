//! Reading an `execute_code` program as Python, for the gate (port of
//! `tools/python_reading.py`).
//!
//! The gate reads every program as the command text it is, which catches the plain spellings
//! (`shutil.rmtree(`, `os.system('rm -rf ...')`). Python renames freely, so the same calls also
//! come as `from shutil import rmtree as r; r(...)`, `import subprocess as s`,
//! `getattr(os, 'remove')` or a method on an object (`Path('x').unlink()`). This module parses
//! the program (a small Python tokenizer and expression parser, enough for the statements and
//! expressions programs are written in) and resolves those names through its imports and
//! assignments, so that:
//!
//! - a call that deletes files is the `script_delete` it is, whatever name reaches it;
//! - a command a call hands to a shell is handed back, to be read by the shell detectors;
//! - a command, program or attribute only known when it runs, and a program that does not
//!   parse, is a `dynamic_command`;
//! - code that locates C-lite's own package and writes is a write into C-lite's code;
//! - code that names an agent home and writes, or completes a `/proc/<pid>/` path at run time,
//!   reaches for the agent's settings.
//!
//! This is a reading, not a sandbox.

use std::collections::{HashMap, HashSet};

use super::DangerMatch;
use super::file_safety::Scope;
use super::self_access::self_access_match;

fn delete_match() -> DangerMatch {
    DangerMatch { key: "script_delete".into(), description: "script that deletes files".into() }
}
fn dynamic_match() -> DangerMatch {
    DangerMatch {
        key: "dynamic_command".into(),
        description: "run a command, program or call that is only known when it runs".into(),
    }
}
fn unreadable_match() -> DangerMatch {
    DangerMatch {
        key: "dynamic_command".into(),
        description: "a program that does not parse, so what it does cannot be read".into(),
    }
}

const DELETE_CALLS: &[&str] = &[
    "os.remove",
    "os.unlink",
    "os.rmdir",
    "os.removedirs",
    "os.truncate",
    "shutil.rmtree",
    "posix.remove",
    "posix.unlink",
    "posix.rmdir",
    "nt.remove",
    "nt.unlink",
    "nt.rmdir",
];
const DELETE_METHODS: &[&str] = &["unlink", "rmdir", "rmtree", "removedirs"];
const SHELL_CALLS: &[&str] = &[
    "os.system",
    "os.popen",
    "subprocess.run",
    "subprocess.call",
    "subprocess.check_call",
    "subprocess.check_output",
    "subprocess.Popen",
    "subprocess.getoutput",
    "subprocess.getstatusoutput",
    "commands.getoutput",
    "pty.spawn",
    "asyncio.create_subprocess_shell",
    "asyncio.create_subprocess_exec",
];
const PROCESS_PREFIXES: &[&str] = &["os.exec", "os.spawn", "os.posix_spawn"];
const CODE_CALLS: &[&str] = &["exec", "eval", "compile", "builtins.exec", "builtins.eval"];
const DANGEROUS_MODULES: &[&str] =
    &["os", "shutil", "subprocess", "pty", "posix", "nt", "builtins", "pathlib"];
const WRITE_CALLS: &[&str] = &[
    "os.makedirs",
    "os.mkdir",
    "os.rename",
    "os.renames",
    "os.replace",
    "os.symlink",
    "os.link",
    "os.chmod",
    "os.utime",
    "shutil.copy",
    "shutil.copy2",
    "shutil.copyfile",
    "shutil.copytree",
    "shutil.copyfileobj",
    "shutil.move",
    "shutil.unpack_archive",
];
const WRITE_METHODS: &[&str] = &[
    "write_text",
    "write_bytes",
    "touch",
    "mkdir",
    "rename",
    "symlink_to",
    "hardlink_to",
    "extractall",
    "chmod",
];
const LOCATING_ATTRIBUTES: &[&str] =
    &["__file__", "__path__", "__spec__", "origin", "submodule_search_locations"];
const LOCATING_CALLS: &[&str] = &["files", "as_file", "getfile", "getsourcefile", "getabsfile", "find_spec"];
const HOME_FUNCTIONS: &[&str] = &[
    "get_home",
    "get_default_root",
    "get_process_home",
    "get_config_path",
    "get_env_path",
    "get_skills_dir",
    "get_plugins_dir",
    "get_cron_dir",
    "get_profiles_root",
    "profile_home",
];
const APP_NAME: &str = "clite";
const VALUE: &str = "VALUE";

/// What the gate learns from a program by parsing it.
#[derive(Debug, Default, Clone)]
pub struct PythonReading {
    pub matches: Vec<DangerMatch>,
    /// Commands handed to a shell: read them as commands.
    pub commands: Vec<String>,
    pub writes_core: bool,
}

impl PythonReading {
    fn add(&mut self, m: DangerMatch) {
        if self.matches.iter().all(|f| f.key != m.key) {
            self.matches.push(m);
        }
    }
}

/// Read `code` as Python.
pub fn read_python(code: &str, depth: usize, scope: &Scope) -> PythonReading {
    let mut reading = PythonReading::default();
    let Some(program) = parse(code) else {
        reading.add(unreadable_match());
        return reading;
    };
    let names = Names::new(&program);
    let mut writes = false;
    let all = program.expressions();
    for expr in &all {
        if let Expr::Call { .. } = expr {
            writes = read_call(expr, &names, &mut reading, depth, scope) || writes;
        }
    }
    let strings: Vec<&str> =
        all.iter().filter_map(|e| if let Expr::Str(s) = e { Some(s.as_str()) } else { None }).collect();
    if writes && locates_own_package(&all, &strings, &names) {
        reading.writes_core = true;
    }
    if (writes && names_agent_home(&all, &strings, scope)) || builds_proc_path(&strings) {
        reading.add(self_access_match());
    }
    reading
}

/// Whether the program completes a `/proc/<pid>/...` path at run time.
fn builds_proc_path(strings: &[&str]) -> bool {
    strings
        .iter()
        .any(|t| t.trim_end_matches('/') == "/proc" || (t.starts_with("/proc/") && t.ends_with('/')))
}

fn locates_own_package(all: &[&Expr], strings: &[&str], names: &Names) -> bool {
    let imports_own = names.modules.iter().any(|m| m.split('.').next() == Some(APP_NAME))
        || strings.iter().any(|t| *t == APP_NAME || t.starts_with(&format!("{APP_NAME}.")));
    if !imports_own {
        return false;
    }
    all.iter().any(|e| match e {
        Expr::Attr(_, attr) => LOCATING_ATTRIBUTES.contains(&attr.as_str()),
        Expr::Call { func, .. } => {
            let q = names.qualified(func).unwrap_or_default();
            LOCATING_CALLS.contains(&q.rsplit('.').next().unwrap_or(""))
        }
        _ => false,
    })
}

fn names_agent_home(all: &[&Expr], strings: &[&str], scope: &Scope) -> bool {
    let envs: Vec<&str> = vec![clite_core::paths::HOME_ENV, clite_core::paths::LEGACY_HOME_ENV];
    for text in strings {
        for dirname in &scope.home_dirnames {
            if text == dirname
                || text.contains(&format!("/{dirname}"))
                || text.starts_with(&format!("{dirname}/"))
            {
                return true;
            }
        }
        if envs.contains(text) {
            return true;
        }
    }
    all.iter().any(|e| match e {
        Expr::Name(id) => HOME_FUNCTIONS.contains(&id.as_str()),
        Expr::Attr(_, attr) => HOME_FUNCTIONS.contains(&attr.as_str()),
        _ => false,
    })
}

fn read_call(node: &Expr, names: &Names, reading: &mut PythonReading, depth: usize, scope: &Scope) -> bool {
    let Expr::Call { func, args, keywords } = node else { return false };
    let function = names.qualified(func).unwrap_or_default();
    let method = if let Expr::Attr(_, attr) = func.as_ref() { attr.as_str() } else { "" };
    if function == "getattr" && args.len() > 1 && !args[1].is_constant() {
        let owner = names.qualified(&args[0]).unwrap_or_default();
        if DANGEROUS_MODULES.contains(&owner.split('.').next().unwrap_or("")) {
            reading.add(dynamic_match());
        }
        return false;
    }
    if DELETE_CALLS.contains(&function.as_str()) || DELETE_METHODS.contains(&method) {
        reading.add(delete_match());
        return true;
    }
    if SHELL_CALLS.contains(&function.as_str()) {
        let command = if function == "asyncio.create_subprocess_exec" {
            argument_vector(args, names)
        } else {
            let first = args
                .first()
                .or_else(|| keywords.iter().find(|(k, _)| k.as_deref() == Some("args")).map(|(_, v)| v));
            first.and_then(|f| command_text(f, names))
        };
        match command {
            Some(c) => reading.commands.push(c),
            None => reading.add(dynamic_match()),
        }
        return true;
    }
    if PROCESS_PREFIXES.iter().any(|p| function.starts_with(p)) {
        reading.add(dynamic_match());
        return true;
    }
    if CODE_CALLS.contains(&function.as_str()) {
        match args.first() {
            Some(Expr::Str(source)) if depth < 4 => {
                let inner = read_python(source, depth + 1, scope);
                for m in inner.matches {
                    reading.add(m);
                }
                reading.commands.extend(inner.commands);
                reading.writes_core |= inner.writes_core;
            }
            _ => reading.add(dynamic_match()),
        }
        return true;
    }
    WRITE_CALLS.contains(&function.as_str())
        || WRITE_METHODS.contains(&method)
        || opens_for_writing(args, keywords, &function, method)
}

/// A command written out in full: a string, or a list or tuple of strings.
fn constant_command(node: &Expr) -> Option<String> {
    match node {
        Expr::Str(s) => Some(s.clone()),
        Expr::List(items) | Expr::Tuple(items) => {
            let words: Option<Vec<&str>> =
                items.iter().map(|i| if let Expr::Str(s) = i { Some(s.as_str()) } else { None }).collect();
            words.map(|w| shlex_join(&w))
        }
        _ => None,
    }
}

fn command_text(node: &Expr, names: &Names) -> Option<String> {
    let node = match node {
        Expr::Name(id) => names.constants.get(id).unwrap_or(node),
        _ => node,
    };
    if let Some(c) = constant_command(node) {
        return Some(c);
    }
    match node {
        Expr::List(items) | Expr::Tuple(items) => argument_vector(items, names),
        _ => None,
    }
}

fn argument_vector(items: &[Expr], names: &Names) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut words: Vec<String> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Expr::Str(s) = item {
            words.push(s.clone());
        } else if names.qualified(item).as_deref() == Some("sys.executable") {
            words.push("python3".into());
        } else if index == 0 || matches!(item, Expr::Starred(_)) {
            return None;
        } else {
            words.push(VALUE.into());
        }
    }
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    Some(shlex_join(&refs))
}

fn opens_for_writing(
    args: &[Expr],
    keywords: &[(Option<String>, Expr)],
    function: &str,
    method: &str,
) -> bool {
    let position = if matches!(function, "open" | "io.open" | "builtins.open" | "os.open")
        || function.ends_with(".open")
    {
        1
    } else if method == "open" {
        0
    } else {
        return false;
    };
    let keyword =
        keywords.iter().find(|(k, _)| matches!(k.as_deref(), Some("mode") | Some("flags"))).map(|(_, v)| v);
    match args.get(position).or(keyword) {
        Some(Expr::Str(mode)) => mode.chars().any(|c| "wax+".contains(c)),
        Some(_) => true,
        None => false,
    }
}

/// `shlex.join`.
pub fn shlex_join(words: &[&str]) -> String {
    words
        .iter()
        .map(|w| {
            if w.is_empty() {
                "''".to_string()
            } else if w.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
                w.to_string()
            } else {
                format!("'{}'", w.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The program's names, resolved flow-insensitively.
struct Names {
    aliases: HashMap<String, String>,
    constants: HashMap<String, Expr>,
    modules: HashSet<String>,
}

impl Names {
    fn new(program: &Program) -> Names {
        let mut names = Names { aliases: HashMap::new(), constants: HashMap::new(), modules: HashSet::new() };
        let mut assigned: Vec<(String, usize)> = Vec::new();
        let mut values: HashMap<String, Expr> = HashMap::new();
        for stmt in &program.statements {
            match stmt {
                Stmt::Import(items) => {
                    for (name, asname) in items {
                        names.modules.insert(name.clone());
                        let first = name.split('.').next().unwrap_or(name).to_string();
                        match asname {
                            Some(a) => names.aliases.insert(a.clone(), name.clone()),
                            None => names.aliases.insert(first.clone(), first),
                        };
                    }
                }
                Stmt::ImportFrom(Some(module), items) => {
                    names.modules.insert(module.clone());
                    for (name, asname) in items {
                        if name == "*" {
                            for full in DELETE_CALLS.iter().chain(SHELL_CALLS).chain(WRITE_CALLS) {
                                if let Some((owner, short)) = full.rsplit_once('.')
                                    && owner == module
                                {
                                    names.aliases.insert(short.to_string(), full.to_string());
                                }
                            }
                        } else {
                            names.aliases.insert(
                                asname.clone().unwrap_or_else(|| name.clone()),
                                format!("{module}.{name}"),
                            );
                        }
                    }
                }
                Stmt::ImportFrom(None, _) => {}
                Stmt::Assign(targets, value) => {
                    for target in targets {
                        if let Expr::Name(id) = target {
                            match assigned.iter_mut().find(|(n, _)| n == id) {
                                Some(entry) => entry.1 += 1,
                                None => assigned.push((id.clone(), 1)),
                            }
                            values.insert(id.clone(), value.clone());
                        }
                    }
                }
                Stmt::Expr(_) => {}
            }
        }
        for (name, count) in &assigned {
            let value = &values[name];
            if *count == 1
                && !names.aliases.contains_key(name)
                && let Some(q) = names.qualified(value)
            {
                names.aliases.insert(name.clone(), q);
            }
        }
        for (name, count) in &assigned {
            let value = &values[name];
            if *count == 1 && constant_command(value).is_some() {
                names.constants.insert(name.clone(), value.clone());
            }
        }
        names
    }

    /// The dotted name `node` stands for, or `None`.
    fn qualified(&self, node: &Expr) -> Option<String> {
        match node {
            Expr::Name(id) => Some(self.aliases.get(id).cloned().unwrap_or_else(|| id.clone())),
            Expr::Attr(value, attr) => self.qualified(value).map(|o| format!("{o}.{attr}")),
            Expr::Call { func, args, .. } => {
                let function = self.qualified(func);
                if function.as_deref() == Some("getattr")
                    && args.len() > 1
                    && let Expr::Str(attr) = &args[1]
                {
                    return self.qualified(&args[0]).map(|o| format!("{o}.{attr}"));
                }
                if matches!(function.as_deref(), Some("__import__") | Some("importlib.import_module")) {
                    match args.first() {
                        Some(Expr::Str(s)) => return Some(s.clone()),
                        Some(Expr::Const(c)) => return Some(c.clone()),
                        _ => {}
                    }
                }
                None
            }
            Expr::Subscript(value, key) if self.qualified(value).as_deref() == Some("sys.modules") => {
                match key.as_ref() {
                    Expr::Str(s) => Some(s.clone()),
                    Expr::Const(c) => Some(c.clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

// ── the parse ────────────────────────────────────────────────────────────────────────────

/// A call's keyword arguments (`None` for `**mapping`).
type Keywords = Vec<(Option<String>, Expr)>;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Name(String),
    /// A `str` constant (adjacent literals joined).
    Str(String),
    /// Any other constant (number, bytes, None, ...), as its text.
    Const(String),
    /// An f-string: its literal parts (as `Str`) and its expressions.
    FStr(Vec<Expr>),
    Attr(Box<Expr>, String),
    Call {
        func: Box<Expr>,
        args: Vec<Expr>,
        keywords: Vec<(Option<String>, Expr)>,
    },
    Subscript(Box<Expr>, Box<Expr>),
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    Starred(Box<Expr>),
    /// Anything else (operators, dicts, comprehensions, lambdas ...), by its parts.
    Other(Vec<Expr>),
}

impl Expr {
    fn is_constant(&self) -> bool {
        matches!(self, Expr::Str(_) | Expr::Const(_))
    }

    fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Name(_) | Expr::Str(_) | Expr::Const(_) => vec![],
            Expr::FStr(parts) | Expr::List(parts) | Expr::Tuple(parts) | Expr::Other(parts) => {
                parts.iter().collect()
            }
            Expr::Attr(v, _) | Expr::Starred(v) => vec![v.as_ref()],
            Expr::Call { func, args, keywords } => {
                let mut out: Vec<&Expr> = vec![func.as_ref()];
                out.extend(args.iter());
                out.extend(keywords.iter().map(|(_, v)| v));
                out
            }
            Expr::Subscript(v, k) => vec![v.as_ref(), k.as_ref()],
        }
    }

    fn walk<'a>(&'a self, out: &mut Vec<&'a Expr>) {
        out.push(self);
        for child in self.children() {
            child.walk(out);
        }
    }
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Import(Vec<(String, Option<String>)>),
    ImportFrom(Option<String>, Vec<(String, Option<String>)>),
    Assign(Vec<Expr>, Expr),
    Expr(Expr),
}

#[derive(Debug, Default)]
pub struct Program {
    pub statements: Vec<Stmt>,
}

impl Program {
    /// Every expression node of the program (`ast.walk`).
    fn expressions(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        for stmt in &self.statements {
            match stmt {
                Stmt::Assign(targets, value) => {
                    for t in targets {
                        t.walk(&mut out);
                    }
                    value.walk(&mut out);
                }
                Stmt::Expr(e) => e.walk(&mut out),
                _ => {}
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Name(String),
    Num(String),
    /// A string literal: its value (`None` for bytes), whether it is an f-string, and for an
    /// f-string its parts.
    Str {
        value: Option<String>,
        fparts: Option<Vec<Expr>>,
    },
    Op(&'static str),
    Newline,
    Indent,
    Dedent,
}

const OPERATORS: &[&str] = &[
    "**=", "//=", ">>=", "<<=", "...", "->", ":=", "**", "//", ">>", "<<", "<=", ">=", "==", "!=", "+=",
    "-=", "*=", "/=", "%=", "&=", "|=", "^=", "@=", "+", "-", "*", "/", "%", "@", "&", "|", "^", "~", "<",
    ">", "(", ")", "[", "]", "{", "}", ",", ":", ".", ";", "=",
];

fn is_id_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}
fn is_id_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Python's tokens, logical lines only (indentation is not checked).
fn tokenize(code: &str) -> Option<Vec<Tok>> {
    let chars: Vec<char> = code.chars().collect();
    let mut tokens: Vec<Tok> = Vec::new();
    let mut brackets: Vec<char> = Vec::new();
    let mut indents: Vec<usize> = vec![0];
    let mut line_start = true;
    let mut i = 0;
    while i < chars.len() {
        if line_start && brackets.is_empty() {
            // The indentation of a logical line (blank and comment lines have none).
            let mut column = 0;
            let mut j = i;
            while let Some(&w) = chars.get(j) {
                match w {
                    ' ' => column += 1,
                    '\t' => column = (column / 8 + 1) * 8,
                    '\x0c' => column = 0,
                    _ => break,
                }
                j += 1;
            }
            if !matches!(chars.get(j), None | Some('\n') | Some('\r') | Some('#')) {
                let current = *indents.last().unwrap_or(&0);
                if column > current {
                    indents.push(column);
                    tokens.push(Tok::Indent);
                } else {
                    while column < *indents.last().unwrap_or(&0) {
                        indents.pop();
                        tokens.push(Tok::Dedent);
                    }
                    if column != *indents.last().unwrap_or(&0) {
                        return None;
                    }
                }
                line_start = false;
                i = j;
                continue;
            }
        }
        let c = chars[i];
        if c == '\n' || c == '\r' {
            if brackets.is_empty() {
                if !matches!(tokens.last(), None | Some(Tok::Newline) | Some(Tok::Indent) | Some(Tok::Dedent))
                {
                    tokens.push(Tok::Newline);
                }
                line_start = true;
            }
            i += 1;
            continue;
        }
        if c == ' ' || c == '\t' || c == '\x0c' {
            i += 1;
            continue;
        }
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '\\' {
            // A line continuation, and nothing else.
            let mut j = i + 1;
            if chars.get(j) == Some(&'\r') {
                j += 1;
            }
            if chars.get(j) != Some(&'\n') {
                return None;
            }
            i = j + 1;
            continue;
        }
        // A string, with its prefix.
        if is_id_start(c) || c == '\'' || c == '"' {
            let mut j = i;
            while j < chars.len() && j - i < 2 && "rRbBuUfF".contains(chars[j]) {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '\'' || chars[j] == '"') {
                let prefix: String = chars[i..j].iter().collect::<String>().to_lowercase();
                if prefix.chars().all(|p| "rbuf".contains(p))
                    && !(prefix.contains('b') && prefix.contains('f'))
                    && !(prefix.contains('u') && prefix.len() > 1)
                {
                    let (tok, end) = read_string(&chars, j, &prefix)?;
                    tokens.push(tok);
                    i = end;
                    continue;
                }
            }
        }
        if is_id_start(c) {
            let mut j = i;
            while j < chars.len() && is_id_continue(chars[j]) {
                j += 1;
            }
            tokens.push(Tok::Name(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let mut j = i;
            while j < chars.len() {
                let d = chars[j];
                let exponent_sign = (d == '+' || d == '-')
                    && matches!(chars[j - 1], 'e' | 'E')
                    && !chars[i..j].iter().any(|x| matches!(x, 'x' | 'X'));
                if d.is_ascii_alphanumeric() || d == '_' || d == '.' || exponent_sign {
                    j += 1;
                } else {
                    break;
                }
            }
            tokens.push(Tok::Num(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        let rest: String = chars[i..(i + 3).min(chars.len())].iter().collect();
        let op = OPERATORS.iter().find(|op| rest.starts_with(**op))?;
        match *op {
            "(" | "[" | "{" => {
                brackets.push(op.chars().next().unwrap_or('('));
                if brackets.len() > 200 {
                    return None; // CPython: too many nested parentheses
                }
            }
            ")" | "]" | "}" => {
                let open = brackets.pop()?;
                let expected = match *op {
                    ")" => '(',
                    "]" => '[',
                    _ => '{',
                };
                if open != expected {
                    return None;
                }
            }
            _ => {}
        }
        tokens.push(Tok::Op(op));
        i += op.chars().count();
    }
    if !brackets.is_empty() {
        return None;
    }
    if !matches!(tokens.last(), None | Some(Tok::Newline) | Some(Tok::Dedent)) {
        tokens.push(Tok::Newline);
    }
    for _ in 1..indents.len() {
        tokens.push(Tok::Dedent);
    }
    Some(tokens)
}

/// A string literal starting at the quote at `start`.
fn read_string(chars: &[char], start: usize, prefix: &str) -> Option<(Tok, usize)> {
    let quote = chars[start];
    let triple = chars.get(start + 1) == Some(&quote) && chars.get(start + 2) == Some(&quote);
    let mut i = start + if triple { 3 } else { 1 };
    let body_start = i;
    loop {
        let c = *chars.get(i)?;
        if c == '\\' {
            i += 2;
            continue;
        }
        if !triple && c == '\n' {
            return None;
        }
        if c == quote && (!triple || (chars.get(i + 1) == Some(&quote) && chars.get(i + 2) == Some(&quote))) {
            break;
        }
        i += 1;
    }
    let body: String = chars[body_start..i].iter().collect();
    let end = i + if triple { 3 } else { 1 };
    let raw = prefix.contains('r');
    if prefix.contains('b') {
        return Some((Tok::Str { value: None, fparts: None }, end));
    }
    if prefix.contains('f') {
        return Some((Tok::Str { value: Some(String::new()), fparts: Some(fstring_parts(&body, raw)) }, end));
    }
    let value = if raw { body } else { unescape(&body) };
    Some((Tok::Str { value: Some(value), fparts: None }, end))
}

/// Python's escape sequences in a non-raw literal.
fn unescape(body: &str) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = chars[i + 1];
        i += 2;
        match n {
            '\n' => {}
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            'x' | 'u' | 'U' => {
                let width = match n {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let hex: String = chars[i..(i + width).min(chars.len())].iter().collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) if hex.len() == width => {
                        out.push(ch);
                        i += width;
                    }
                    _ => {
                        out.push('\\');
                        out.push(n);
                    }
                }
            }
            '0'..='7' => {
                let mut j = i - 1;
                let mut value = 0u32;
                while j < chars.len() && j < i + 2 && ('0'..='7').contains(&chars[j]) {
                    value = value * 8 + chars[j].to_digit(8).unwrap_or(0);
                    j += 1;
                }
                out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
                i = j;
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}

/// The literal parts and expressions of an f-string body.
fn fstring_parts(body: &str, raw: bool) -> Vec<Expr> {
    let chars: Vec<char> = body.chars().collect();
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut i = 0;
    let flush = |literal: &mut String, parts: &mut Vec<Expr>| {
        if !literal.is_empty() {
            let text = std::mem::take(literal);
            parts.push(Expr::Str(if raw { text } else { unescape(&text) }));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if (c == '{' || c == '}') && chars.get(i + 1) == Some(&c) {
            literal.push(c);
            i += 2;
            continue;
        }
        if c == '{' {
            flush(&mut literal, &mut parts);
            // The expression runs to the top-level `}`, `!` (not `!=`) or `:`.
            let mut depth = 0i32;
            let mut j = i + 1;
            let mut quote: Option<char> = None;
            let mut expr_end: Option<usize> = None;
            while j < chars.len() {
                let d = chars[j];
                if let Some(q) = quote {
                    if d == q {
                        quote = None;
                    }
                } else if d == '\'' || d == '"' {
                    quote = Some(d);
                } else if "([{".contains(d) {
                    depth += 1;
                } else if ")]".contains(d) || (d == '}' && depth > 0) {
                    depth -= 1;
                } else if depth == 0 && d == '}' {
                    break;
                } else if depth == 0
                    && expr_end.is_none()
                    && ((d == '!' && chars.get(j + 1) != Some(&'=')) || d == ':')
                {
                    expr_end = Some(j);
                }
                j += 1;
            }
            let expr_text: String = chars[i + 1..expr_end.unwrap_or(j).min(chars.len())].iter().collect();
            let expr_text = expr_text.trim_end().trim_end_matches('=');
            if let Some(Expr::Other(items)) = parse_expression(expr_text) {
                parts.extend(items);
            }
            // A nested format spec may hold expressions too.
            if let Some(spec_start) = expr_end {
                let spec: String = chars[spec_start + 1..j.min(chars.len())].iter().collect();
                for e in fstring_parts(&spec, true) {
                    if !matches!(e, Expr::Str(_)) {
                        parts.push(e);
                    }
                }
            }
            i = j + 1;
            continue;
        }
        literal.push(c);
        i += 1;
    }
    flush(&mut literal, &mut parts);
    parts
}

/// One expression (an f-string's), wrapped in `Other`; `None` if it does not parse.
fn parse_expression(text: &str) -> Option<Expr> {
    let tokens = tokenize(text.trim())?;
    let mut p = Parser { tokens, pos: 0, depth: 0 };
    let e = p.testlist()?;
    p.skip_newlines();
    p.at_end().then(|| Expr::Other(vec![e]))
}

/// The program's statements, or `None` when it does not parse.
pub fn parse(code: &str) -> Option<Program> {
    let tokens = tokenize(code)?;
    let mut p = Parser { tokens, pos: 0, depth: 0 };
    let mut program = Program::default();
    p.block(&mut program, false)?;
    Some(program)
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
    /// How deeply the expression being read nests (bounded, like CPython's parser).
    depth: usize,
}

/// The deepest nesting read: a program nested deeper does not parse (CPython stops at 200
/// parentheses), and the recursive reading of a deeper one could overflow the stack.
const MAX_PARSE_DEPTH: usize = 100;

/// What a statement was, for the clauses that may follow it (`elif`, `else`, `except` ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clause {
    If,
    Loop,
    Try,
    Except,
    TryElse,
    Other,
}

const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def",
    "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];
const BINARY: &[&str] =
    &["+", "-", "*", "/", "//", "%", "@", "**", "<<", ">>", "&", "|", "^", "<", ">", "<=", ">=", "==", "!="];
const AUGMENTED: &[&str] =
    &["+=", "-=", "*=", "/=", "//=", "%=", "@=", "&=", "|=", "^=", ">>=", "<<=", "**="];

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }
    fn peek_at(&self, offset: usize) -> Option<&Tok> {
        self.tokens.get(self.pos + offset)
    }
    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }
    fn is_op(&self, op: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(o)) if *o == op)
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Name(n)) if n == kw)
    }
    fn eat_op(&mut self, op: &str) -> bool {
        if self.is_op(op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_op(&mut self, op: &str) -> Option<()> {
        self.eat_op(op).then_some(())
    }
    fn name(&mut self) -> Option<String> {
        match self.peek() {
            Some(Tok::Name(n)) if !KEYWORDS.contains(&n.as_str()) => {
                let n = n.clone();
                self.pos += 1;
                Some(n)
            }
            _ => None,
        }
    }
    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Some(Tok::Newline)) {
            self.pos += 1;
        }
    }
    fn end_of_simple(&self) -> bool {
        matches!(self.peek(), None | Some(Tok::Newline)) || self.is_op(";")
    }

    // ── statements ──

    /// Statements up to the end of the program (`nested` = false) or of an indented block.
    fn block(&mut self, program: &mut Program, nested: bool) -> Option<()> {
        let mut previous = Clause::Other;
        loop {
            self.skip_newlines();
            match self.peek() {
                None => {
                    if nested {
                        return None;
                    }
                    break;
                }
                Some(Tok::Dedent) if nested => {
                    self.pos += 1;
                    break;
                }
                Some(Tok::Indent) | Some(Tok::Dedent) => return None,
                _ => {}
            }
            previous = self.statement(program, previous)?;
        }
        (previous != Clause::Try).then_some(())
    }

    /// The body after a header's `:`: statements on the same line, or an indented block.
    fn suite(&mut self, program: &mut Program) -> Option<()> {
        if matches!(self.peek(), Some(Tok::Newline)) {
            self.pos += 1;
            if !matches!(self.peek(), Some(Tok::Indent)) {
                return None;
            }
            self.pos += 1;
            return self.block(program, true);
        }
        self.peek()?;
        self.simple_statements(program)
    }

    fn statement(&mut self, program: &mut Program, previous: Clause) -> Option<Clause> {
        let word = match self.peek() {
            Some(Tok::Name(n)) if !matches!(self.peek_at(1), Some(Tok::Op("=")) | Some(Tok::Op("."))) => {
                n.clone()
            }
            _ => String::new(),
        };
        let clause = match word.as_str() {
            "if" => Clause::If,
            "elif" if previous == Clause::If => Clause::If,
            "else" if matches!(previous, Clause::If | Clause::Loop) => Clause::Other,
            "else" if previous == Clause::Except => Clause::TryElse,
            "except" if matches!(previous, Clause::Try | Clause::Except) => Clause::Except,
            "finally" if matches!(previous, Clause::Try | Clause::Except | Clause::TryElse) => Clause::Other,
            "elif" | "else" | "except" | "finally" => return None,
            "for" | "while" => Clause::Loop,
            "try" => Clause::Try,
            _ => Clause::Other,
        };
        if previous == Clause::Try && clause != Clause::Except && word != "finally" {
            return None;
        }
        self.statement_body(program)?;
        Some(clause)
    }

    fn statement_body(&mut self, program: &mut Program) -> Option<()> {
        if self.eat_op("@") {
            let e = self.namedexpr()?;
            program.statements.push(Stmt::Expr(e));
            return matches!(self.peek(), Some(Tok::Newline)).then_some(());
        }
        let _ = self.eat_kw("async");
        if self.is_kw("def") {
            self.pos += 1;
            self.name()?;
            self.expect_op("(")?;
            let defaults = self.parameters(")", true)?;
            program.statements.extend(defaults.into_iter().map(Stmt::Expr));
            self.expect_op(")")?;
            if self.eat_op("->") {
                let e = self.test()?;
                program.statements.push(Stmt::Expr(e));
            }
            return self.block_header_end(program);
        }
        if self.eat_kw("class") {
            self.name()?;
            if self.eat_op("(") {
                let (args, keywords) = self.call_arguments()?;
                program.statements.push(Stmt::Expr(Expr::Other(
                    args.into_iter().chain(keywords.into_iter().map(|(_, v)| v)).collect(),
                )));
            }
            return self.block_header_end(program);
        }
        if self.eat_kw("if") || self.eat_kw("elif") || self.eat_kw("while") {
            let e = self.namedexpr()?;
            program.statements.push(Stmt::Expr(e));
            return self.block_header_end(program);
        }
        if (self.is_kw("else") || self.is_kw("try") || self.is_kw("finally"))
            && matches!(self.peek_at(1), Some(Tok::Op(":")))
        {
            self.pos += 1;
            return self.block_header_end(program);
        }
        if self.eat_kw("for") {
            let target = self.target_list()?;
            if !self.eat_kw("in") {
                return None;
            }
            let iter = self.testlist()?;
            program.statements.push(Stmt::Expr(Expr::Other(vec![target, iter])));
            return self.block_header_end(program);
        }
        if self.eat_kw("except") {
            let _ = self.eat_op("*");
            if !self.is_op(":") {
                let e = self.test()?;
                program.statements.push(Stmt::Expr(e));
                if self.eat_kw("as") {
                    self.name()?;
                } else if self.eat_op(",") {
                    let e = self.test()?;
                    program.statements.push(Stmt::Expr(e));
                }
            }
            return self.block_header_end(program);
        }
        if self.eat_kw("with") {
            let parenthesized = self.is_op("(") && self.with_items_parenthesized();
            if parenthesized {
                self.pos += 1;
            }
            loop {
                if parenthesized && self.is_op(")") {
                    break;
                }
                let e = self.test()?;
                program.statements.push(Stmt::Expr(e));
                if self.eat_kw("as") {
                    let t = self.target_atom()?;
                    program.statements.push(Stmt::Expr(t));
                }
                if !self.eat_op(",") {
                    break;
                }
            }
            if parenthesized {
                self.expect_op(")")?;
            }
            return self.block_header_end(program);
        }
        if (self.is_kw("match") || self.is_kw("case")) && self.soft_keyword_header() {
            // A `match`/`case` header: patterns read like expressions closely enough.
            self.pos += 1;
            let end = self.header_colon()?;
            let mut inner = Parser { tokens: self.tokens[self.pos..end].to_vec(), pos: 0, depth: self.depth };
            if let Some(e) = inner.testlist() {
                program.statements.push(Stmt::Expr(e));
                if inner.eat_kw("if")
                    && let Some(g) = inner.namedexpr()
                {
                    program.statements.push(Stmt::Expr(g));
                }
            }
            self.pos = end + 1;
            return self.suite(program);
        }
        self.simple_statements(program)
    }

    /// Whether `match`/`case` here starts a header: the logical line ends with `:` and the
    /// word is not used as a name (`match = 1`, `match(x)` at the end of a line).
    fn soft_keyword_header(&self) -> bool {
        match self.peek_at(1) {
            None | Some(Tok::Newline) => return false,
            Some(Tok::Op(op))
                if matches!(*op, "=" | "." | ":" | "," | ")" | ";") || AUGMENTED.contains(op) =>
            {
                return false;
            }
            _ => {}
        }
        self.header_colon().is_some()
    }

    /// The index of the `:` that ends this logical line's header (bracket depth 0, last).
    fn header_colon(&self) -> Option<usize> {
        let mut depth = 0i32;
        let mut last = None;
        let mut i = self.pos;
        while let Some(t) = self.tokens.get(i) {
            match t {
                Tok::Newline => break,
                Tok::Op(o) if matches!(*o, "(" | "[" | "{") => depth += 1,
                Tok::Op(o) if matches!(*o, ")" | "]" | "}") => depth -= 1,
                Tok::Op(":") if depth == 0 => last = Some(i),
                _ => {}
            }
            i += 1;
        }
        let colon = last?;
        matches!(self.tokens.get(colon + 1), None | Some(Tok::Newline)).then_some(colon)
    }

    /// `with (a as b, c):` rather than `with (a) as b:`.
    fn with_items_parenthesized(&self) -> bool {
        let mut depth = 0i32;
        let mut i = self.pos;
        while let Some(t) = self.tokens.get(i) {
            match t {
                Tok::Op(o) if matches!(*o, "(" | "[" | "{") => depth += 1,
                Tok::Op(o) if matches!(*o, ")" | "]" | "}") => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.tokens.get(i + 1), Some(Tok::Op(":")));
                    }
                }
                Tok::Name(n) if n == "as" && depth == 1 => return true,
                Tok::Newline => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn block_header_end(&mut self, program: &mut Program) -> Option<()> {
        self.expect_op(":")?;
        self.suite(program)
    }

    fn simple_statements(&mut self, program: &mut Program) -> Option<()> {
        loop {
            self.simple_statement(program)?;
            if self.eat_op(";") {
                if matches!(self.peek(), None | Some(Tok::Newline)) {
                    return Some(());
                }
                continue;
            }
            return matches!(self.peek(), None | Some(Tok::Newline)).then_some(());
        }
    }

    fn dotted_name(&mut self) -> Option<String> {
        let mut name = self.name_or_keyword_free()?;
        while self.eat_op(".") {
            name.push('.');
            name.push_str(&self.name_or_keyword_free()?);
        }
        Some(name)
    }

    fn name_or_keyword_free(&mut self) -> Option<String> {
        self.name()
    }

    fn simple_statement(&mut self, program: &mut Program) -> Option<()> {
        if self.eat_kw("pass") || self.eat_kw("break") || self.eat_kw("continue") {
            return Some(());
        }
        if self.eat_kw("import") {
            let mut items = Vec::new();
            loop {
                let name = self.dotted_name()?;
                let asname = if self.eat_kw("as") { Some(self.name()?) } else { None };
                items.push((name, asname));
                if !self.eat_op(",") {
                    break;
                }
            }
            program.statements.push(Stmt::Import(items));
            return Some(());
        }
        if self.eat_kw("from") {
            let mut dots = 0;
            while self.is_op(".") || self.is_op("...") {
                dots += if self.is_op("...") { 3 } else { 1 };
                self.pos += 1;
            }
            let module = if self.is_kw("import") { None } else { Some(self.dotted_name()?) };
            if dots == 0 && module.is_none() {
                return None;
            }
            if !self.eat_kw("import") {
                return None;
            }
            let mut items = Vec::new();
            if self.eat_op("*") {
                items.push(("*".to_string(), None));
            } else {
                let parens = self.eat_op("(");
                loop {
                    if parens && self.is_op(")") {
                        break;
                    }
                    let name = self.name()?;
                    let asname = if self.eat_kw("as") { Some(self.name()?) } else { None };
                    items.push((name, asname));
                    if !self.eat_op(",") {
                        break;
                    }
                }
                if parens {
                    self.expect_op(")")?;
                }
            }
            program.statements.push(Stmt::ImportFrom(module, items));
            return Some(());
        }
        if self.eat_kw("return") {
            if !self.end_of_simple() {
                let e = self.testlist_star()?;
                program.statements.push(Stmt::Expr(e));
            }
            return Some(());
        }
        if self.eat_kw("raise") {
            if !self.end_of_simple() {
                let e = self.test()?;
                program.statements.push(Stmt::Expr(e));
                if self.eat_kw("from") {
                    let e = self.test()?;
                    program.statements.push(Stmt::Expr(e));
                }
            }
            return Some(());
        }
        if self.eat_kw("global") || self.eat_kw("nonlocal") {
            loop {
                self.name()?;
                if !self.eat_op(",") {
                    return Some(());
                }
            }
        }
        if self.eat_kw("del") {
            let e = self.target_list()?;
            program.statements.push(Stmt::Expr(e));
            return Some(());
        }
        if self.eat_kw("assert") {
            let e = self.test()?;
            program.statements.push(Stmt::Expr(e));
            if self.eat_op(",") {
                let e = self.test()?;
                program.statements.push(Stmt::Expr(e));
            }
            return Some(());
        }
        // An expression statement, an assignment, an annotated or an augmented assignment.
        let first = if self.is_kw("yield") { self.yield_expr()? } else { self.testlist_star()? };
        if self.eat_op(":") {
            let annotation = self.test()?;
            program.statements.push(Stmt::Expr(annotation));
            if self.eat_op("=") {
                let value = if self.is_kw("yield") { self.yield_expr()? } else { self.testlist_star()? };
                program.statements.push(Stmt::Assign(vec![first], value));
            } else {
                program.statements.push(Stmt::Expr(first));
            }
            return Some(());
        }
        if let Some(Tok::Op(op)) = self.peek()
            && AUGMENTED.contains(op)
        {
            self.pos += 1;
            let value = if self.is_kw("yield") { self.yield_expr()? } else { self.testlist()? };
            program.statements.push(Stmt::Expr(Expr::Other(vec![first, value])));
            return Some(());
        }
        let mut targets = vec![first];
        while self.eat_op("=") {
            let next = if self.is_kw("yield") { self.yield_expr()? } else { self.testlist_star()? };
            targets.push(next);
        }
        if targets.len() == 1 {
            program.statements.push(Stmt::Expr(targets.pop()?));
        } else {
            let value = targets.pop()?;
            program.statements.push(Stmt::Assign(targets, value));
        }
        Some(())
    }

    /// Parameters of a `def` (`annotations`) or a `lambda`, up to `close`: their defaults and
    /// annotations, as expressions.
    fn parameters(&mut self, close: &str, annotations: bool) -> Option<Vec<Expr>> {
        let mut exprs = Vec::new();
        loop {
            if self.is_op(close) {
                return Some(exprs);
            }
            if self.eat_op("/") {
            } else if self.eat_op("**") || self.eat_op("*") {
                if !(self.is_op(",") || self.is_op(close)) {
                    self.name()?;
                    if annotations && self.eat_op(":") {
                        exprs.push(self.test()?);
                    }
                }
            } else {
                self.name()?;
                if annotations && self.eat_op(":") {
                    exprs.push(self.test()?);
                }
                if self.eat_op("=") {
                    exprs.push(self.test()?);
                }
            }
            if !self.eat_op(",") {
                return self.is_op(close).then_some(exprs);
            }
        }
    }

    // ── expressions ──

    fn yield_expr(&mut self) -> Option<Expr> {
        if !self.eat_kw("yield") {
            return None;
        }
        if self.eat_kw("from") {
            return Some(Expr::Other(vec![self.test()?]));
        }
        if self.end_of_simple() || self.is_op(")") || self.is_op("=") {
            return Some(Expr::Other(vec![]));
        }
        Some(Expr::Other(vec![self.testlist_star()?]))
    }

    /// `a, *b, c` (a tuple when there is a comma).
    fn testlist_star(&mut self) -> Option<Expr> {
        let first = self.star_or_named()?;
        if !self.is_op(",") {
            return Some(first);
        }
        let mut items = vec![first];
        while self.eat_op(",") {
            if self.ends_expression_list() {
                break;
            }
            items.push(self.star_or_named()?);
        }
        Some(Expr::Tuple(items))
    }

    fn testlist(&mut self) -> Option<Expr> {
        self.testlist_star()
    }

    fn ends_expression_list(&self) -> bool {
        matches!(self.peek(), None | Some(Tok::Newline))
            || matches!(self.peek(), Some(Tok::Op(o)) if matches!(*o, ")" | "]" | "}" | "=" | ";" | ":") || AUGMENTED.contains(o))
            || self.is_kw("in")
    }

    fn star_or_named(&mut self) -> Option<Expr> {
        if self.eat_op("*") {
            return Some(Expr::Starred(Box::new(self.binary(false)?)));
        }
        self.namedexpr()
    }

    fn namedexpr(&mut self) -> Option<Expr> {
        let e = self.test()?;
        if self.eat_op(":=") {
            let v = self.test()?;
            return Some(Expr::Other(vec![e, v]));
        }
        Some(e)
    }

    fn test(&mut self) -> Option<Expr> {
        self.depth += 1;
        let result = if self.depth > MAX_PARSE_DEPTH { None } else { self.test_inner() };
        self.depth -= 1;
        result
    }

    fn test_inner(&mut self) -> Option<Expr> {
        if self.eat_kw("lambda") {
            let mut parts = self.parameters(":", false)?;
            self.expect_op(":")?;
            parts.push(self.test()?);
            return Some(Expr::Other(parts));
        }
        let e = self.or_test(true)?;
        if self.is_kw("if") && !self.is_comprehension_filter() {
            self.pos += 1;
            let condition = self.or_test(true)?;
            if !self.eat_kw("else") {
                return None;
            }
            let other = self.test()?;
            return Some(Expr::Other(vec![e, condition, other]));
        }
        Some(e)
    }

    /// `if` after an expression is a ternary unless an `else` never follows at this depth.
    fn is_comprehension_filter(&self) -> bool {
        let mut depth = 0i32;
        let mut i = self.pos + 1;
        while let Some(t) = self.tokens.get(i) {
            match t {
                Tok::Op(o) if matches!(*o, "(" | "[" | "{") => depth += 1,
                Tok::Op(o) if matches!(*o, ")" | "]" | "}") => {
                    if depth == 0 {
                        return true;
                    }
                    depth -= 1;
                }
                Tok::Op(",") | Tok::Op(":") if depth == 0 => return true,
                Tok::Name(n) if depth == 0 && n == "else" => return false,
                Tok::Name(n) if depth == 0 && (n == "for" || n == "if") => return true,
                Tok::Newline => return true,
                _ => {}
            }
            i += 1;
        }
        true
    }

    fn or_test(&mut self, allow_in: bool) -> Option<Expr> {
        let first = self.not_test(allow_in)?;
        let mut parts = vec![first];
        while self.eat_kw("or") || self.eat_kw("and") {
            parts.push(self.not_test(allow_in)?);
        }
        Some(if parts.len() == 1 { parts.pop()? } else { Expr::Other(parts) })
    }

    fn not_test(&mut self, allow_in: bool) -> Option<Expr> {
        if self.eat_kw("not") {
            self.depth += 1;
            let inner = if self.depth > MAX_PARSE_DEPTH { None } else { self.not_test(allow_in) };
            self.depth -= 1;
            return Some(Expr::Other(vec![inner?]));
        }
        self.binary(allow_in)
    }

    /// Every binary and comparison operator, without precedence (the reading needs only the
    /// operands).
    fn binary(&mut self, allow_in: bool) -> Option<Expr> {
        let first = self.unary()?;
        let mut parts = vec![first];
        loop {
            let op = match self.peek() {
                Some(Tok::Op(o)) if BINARY.contains(o) => 1,
                Some(Tok::Name(n)) if n == "is" => {
                    if matches!(self.peek_at(1), Some(Tok::Name(m)) if m == "not") { 2 } else { 1 }
                }
                Some(Tok::Name(n)) if n == "in" && allow_in => 1,
                Some(Tok::Name(n))
                    if n == "not"
                        && allow_in
                        && matches!(self.peek_at(1), Some(Tok::Name(m)) if m == "in") =>
                {
                    2
                }
                _ => 0,
            };
            if op == 0 {
                break;
            }
            self.pos += op;
            parts.push(self.unary()?);
        }
        Some(if parts.len() == 1 { parts.pop()? } else { Expr::Other(parts) })
    }

    fn unary(&mut self) -> Option<Expr> {
        self.depth += 1;
        let result = if self.depth > MAX_PARSE_DEPTH { None } else { self.unary_inner() };
        self.depth -= 1;
        result
    }

    fn unary_inner(&mut self) -> Option<Expr> {
        if self.eat_op("-") || self.eat_op("+") || self.eat_op("~") {
            return Some(Expr::Other(vec![self.unary()?]));
        }
        if self.eat_kw("await") {
            return Some(Expr::Other(vec![self.unary()?]));
        }
        self.power()
    }

    fn power(&mut self) -> Option<Expr> {
        let e = self.atom()?;
        let base = self.depth;
        let result = self.trailers(e);
        self.depth = base;
        result
    }

    /// Calls, attributes and subscripts after an atom; each nests the tree one level deeper.
    fn trailers(&mut self, mut e: Expr) -> Option<Expr> {
        loop {
            self.depth += 1;
            if self.depth > MAX_PARSE_DEPTH {
                return None;
            }
            if self.eat_op("(") {
                let (args, keywords) = self.call_arguments()?;
                e = Expr::Call { func: Box::new(e), args, keywords };
            } else if self.eat_op("[") {
                let key = self.subscript()?;
                self.expect_op("]")?;
                e = Expr::Subscript(Box::new(e), Box::new(key));
            } else if self.eat_op(".") {
                let attr = match self.peek() {
                    Some(Tok::Name(n)) => n.clone(),
                    _ => return None,
                };
                self.pos += 1;
                e = Expr::Attr(Box::new(e), attr);
            } else {
                return Some(e);
            }
        }
    }

    /// The arguments of a call up to and including `)`.
    fn call_arguments(&mut self) -> Option<(Vec<Expr>, Keywords)> {
        let mut args = Vec::new();
        let mut keywords = Vec::new();
        loop {
            if self.eat_op(")") {
                return Some((args, keywords));
            }
            if self.eat_op("**") {
                keywords.push((None, self.test()?));
            } else if self.eat_op("*") {
                args.push(Expr::Starred(Box::new(self.test()?)));
            } else if matches!(self.peek(), Some(Tok::Name(n)) if !KEYWORDS.contains(&n.as_str()))
                && matches!(self.peek_at(1), Some(Tok::Op("=")))
            {
                let name = self.name()?;
                self.pos += 1;
                keywords.push((Some(name), self.test()?));
            } else {
                let e = self.namedexpr()?;
                if self.is_kw("for") || self.is_kw("async") {
                    let mut parts = vec![e];
                    self.comprehension(&mut parts)?;
                    args.push(Expr::Other(parts));
                } else {
                    args.push(e);
                }
            }
            if !self.eat_op(",") {
                self.expect_op(")")?;
                return Some((args, keywords));
            }
        }
    }

    /// `for x in y if c ...` after the element.
    fn comprehension(&mut self, parts: &mut Vec<Expr>) -> Option<()> {
        loop {
            let _ = self.eat_kw("async");
            if !self.eat_kw("for") {
                return Some(());
            }
            parts.push(self.target_list()?);
            if !self.eat_kw("in") {
                return None;
            }
            parts.push(self.or_test(true)?);
            while self.eat_kw("if") {
                parts.push(self.or_test(true)?);
            }
        }
    }

    /// Assignment targets of `for`, `del` and comprehensions: no bare `in`.
    fn target_list(&mut self) -> Option<Expr> {
        let first = self.target_item()?;
        if !self.is_op(",") {
            return Some(first);
        }
        let mut items = vec![first];
        while self.eat_op(",") {
            if self.is_kw("in")
                || matches!(self.peek(), None | Some(Tok::Newline))
                || self.is_op(":")
                || self.is_op(";")
            {
                break;
            }
            items.push(self.target_item()?);
        }
        Some(Expr::Tuple(items))
    }

    fn target_item(&mut self) -> Option<Expr> {
        if self.eat_op("*") {
            return Some(Expr::Starred(Box::new(self.binary(false)?)));
        }
        self.binary(false)
    }

    fn target_atom(&mut self) -> Option<Expr> {
        self.binary(false)
    }

    fn subscript(&mut self) -> Option<Expr> {
        let mut items = Vec::new();
        loop {
            items.push(self.slice_item()?);
            if !self.eat_op(",") || self.is_op("]") {
                break;
            }
        }
        Some(if items.len() == 1 { items.pop()? } else { Expr::Tuple(items) })
    }

    fn slice_item(&mut self) -> Option<Expr> {
        let mut parts = Vec::new();
        let mut slice = false;
        if !self.is_op(":") {
            if self.eat_op("*") {
                return Some(Expr::Starred(Box::new(self.binary(true)?)));
            }
            parts.push(self.namedexpr()?);
        }
        for _ in 0..2 {
            if self.eat_op(":") {
                slice = true;
                if !(self.is_op(":") || self.is_op("]") || self.is_op(",")) {
                    parts.push(self.test()?);
                }
            }
        }
        Some(if slice || parts.len() != 1 { Expr::Other(parts) } else { parts.pop()? })
    }

    fn atom(&mut self) -> Option<Expr> {
        let tok = self.peek()?.clone();
        match tok {
            Tok::Name(n) => {
                if matches!(n.as_str(), "None" | "True" | "False") {
                    self.pos += 1;
                    return Some(Expr::Const(n));
                }
                if KEYWORDS.contains(&n.as_str()) {
                    return None;
                }
                self.pos += 1;
                Some(Expr::Name(n))
            }
            Tok::Num(n) => {
                self.pos += 1;
                Some(Expr::Const(n))
            }
            Tok::Str { .. } => self.strings(),
            Tok::Op("...") => {
                self.pos += 1;
                Some(Expr::Const("...".into()))
            }
            Tok::Op("(") => {
                self.pos += 1;
                if self.eat_op(")") {
                    return Some(Expr::Tuple(vec![]));
                }
                if self.is_kw("yield") {
                    let e = self.yield_expr()?;
                    self.expect_op(")")?;
                    return Some(e);
                }
                let first = self.star_or_named()?;
                if self.is_kw("for") || self.is_kw("async") {
                    let mut parts = vec![first];
                    self.comprehension(&mut parts)?;
                    self.expect_op(")")?;
                    return Some(Expr::Other(parts));
                }
                if self.eat_op(")") {
                    return Some(first);
                }
                let mut items = vec![first];
                while self.eat_op(",") {
                    if self.is_op(")") {
                        break;
                    }
                    items.push(self.star_or_named()?);
                }
                self.expect_op(")")?;
                Some(Expr::Tuple(items))
            }
            Tok::Op("[") => {
                self.pos += 1;
                let mut items = Vec::new();
                if self.eat_op("]") {
                    return Some(Expr::List(items));
                }
                let first = self.star_or_named()?;
                if self.is_kw("for") || self.is_kw("async") {
                    let mut parts = vec![first];
                    self.comprehension(&mut parts)?;
                    self.expect_op("]")?;
                    return Some(Expr::Other(parts));
                }
                items.push(first);
                while self.eat_op(",") {
                    if self.is_op("]") {
                        break;
                    }
                    items.push(self.star_or_named()?);
                }
                self.expect_op("]")?;
                Some(Expr::List(items))
            }
            Tok::Op("{") => {
                self.pos += 1;
                let mut parts = Vec::new();
                if self.eat_op("}") {
                    return Some(Expr::Other(parts));
                }
                loop {
                    if self.eat_op("**") {
                        parts.push(self.binary(true)?);
                    } else {
                        let key = self.star_or_named()?;
                        parts.push(key);
                        if self.eat_op(":") {
                            parts.push(self.test()?);
                        }
                        if self.is_kw("for") || self.is_kw("async") {
                            self.comprehension(&mut parts)?;
                            self.expect_op("}")?;
                            return Some(Expr::Other(parts));
                        }
                    }
                    if !self.eat_op(",") || self.is_op("}") {
                        break;
                    }
                }
                self.expect_op("}")?;
                Some(Expr::Other(parts))
            }
            _ => None,
        }
    }

    /// Adjacent string literals, joined as Python joins them.
    fn strings(&mut self) -> Option<Expr> {
        let mut text = String::new();
        let mut fparts: Vec<Expr> = Vec::new();
        let mut is_f = false;
        let mut is_bytes = false;
        let mut count = 0;
        while let Some(Tok::Str { value, fparts: f }) = self.peek().cloned() {
            self.pos += 1;
            count += 1;
            match (value, f) {
                (None, _) => is_bytes = true,
                (Some(_), Some(parts)) => {
                    is_f = true;
                    if !text.is_empty() {
                        fparts.push(Expr::Str(std::mem::take(&mut text)));
                    }
                    fparts.extend(parts);
                }
                (Some(v), None) => text.push_str(&v),
            }
        }
        if count == 0 {
            return None;
        }
        if is_bytes {
            return (!is_f && text.is_empty()).then(|| Expr::Const("b''".into()));
        }
        if is_f {
            if !text.is_empty() {
                fparts.push(Expr::Str(text));
            }
            return Some(Expr::FStr(fparts));
        }
        Some(Expr::Str(text))
    }
}
