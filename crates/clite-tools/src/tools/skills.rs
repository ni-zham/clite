//! `skills_list` / `skill_view` (port of `builtin/skills.py`, `skills/catalog.py`,
//! `skills/frontmatter.py` and `skills/search.py`).
//!
//! A skill is a directory with a `SKILL.md`: YAML front matter (`name`, `description`, ...)
//! then Markdown instructions. Tiers, first match wins on a name clash:
//! project `<git root>/.clite/skills`, local `<home>/skills`, external `skills.external_dirs`
//! (and the Python C-lite home's `skills/`, read-only), then bundled `<home>/bundled/skills`
//! (the skills shipped with the binary, refreshed by `clite_ext::skills::bundled`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clite_core::{Config, FileLock, Paths, Tool, ToolContext};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};

use crate::util::{arg_str, error_with, tool_ok};

pub const DEFAULT_LIST_LIMIT: usize = 10;
pub const MAX_LIST_LIMIT: usize = 50;
const MAX_LISTED_DESCRIPTION: usize = 500;
const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_SKILL_CHARS: usize = 100_000;
const LINKED_DIRS: [&str; 4] = ["references", "templates", "scripts", "assets"];
const METADATA_KEYS: [&str; 3] = ["clite-rust", "clite", "hermes"];
const PROJECT_DIRNAME: &str = ".clite";

/// One discovered skill.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub directory: PathBuf,
    pub tier: &'static str,
    pub category: String,
    pub tags: Vec<String>,
    pub platforms: Vec<String>,
    /// When the skill is offered (`metadata.<agent>.requires_*` / `fallback_for_*`).
    pub activation: Activation,
}

/// Conditional activation (port of `skills/index.py` `visible_skills`): `requires_*` offers
/// the skill only when those tools or toolsets are enabled (it is useless without them);
/// `fallback_for_*` only when they are not all enabled (it works around a missing capability).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Activation {
    pub requires_toolsets: Vec<String>,
    pub fallback_for_toolsets: Vec<String>,
    pub requires_tools: Vec<String>,
    pub fallback_for_tools: Vec<String>,
}

impl Activation {
    /// Whether a skill with these conditions is offered with `tools` and `toolsets` enabled.
    pub fn allows<T: AsRef<str>, S: AsRef<str>>(&self, tools: &[T], toolsets: &[S]) -> bool {
        let has_tool = |name: &String| tools.iter().any(|t| t.as_ref() == name);
        let has_toolset = |name: &String| toolsets.iter().any(|t| t.as_ref() == name);
        if !self.requires_toolsets.iter().all(has_toolset) || !self.requires_tools.iter().all(has_tool) {
            return false;
        }
        if !self.fallback_for_toolsets.is_empty() && self.fallback_for_toolsets.iter().all(has_toolset) {
            return false;
        }
        !(!self.fallback_for_tools.is_empty() && self.fallback_for_tools.iter().all(has_tool))
    }
}

/// The skills offered with `tools` and `toolsets` enabled, in their order.
pub fn visible_skills<T: AsRef<str>, S: AsRef<str>>(
    skills: Vec<Skill>,
    tools: &[T],
    toolsets: &[S],
) -> Vec<Skill> {
    skills.into_iter().filter(|s| s.activation.allows(tools, toolsets)).collect()
}

static NAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]*$").unwrap());
static FRONTMATTER_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)\A\x{feff}?---[ \t]*\r?\n(.*?)\r?\n---[ \t]*(?:\r?\n|\z)").unwrap());

fn yaml_strings(v: Option<&serde_yaml::Value>) -> Vec<String> {
    match v {
        Some(serde_yaml::Value::String(s)) => {
            s.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
        }
        Some(serde_yaml::Value::Sequence(items)) => items
            .iter()
            .filter_map(|i| match i {
                serde_yaml::Value::String(s) => Some(s.trim().to_string()),
                serde_yaml::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// A parsed SKILL.md front matter: name, description, category, tags, platforms.
pub type SkillHeader = (String, String, String, Vec<String>, Vec<String>);

/// Parse and validate a SKILL.md; `expected_name` is its directory's name.
pub fn parse_skill(text: &str, expected_name: Option<&str>) -> Result<SkillHeader, String> {
    if text.chars().count() > MAX_SKILL_CHARS {
        return Err(format!(
            "SKILL.md is larger than {MAX_SKILL_CHARS} characters; move detail into references/"
        ));
    }
    let caps = FRONTMATTER_RE
        .captures(text)
        .ok_or("SKILL.md must start with a YAML frontmatter block between '---' lines")?;
    let data: serde_yaml::Value =
        serde_yaml::from_str(&caps[1]).map_err(|e| format!("frontmatter is not valid YAML: {e}"))?;
    let map = data.as_mapping().ok_or("frontmatter must be a YAML mapping")?;
    let get = |k: &str| map.get(serde_yaml::Value::String(k.into()));
    let name = get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    if name.is_empty() {
        return Err("skill name is required".into());
    }
    if name.len() > MAX_NAME_LENGTH || !NAME_RE.is_match(&name) {
        return Err(format!("invalid skill name {name:?}"));
    }
    if let Some(expected) = expected_name
        && name != expected
    {
        return Err(format!("frontmatter name {name:?} does not match the skill directory {expected:?}"));
    }
    let description = get("description").and_then(|v| v.as_str()).unwrap_or_default();
    if description.trim().is_empty() {
        return Err("skill description is required".into());
    }
    if description.chars().count() > MAX_DESCRIPTION_LENGTH {
        return Err(format!("description is longer than {MAX_DESCRIPTION_LENGTH} characters"));
    }
    let body = &text[caps.get(0).unwrap().end()..];
    if body.trim().is_empty() {
        return Err("SKILL.md has no instructions after the frontmatter".into());
    }
    let agent = agent_metadata(map);
    let aget = |k: &str| agent.get(serde_yaml::Value::String(k.into()));
    let category = aget("category").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let mut tags = yaml_strings(aget("tags"));
    if tags.is_empty() {
        tags = yaml_strings(get("tags"));
    }
    let platforms = yaml_strings(get("platforms"));
    Ok((name, description.split_whitespace().collect::<Vec<_>>().join(" "), category, tags, platforms))
}

/// Agent-specific fields under `metadata.<agent>`; the first key in METADATA_KEYS wins.
fn agent_metadata(frontmatter: &serde_yaml::Mapping) -> serde_yaml::Mapping {
    let mut agent = serde_yaml::Mapping::new();
    if let Some(serde_yaml::Value::Mapping(meta)) =
        frontmatter.get(serde_yaml::Value::String("metadata".into()))
    {
        for key in METADATA_KEYS.iter().rev() {
            if let Some(serde_yaml::Value::Mapping(m)) = meta.get(serde_yaml::Value::String((*key).into())) {
                for (k, v) in m {
                    agent.insert(k.clone(), v.clone());
                }
            }
        }
    }
    agent
}

/// The activation conditions of a SKILL.md (none when its front matter does not parse).
pub fn parse_activation(text: &str) -> Activation {
    let Some(caps) = FRONTMATTER_RE.captures(text) else { return Activation::default() };
    let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(&caps[1]) else {
        return Activation::default();
    };
    let agent = agent_metadata(&map);
    let list = |k: &str| yaml_strings(agent.get(serde_yaml::Value::String(k.into())));
    Activation {
        requires_toolsets: list("requires_toolsets"),
        fallback_for_toolsets: list("fallback_for_toolsets"),
        requires_tools: list("requires_tools"),
        fallback_for_tools: list("fallback_for_tools"),
    }
}

fn platform_matches(platforms: &[String]) -> bool {
    if platforms.is_empty() {
        return true;
    }
    let host = std::env::consts::OS;
    platforms.iter().any(|p| {
        let p = p.to_ascii_lowercase();
        let p = match p.as_str() {
            "darwin" | "osx" => "macos".to_string(),
            "win32" | "win" => "windows".to_string(),
            _ => p,
        };
        p == host
    })
}

fn find_project_root(start: &Path) -> Option<PathBuf> {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    start.ancestors().find(|c| c.join(".git").exists()).map(Path::to_path_buf)
}

fn expand(p: &str) -> PathBuf {
    let mut s = p.to_string();
    // $VAR / ${VAR}
    static VAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"\$\{(\w+)\}|\$(\w+)").unwrap());
    s = VAR
        .replace_all(&s, |c: &regex::Captures| {
            let name = c.get(1).or_else(|| c.get(2)).unwrap().as_str();
            std::env::var(name).unwrap_or_else(|_| c[0].to_string())
        })
        .into_owned();
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(h) = dirs::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(s)
}

/// The skill roots for this call, highest tier first.
pub fn skill_roots(cwd: &Path, paths: &Paths, config: &Config) -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    if let Some(project) = find_project_root(cwd) {
        roots.push(("project", project.join(PROJECT_DIRNAME).join("skills")));
    }
    roots.push(("local", paths.skills_dir()));
    for external in config.get_list("skills.external_dirs") {
        roots.push(("external", expand(&external)));
    }
    if let Some(legacy) = &paths.legacy_home {
        roots.push(("external", legacy.join("skills")));
    }
    roots.push(("bundled", bundled_skills_dir(paths)));
    roots
}

/// Where the skills shipped with the binary are written out (read-only, lowest tier).
pub fn bundled_skills_dir(paths: &Paths) -> PathBuf {
    paths.home.join("bundled").join("skills")
}

/// Held while the local skills (`<home>/skills`) are changed: the agent, the hub, the curator
/// and the bench do so, in several processes. Whoever holds it must not ask for it again.
pub fn changing(paths: &Paths) -> std::io::Result<FileLock> {
    FileLock::acquire(&paths.skills_dir().join(".hub").join(".lock"))
}

/// The SKILL.md files below `root`: of a skill in it, or in one of its categories.
pub fn skill_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            let hidden = child.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if !child.is_dir() || hidden {
                continue;
            }
            if child.join("SKILL.md").is_file() {
                found.push(child.join("SKILL.md"));
            } else if depth < 2 {
                walk(&child, depth + 1, found);
            }
        }
    }
    let mut found = Vec::new();
    if root.is_dir() {
        walk(root, 1, &mut found);
    }
    found
}

/// Every usable skill, sorted by category then name.
pub fn discover_skills(
    cwd: &Path,
    paths: &Paths,
    config: &Config,
    include_disabled: bool,
    all_platforms: bool,
) -> Vec<Skill> {
    let disabled: HashSet<String> = config.get_list("skills.disabled").into_iter().collect();
    let mut chosen: BTreeMap<String, Skill> = BTreeMap::new();
    for (tier, root) in skill_roots(cwd, paths, config) {
        for file in skill_files(&root) {
            let dir = file.parent().unwrap().to_path_buf();
            let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let Ok((name, description, category, tags, platforms)) = parse_skill(&text, Some(&dir_name))
            else {
                continue;
            };
            if chosen.contains_key(&name) {
                continue;
            }
            if !all_platforms && !platform_matches(&platforms) {
                continue;
            }
            if !include_disabled && disabled.contains(&name) {
                continue;
            }
            let rel_parts: Vec<String> = dir
                .strip_prefix(&root)
                .map(|r| r.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect())
                .unwrap_or_default();
            let category =
                if category.is_empty() && rel_parts.len() > 1 { rel_parts[0].clone() } else { category };
            chosen.insert(
                name.clone(),
                Skill {
                    name,
                    description,
                    directory: dir,
                    tier,
                    category,
                    tags,
                    platforms,
                    activation: parse_activation(&text),
                },
            );
        }
    }
    let mut skills: Vec<Skill> = chosen.into_values().collect();
    skills.sort_by(|a, b| {
        let ca = if a.category.is_empty() { "~" } else { &a.category };
        let cb = if b.category.is_empty() { "~" } else { &b.category };
        ca.cmp(cb).then(a.name.cmp(&b.name))
    });
    skills
}

/// Supporting files by kind, relative to the skill directory.
pub fn linked_files(skill: &Skill) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for kind in LINKED_DIRS {
        let dir = skill.directory.join(kind);
        if !dir.is_dir() {
            continue;
        }
        let mut entries: Vec<String> = Vec::new();
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file()
                    && let Ok(rel) = p.strip_prefix(&skill.directory)
                {
                    entries.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        entries.sort();
        if !entries.is_empty() {
            out.insert(kind.to_string(), entries);
        }
    }
    out
}

/// SKILL.md, or a supporting file; paths leaving the skill directory are refused.
pub fn read_skill_file(skill: &Skill, relative: Option<&str>) -> Result<String, String> {
    let Some(rel) = relative.filter(|r| !r.is_empty()) else {
        return std::fs::read_to_string(skill.directory.join("SKILL.md")).map_err(|e| e.to_string());
    };
    let base = skill.directory.canonicalize().unwrap_or_else(|_| skill.directory.clone());
    let target = skill.directory.join(rel);
    let resolved = target.canonicalize().unwrap_or_else(|_| lexical(&target));
    if !resolved.starts_with(&base) {
        return Err(format!("{} is outside the skill directory", crate::patching::py_repr(rel)));
    }
    if !resolved.is_file() {
        return Err(format!(
            "{} does not exist in skill {}",
            crate::patching::py_repr(rel),
            crate::patching::py_repr(&skill.name)
        ));
    }
    let bytes = std::fs::read(&resolved).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ── offline search (port of skills/search.py) ────────────────────────────────────────────

const STOPWORDS: &[&str] = &[
    "a", "an", "the", "to", "and", "or", "for", "with", "on", "in", "of", "how", "do", "can", "need", "want",
    "i", "me", "my", "is", "it", "this", "that", "what", "you", "your", "please", "saya", "aku", "gw", "gue",
    "lu", "tolong", "yang", "dan", "untuk", "dengan", "di", "ke", "ini", "itu", "mau", "ingin", "bisa",
];
const CONCEPTS: &[&str] = &[
    "merge combine concatenate gabung gabungkan menggabungkan satukan",
    "document dokumen",
    "spreadsheet excel xlsx sheet lembar",
    "presentation powerpoint pptx slide presentasi",
    "image picture photo gambar foto",
    "summarize summarise summary ringkas ringkasan rangkum merangkum meringkas",
    "search find lookup cari mencari pencarian",
    "create generate build buat bikin membuat",
    "edit editing modify ubah mengubah sunting menyunting",
    "extract extraction ekstrak ekstraksi",
    "convert conversion konversi mengonversi",
    "review inspect inspection tinjau meninjau pemeriksaan",
    "debug debugging diagnose troubleshoot investigasi",
    "fix repair perbaiki memperbaiki",
    "test testing uji pengujian",
    "delete remove hapus menghapus",
    "schedule scheduling jadwal jadwalkan penjadwalan",
    "translate translation terjemah terjemahkan penerjemahan",
    "email mail surel",
];
const FIELD_WEIGHTS: [f64; 3] = [5.0, 3.0, 1.0];

fn tokens(text: &str) -> Vec<String> {
    let folded = text.to_lowercase();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| !STOPWORDS.contains(w))
        .map(|w| {
            let n = w.chars().count();
            if n > 4 && w.ends_with("ies") {
                format!("{}y", &w[..w.len() - 3])
            } else if n > 3
                && w.ends_with('s')
                && !(w.ends_with("ss") || w.ends_with("us") || w.ends_with("is"))
            {
                w[..w.len() - 1].to_string()
            } else {
                w.to_string()
            }
        })
        .collect()
}

static ALIASES: Lazy<HashMap<String, Vec<String>>> = Lazy::new(|| {
    let mut m = HashMap::new();
    for group in CONCEPTS {
        let words = tokens(group);
        for w in &words {
            m.insert(w.clone(), words.clone());
        }
    }
    m
});

/// Rank `skills` against `query` (field-weighted BM25 with concept aliases, prefix and fuzzy
/// fallbacks); returns indices into `skills`, best first.
pub fn search_skills(skills: &[Skill], query: &str, limit: usize) -> Vec<usize> {
    if skills.is_empty() || query.trim().is_empty() {
        return Vec::new();
    }
    let names: Vec<String> = skills.iter().map(|s| tokens(&s.name).join(" ")).collect();
    let phrases: Vec<String> = skills.iter().map(|s| tokens(&s.description).join(" ")).collect();
    let fields: Vec<[Vec<String>; 3]> = skills
        .iter()
        .map(|s| {
            let mut cat = vec![s.category.clone()];
            cat.extend(s.tags.iter().cloned());
            [tokens(&s.name), tokens(&cat.join(" ")), tokens(&s.description)]
        })
        .collect();
    let mut averages = [0.0f64; 3];
    for (i, avg) in averages.iter_mut().enumerate() {
        *avg = fields.iter().map(|f| f[i].len() as f64).sum::<f64>() / (fields.len().max(1) as f64);
    }
    let mut postings: HashMap<String, HashMap<usize, f64>> = HashMap::new();
    for (doc, row) in fields.iter().enumerate() {
        for (i, toks) in row.iter().enumerate() {
            let norm = 0.25 + 0.75 * toks.len() as f64 / averages[i].max(1.0);
            let mut counts: HashMap<&String, usize> = HashMap::new();
            for t in toks {
                *counts.entry(t).or_default() += 1;
            }
            for (t, c) in counts {
                *postings.entry(t.clone()).or_default().entry(doc).or_default() +=
                    FIELD_WEIGHTS[i] * c as f64 / norm;
            }
        }
    }
    let n = fields.len() as f64;
    let idf: HashMap<&String, f64> = postings
        .iter()
        .map(|(t, p)| (t, ((n - p.len() as f64 + 0.5) / (p.len() as f64 + 0.5)).ln_1p()))
        .collect();
    let mut vocabulary: Vec<&String> = postings.keys().collect();
    vocabulary.sort();

    let variants = |term: &str| -> Vec<(String, f64)> {
        let mut v: Vec<(String, f64)> = Vec::new();
        if postings.contains_key(term) {
            v.push((term.to_string(), 1.0));
        }
        if let Some(aliases) = ALIASES.get(term) {
            for a in aliases {
                if a != term && postings.contains_key(a) && !v.iter().any(|(w, _)| w == a) {
                    v.push((a.clone(), 0.55));
                }
            }
        }
        if term.chars().count() >= 3 {
            let start = vocabulary.partition_point(|w| w.as_str() < term);
            for w in vocabulary[start..].iter().take(12) {
                if !w.starts_with(term) {
                    break;
                }
                if !v.iter().any(|(x, _)| x == *w) {
                    v.push(((*w).clone(), 0.65));
                }
            }
        }
        if v.is_empty() {
            let len = term.chars().count();
            if (4..=64).contains(&len) {
                let mut similar: Vec<(f64, &String)> = vocabulary
                    .iter()
                    .filter(|w| (w.chars().count() as i64 - len as i64).abs() <= 2)
                    .map(|w| (crate::util::similarity(term, w), *w))
                    .filter(|(s, _)| *s >= 0.78)
                    .collect();
                similar.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(a.1.cmp(b.1)));
                for (_, w) in similar.into_iter().take(3) {
                    v.push((w.clone(), 0.45));
                }
            }
        }
        v
    };

    let mut terms: Vec<String> = Vec::new();
    for t in tokens(crate::util::take_chars(query, 2048)) {
        if !terms.contains(&t) {
            terms.push(t);
        }
    }
    terms.truncate(24);
    if terms.is_empty() {
        return Vec::new();
    }
    let mut scores: HashMap<usize, f64> = HashMap::new();
    let mut coverage: HashMap<usize, usize> = HashMap::new();
    for term in &terms {
        let mut best: HashMap<usize, f64> = HashMap::new();
        for (variant, confidence) in variants(term) {
            let weight = idf[&variant];
            for (doc, freq) in &postings[&variant] {
                let score = confidence * weight * 2.2 * freq / (1.2 + freq);
                let e = best.entry(*doc).or_insert(0.0);
                if score > *e {
                    *e = score;
                }
            }
        }
        for (doc, score) in best {
            *scores.entry(doc).or_default() += score;
            *coverage.entry(doc).or_default() += 1;
        }
    }
    let phrase = terms.join(" ");
    for (doc, score) in scores.iter_mut() {
        let cov = coverage[doc] as f64 / terms.len() as f64;
        *score *= 1.0 + 0.6 * cov * cov;
        if names[*doc] == phrase {
            *score += 10.0;
        } else if terms.len() > 1 && (names[*doc].contains(&phrase) || phrases[*doc].contains(&phrase)) {
            *score *= 1.2;
        }
    }
    let mut ranked: Vec<(usize, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(names[a.0].cmp(&names[b.0]))
            .then(a.0.cmp(&b.0))
    });
    ranked.into_iter().take(limit.clamp(1, 50)).map(|(d, _)| d).collect()
}

// ── tools ────────────────────────────────────────────────────────────────────────────────

fn entry(skill: &Skill) -> Value {
    let description = if skill.description.chars().count() > MAX_LISTED_DESCRIPTION {
        format!("{}…", crate::util::take_chars(&skill.description, MAX_LISTED_DESCRIPTION - 1).trim_end())
    } else {
        skill.description.clone()
    };
    let category = if skill.category.is_empty() { "general" } else { &skill.category };
    json!({"name": skill.name, "category": category, "description": description})
}

fn list_limit(args: &Value) -> usize {
    match crate::util::arg_int(args, "limit") {
        Ok(Some(v)) => v.clamp(1, MAX_LIST_LIMIT as i64) as usize,
        _ => DEFAULT_LIST_LIMIT,
    }
}

pub struct SkillsListTool;

#[async_trait]
impl Tool for SkillsListTool {
    fn name(&self) -> &str {
        "skills_list"
    }
    fn toolset(&self) -> &str {
        "skills"
    }
    fn description(&self) -> &str {
        "Find skills and read their descriptions. With query: the skills that best match what you \
         need. With category: that category's skills. With neither: every skill when there are few, \
         else the categories and how many skills each holds. Use it for skills the index lists by \
         name only or as a count."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "A few words for what the skill should do, e.g. 'merge pdf' or 'terraform review'."},
                "category": {"type": "string", "description": "Only skills in this category."},
                "limit": {"type": "integer", "description": format!("Most skills to return (default {DEFAULT_LIST_LIMIT}, at most {MAX_LIST_LIMIT}).")},
            },
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let cwd = crate::env::session_cwd(ctx);
        list_skills(discover_skills(&cwd, &ctx.paths, &ctx.config, false, false), &args)
    }
}

/// `skills_list` over `skills` (the ones offered): with `query` the best matches, with
/// `category` that category, with neither every skill when there are few, else the categories.
pub fn list_skills(mut skills: Vec<Skill>, args: &Value) -> String {
    let category = arg_str(args, "category").unwrap_or_default().trim().to_string();
    if !category.is_empty() {
        skills.retain(|s| (if s.category.is_empty() { "general" } else { &s.category }) == category);
    }
    let limit = list_limit(args);
    let query = arg_str(args, "query").unwrap_or_default().trim().to_string();
    if !query.is_empty() {
        let found = search_skills(&skills, &query, limit);
        if found.is_empty() {
            return tool_ok(json!({
                "skills": [],
                "count": 0,
                "note": "No skill matches. Try other words, or a category.",
            }));
        }
        let list: Vec<Value> = found.iter().map(|i| entry(&skills[*i])).collect();
        let count = list.len();
        return tool_ok(json!({"skills": list, "count": count}));
    }
    if !category.is_empty() || skills.len() <= limit {
        let list: Vec<Value> = skills.iter().take(limit).map(entry).collect();
        let mut result = json!({"skills": list, "count": skills.len()});
        if skills.len() > limit {
            result["note"] = json!(format!("{} more here: narrow them with query.", skills.len() - limit));
        }
        return tool_ok(result);
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in &skills {
        *counts
            .entry(if s.category.is_empty() { "general".into() } else { s.category.clone() })
            .or_default() += 1;
    }
    tool_ok(json!({
        "categories": counts,
        "count": skills.len(),
        "note": "Too many to list at once: pass query (what the skill should do) or category.",
    }))
}

pub struct SkillViewTool;

#[async_trait]
impl Tool for SkillViewTool {
    fn name(&self) -> &str {
        "skill_view"
    }
    fn toolset(&self) -> &str {
        "skills"
    }
    fn description(&self) -> &str {
        "Load a skill's full instructions. Call this before starting any task a skill covers. Pass \
         file_path to load one of the skill's supporting files (references/, templates/, scripts/, assets/)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Skill name from the index."},
                "file_path": {"type": "string", "description": "Supporting file to load instead of SKILL.md, e.g. references/api.md."},
            },
            "required": ["name"],
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let name = arg_str(&args, "name").unwrap_or_default();
        let cwd = crate::env::session_cwd(ctx);
        let all = discover_skills(&cwd, &ctx.paths, &ctx.config, true, true);
        let Some(skill) = all.iter().find(|s| s.name == name).cloned() else {
            let offered = discover_skills(&cwd, &ctx.paths, &ctx.config, false, false);
            let mut names: Vec<String> = offered.iter().map(|s| s.name.clone()).collect();
            if names.len() > DEFAULT_LIST_LIMIT {
                let ranked: Vec<String> =
                    search_skills(&offered, &name, 10).into_iter().map(|i| offered[i].name.clone()).collect();
                names = if ranked.is_empty() {
                    crate::util::close_matches(&name, &names, 10, 0.6)
                } else {
                    ranked
                };
            }
            return error_with(
                format!("Skill {} not found.", crate::patching::py_repr(&name)),
                json!({"available": names}),
            );
        };
        let file_path = arg_str(&args, "file_path").filter(|s| !s.is_empty());
        let content = match read_skill_file(&skill, file_path.as_deref()) {
            Ok(c) => c,
            Err(e) => return error_with(e, json!({"linked_files": linked_files(&skill)})),
        };
        super::skill_usage::record_use(&ctx.paths, &skill.name);
        if let Some(fp) = file_path {
            return tool_ok(json!({"name": skill.name, "file_path": fp, "content": content}));
        }
        tool_ok(json!({
            "name": skill.name,
            "description": skill.description,
            "content": content,
            "skill_dir": skill.directory.to_string_lossy(),
            "linked_files": linked_files(&skill),
            "tier": skill.tier,
        }))
    }
}
