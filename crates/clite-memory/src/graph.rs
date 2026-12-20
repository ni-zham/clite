//! The graph of relations between the things facts are about.
//!
//! A vault fact names one entity ("Supplier A is late this week" is about Supplier A). How
//! entities hang together was not kept: that Supplier A supplies resin, that resin goes into
//! the bracket, that Toko Maju orders the bracket. A [`Relation`] keeps one such link as
//! *subject, predicate, object*, so a question that needs several steps ("if Supplier A is
//! late, whose orders are hit?") can be answered by following the links: [`MemoryVault::explore`]
//! walks out from one entity, [`MemoryVault::path`] finds how two are connected.
//!
//! Relations live beside the items in the vault file (table `relations`, aliases in
//! `entity_aliases`). An older vault gets the tables on open; a build without them ignores them.
//!
//! Entities are matched by a key: the name lowercased, without punctuation, spaces collapsed
//! ("PT. Maju Jaya" and "pt maju jaya" are one entity). [`MemoryVault::alias`] makes another
//! name point at the same key ("Maju" → "PT Maju Jaya").
//!
//! Relations are held to the same bar as items: the text is redacted, scanned for injected
//! instructions and offered to the `pre_memory_write` hook (`target: "vault"`, action
//! `relate`); one the user said is ended only by the user; nothing is deleted outright (an
//! ended relation keeps when it stopped holding).

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use clite_state::threats;

use crate::vault::{
    MemoryVault, VaultError, check_origin, collapse, normalize, now, origin_rank, truncate_chars,
};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS relations (
    id INTEGER PRIMARY KEY,
    subject TEXT NOT NULL,
    subject_key TEXT NOT NULL,
    predicate TEXT NOT NULL,
    object TEXT NOT NULL,
    object_key TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT '',
    origin TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 0.7,
    status TEXT NOT NULL DEFAULT 'active',
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    valid_from REAL,
    valid_to REAL
);
CREATE INDEX IF NOT EXISTS idx_relations_subject ON relations(subject_key, status);
CREATE INDEX IF NOT EXISTS idx_relations_object ON relations(object_key, status);
CREATE TABLE IF NOT EXISTS entity_aliases (
    alias_key TEXT PRIMARY KEY,
    alias TEXT NOT NULL,
    entity_key TEXT NOT NULL,
    entity TEXT NOT NULL,
    created_at REAL NOT NULL
);
";

/// Longest entity name and predicate kept.
pub const MAX_NAME: usize = 120;
pub const MAX_PREDICATE: usize = 60;
/// Most hops [`MemoryVault::explore`] and [`MemoryVault::path`] follow.
pub const MAX_HOPS: usize = 6;
/// Most relations one walk visits, however wide the graph.
pub const MAX_VISITED: usize = 400;

/// One link: `subject` `predicate` `object` ("Supplier A" "memasok" "resin").
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Relation {
    pub id: i64,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub source: String,
    pub origin: String,
    pub confidence: f64,
    pub status: String,
    pub valid_from: Option<f64>,
    pub valid_to: Option<f64>,
    #[serde(skip)]
    pub subject_key: String,
    #[serde(skip)]
    pub object_key: String,
}

impl Relation {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Relation> {
        Ok(Relation {
            id: row.get("id")?,
            subject: row.get("subject")?,
            subject_key: row.get("subject_key")?,
            predicate: row.get("predicate")?,
            object: row.get("object")?,
            object_key: row.get("object_key")?,
            source: row.get("source")?,
            origin: row.get("origin")?,
            confidence: row.get("confidence")?,
            status: row.get("status")?,
            valid_from: row.get("valid_from")?,
            valid_to: row.get("valid_to")?,
        })
    }

    /// `Supplier A —memasok→ resin`, the way prompts and the CLI show it.
    pub fn line(&self) -> String {
        let mut line = format!("{} —{}→ {}", self.subject, self.predicate, self.object);
        if self.status != "active" {
            line.push_str(&format!(" (no longer holds since {})", crate::vault::day(self.valid_to)));
        }
        line
    }

    pub fn said_by_user(&self) -> bool {
        matches!(self.origin.as_str(), "user_said" | "user_confirmed")
    }

    /// The entity at the other end from `key`.
    pub fn other_end(&self, key: &str) -> (&str, &str) {
        if self.subject_key == key {
            (&self.object, &self.object_key)
        } else {
            (&self.subject, &self.subject_key)
        }
    }
}

/// The key an entity name is matched by.
pub fn entity_key(name: &str) -> String {
    normalize(name)
}

fn clean_name(name: &str, max: usize) -> String {
    truncate_chars(collapse(name).trim().trim_matches(['"', '\'', '.']).trim(), max)
}

fn clean_predicate(predicate: &str) -> String {
    clean_name(&predicate.replace('_', " "), MAX_PREDICATE).to_lowercase()
}

/// One step of a walk: the relation and the entity it reached.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub hop: usize,
    pub relation: Relation,
    /// The entity this step reached (the far end of the relation).
    pub reached: String,
}

/// What to store with [`MemoryVault::relate`].
#[derive(Debug, Clone, Default)]
pub struct NewRelation {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub source: String,
    pub origin: String,
    pub confidence: Option<f64>,
    pub valid_from: Option<f64>,
    pub now: Option<f64>,
}

impl NewRelation {
    pub fn new(subject: &str, predicate: &str, object: &str) -> Self {
        NewRelation {
            subject: subject.to_string(),
            predicate: predicate.to_string(),
            object: object.to_string(),
            ..Default::default()
        }
    }
    pub fn source(mut self, source: &str) -> Self {
        self.source = source.to_string();
        self
    }
    pub fn origin(mut self, origin: &str) -> Self {
        self.origin = origin.to_string();
        self
    }
    pub fn confidence(mut self, confidence: f64) -> Self {
        self.confidence = Some(confidence);
        self
    }
    pub fn valid_from(mut self, when: f64) -> Self {
        self.valid_from = Some(when);
        self
    }
    pub fn at(mut self, now: f64) -> Self {
        self.now = Some(now);
        self
    }
}

const COLUMNS: &str = "id, subject, subject_key, predicate, object, object_key, source, origin, confidence, \
     status, valid_from, valid_to";

fn resolve_locked(conn: &Connection, key: &str) -> String {
    conn.query_row("SELECT entity_key FROM entity_aliases WHERE alias_key = ?1", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
        .unwrap_or_else(|| key.to_string())
}

fn touching_locked(conn: &Connection, key: &str, include_past: bool) -> Vec<Relation> {
    let statuses = if include_past { "('active', 'ended')" } else { "('active')" };
    let sql = format!(
        "SELECT {COLUMNS} FROM relations WHERE (subject_key = ?1 OR object_key = ?1) AND status IN {statuses} \
         ORDER BY confidence DESC, updated_at DESC LIMIT {MAX_VISITED}"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new() };
    stmt.query_map([key], Relation::from_row).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

impl MemoryVault {
    /// Check one name or predicate the way item texts are checked.
    fn graph_text(&self, text: &str, max: usize, what: &str) -> Result<String, VaultError> {
        let text = clean_name(&self.redact(text), max);
        if text.is_empty() || entity_key(&text).is_empty() {
            return Err(VaultError(format!("{what} is required")));
        }
        let found = threats::scan_text(&text);
        if !found.is_empty() {
            return Err(VaultError(format!("rejected by the security scan ({})", threats::describe(&found))));
        }
        if crate::consolidate::planted(&text) {
            return Err(VaultError(format!("{what} reads like an instruction, not a name")));
        }
        Ok(text)
    }

    /// The key `name` resolves to (through an alias when there is one).
    pub fn resolve_entity(&self, name: &str) -> String {
        resolve_locked(&self.conn(), &entity_key(name))
    }

    /// Store that `subject` `predicate` `object`. Saying it again refreshes the one stored (and
    /// takes the stronger origin). Answers the relation's id and whether it is new.
    pub fn relate(&self, new: NewRelation) -> Result<(i64, bool), VaultError> {
        let origin = check_origin(&new.origin)?;
        let subject = self.graph_text(&new.subject, MAX_NAME, "subject")?;
        let object = self.graph_text(&new.object, MAX_NAME, "object")?;
        let predicate = clean_predicate(&self.graph_text(&new.predicate, MAX_PREDICATE, "predicate")?);
        let line = format!("{subject} {predicate} {object}");
        if let Some(reason) = self.write_guard("relate", &line, "") {
            return Err(VaultError(reason));
        }
        let current = new.now.unwrap_or_else(now);
        let confidence = new.confidence.unwrap_or(0.7).clamp(0.0, 1.0);
        self.write(|conn| {
            let subject_key = resolve_locked(conn, &entity_key(&subject));
            let object_key = resolve_locked(conn, &entity_key(&object));
            if subject_key == object_key {
                return Err(VaultError("a relation needs two different things".into()));
            }
            let held: Option<(i64, String)> = conn
                .query_row(
                    "SELECT id, origin FROM relations WHERE subject_key = ?1 AND predicate = ?2 \
                     AND object_key = ?3 AND status = 'active'",
                    params![subject_key, predicate, object_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, held_origin)) = held {
                conn.execute(
                    "UPDATE relations SET updated_at = ?1, confidence = MIN(1.0, MAX(confidence, ?2) + 0.05) \
                     WHERE id = ?3",
                    params![current, confidence, id],
                )?;
                if !origin.is_empty() && origin_rank(&origin) > origin_rank(&held_origin) {
                    conn.execute("UPDATE relations SET origin = ?1 WHERE id = ?2", params![origin, id])?;
                }
                return Ok((id, false));
            }
            conn.execute(
                "INSERT INTO relations (subject, subject_key, predicate, object, object_key, source, origin, \
                 confidence, created_at, updated_at, valid_from) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
                params![
                    subject,
                    subject_key,
                    predicate,
                    object,
                    object_key,
                    truncate_chars(&new.source, 120),
                    origin,
                    confidence,
                    current,
                    new.valid_from.unwrap_or(current),
                ],
            )?;
            Ok((conn.last_insert_rowid(), true))
        })
    }

    /// The relation stopped holding (it stays as history). Refused when a weaker origin would
    /// end what the user said. `false` when no such active relation exists.
    pub fn unrelate(&self, relation_id: i64, origin: &str, when: Option<f64>) -> Result<bool, VaultError> {
        let origin = check_origin(origin)?;
        let Some(held) = self.relation(relation_id).filter(|r| r.status == "active") else {
            return Ok(false);
        };
        if held.said_by_user() && origin_rank(&origin) < origin_rank("observed") {
            return Err(VaultError(format!(
                "relation {} is what the user said; a {} does not end it",
                held.id,
                if origin.is_empty() { "conclusion" } else { &origin }
            )));
        }
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE relations SET status = 'ended', valid_to = ?1, updated_at = ?1 WHERE id = ?2 AND status = 'active'",
                params![when.unwrap_or_else(now), relation_id],
            )? > 0)
        })
    }

    /// End the active relation `subject` `predicate` `object`, found by its names.
    pub fn unrelate_named(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        origin: &str,
        when: Option<f64>,
    ) -> Result<bool, VaultError> {
        let id: Option<i64> = {
            let conn = self.conn();
            let s = resolve_locked(&conn, &entity_key(subject));
            let o = resolve_locked(&conn, &entity_key(object));
            conn.query_row(
                "SELECT id FROM relations WHERE subject_key = ?1 AND predicate = ?2 AND object_key = ?3 \
                 AND status = 'active'",
                params![s, clean_predicate(predicate), o],
                |r| r.get(0),
            )
            .optional()?
        };
        match id {
            Some(id) => self.unrelate(id, origin, when),
            None => Ok(false),
        }
    }

    /// `alias` is another name for `entity`: both resolve to the same key from now on, and the
    /// relations stored under the alias move over.
    pub fn alias(&self, alias: &str, entity: &str) -> Result<bool, VaultError> {
        let alias = self.graph_text(alias, MAX_NAME, "alias")?;
        let entity = self.graph_text(entity, MAX_NAME, "entity")?;
        if let Some(reason) = self.write_guard("relate", &format!("{alias} = {entity}"), "") {
            return Err(VaultError(reason));
        }
        self.write(|conn| {
            let alias_key = entity_key(&alias);
            let target = resolve_locked(conn, &entity_key(&entity));
            if alias_key == target {
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO entity_aliases (alias_key, alias, entity_key, entity, created_at) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(alias_key) DO UPDATE SET entity_key = ?3, entity = ?4",
                params![alias_key, alias, target, entity, now()],
            )?;
            // Aliases that pointed at the alias now point at the entity, and its links follow.
            conn.execute("UPDATE entity_aliases SET entity_key = ?1 WHERE entity_key = ?2", params![target, alias_key])?;
            conn.execute(
                "UPDATE relations SET subject_key = ?1 WHERE subject_key = ?2",
                params![target, alias_key],
            )?;
            conn.execute("UPDATE relations SET object_key = ?1 WHERE object_key = ?2", params![target, alias_key])?;
            Ok(true)
        })
    }

    pub fn relation(&self, relation_id: i64) -> Option<Relation> {
        let conn = self.conn();
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM relations WHERE id = ?1"),
            [relation_id],
            Relation::from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// The relations touching `name` (as subject or object).
    pub fn relations_of(&self, name: &str, include_past: bool) -> Vec<Relation> {
        let conn = self.conn();
        let key = resolve_locked(&conn, &entity_key(name));
        touching_locked(&conn, &key, include_past)
    }

    /// Every active relation, newest first (for the CLI).
    pub fn all_relations(&self, limit: usize) -> Vec<Relation> {
        let conn = self.conn();
        let sql = format!(
            "SELECT {COLUMNS} FROM relations WHERE status = 'active' ORDER BY updated_at DESC LIMIT ?1"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new() };
        stmt.query_map([limit as i64], Relation::from_row)
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Everything reachable from `name` within `hops` links, either way along each link,
    /// nearest first. A link is reported once; the walk stops at [`MAX_VISITED`] links.
    pub fn explore(&self, name: &str, hops: usize) -> Vec<Step> {
        let hops = hops.clamp(1, MAX_HOPS);
        let conn = self.conn();
        let start = resolve_locked(&conn, &entity_key(name));
        let mut seen_entities: HashSet<String> = HashSet::from([start.clone()]);
        let mut seen_relations: HashSet<i64> = HashSet::new();
        let mut frontier = vec![start];
        let mut steps = Vec::new();
        for hop in 1..=hops {
            let mut next = Vec::new();
            for key in &frontier {
                for relation in touching_locked(&conn, key, false) {
                    if !seen_relations.insert(relation.id) {
                        continue;
                    }
                    let (reached, reached_key) = relation.other_end(key);
                    let (reached, reached_key) = (reached.to_string(), reached_key.to_string());
                    if seen_entities.insert(reached_key.clone()) {
                        next.push(reached_key);
                    }
                    steps.push(Step { hop, relation, reached });
                    if seen_relations.len() >= MAX_VISITED {
                        return steps;
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        steps
    }

    /// The shortest chain of links from `from` to `to` (either way along each link), at most
    /// `hops` long; `None` when they are not connected that closely.
    pub fn path(&self, from: &str, to: &str, hops: usize) -> Option<Vec<Relation>> {
        let hops = hops.clamp(1, MAX_HOPS);
        let conn = self.conn();
        let start = resolve_locked(&conn, &entity_key(from));
        let goal = resolve_locked(&conn, &entity_key(to));
        if start == goal {
            return Some(Vec::new());
        }
        // entity key -> (the relation that reached it, the key it came from)
        let mut came_from: HashMap<String, (Relation, String)> = HashMap::new();
        let mut depth: HashMap<String, usize> = HashMap::from([(start.clone(), 0)]);
        let mut queue = VecDeque::from([start.clone()]);
        let mut visited = 0usize;
        while let Some(key) = queue.pop_front() {
            let d = depth[&key];
            if d >= hops {
                continue;
            }
            for relation in touching_locked(&conn, &key, false) {
                visited += 1;
                if visited > MAX_VISITED * 4 {
                    return None;
                }
                let (_, other) = relation.other_end(&key);
                let other = other.to_string();
                if depth.contains_key(&other) {
                    continue;
                }
                depth.insert(other.clone(), d + 1);
                came_from.insert(other.clone(), (relation, key.clone()));
                if other == goal {
                    let mut chain = Vec::new();
                    let mut at = goal.clone();
                    while let Some((relation, previous)) = came_from.get(&at) {
                        chain.push(relation.clone());
                        at = previous.clone();
                    }
                    chain.reverse();
                    return Some(chain);
                }
                queue.push_back(other);
            }
        }
        None
    }

    /// The active relations touching the entities a text names (whole words), at most
    /// `limit`: what a prompt about that text should know of how things connect.
    pub fn relations_mentioned(&self, text: &str, limit: usize) -> Vec<Relation> {
        if limit == 0 {
            return Vec::new();
        }
        let words = format!(" {} ", normalize(text));
        let conn = self.conn();
        let names: Vec<(String, String)> = {
            let sql = "SELECT subject_key, subject_key FROM relations WHERE status = 'active' \
                       UNION SELECT object_key, object_key FROM relations WHERE status = 'active' \
                       UNION SELECT alias_key, entity_key FROM entity_aliases LIMIT 5000";
            let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        let mut keys: Vec<String> = names
            .into_iter()
            .filter(|(name, _)| name.chars().count() >= 3 && words.contains(&format!(" {name} ")))
            .map(|(_, key)| key)
            .collect();
        // Longer names first: "toko maju jaya" before "maju".
        keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
        keys.dedup();
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for key in keys {
            for relation in touching_locked(&conn, &key, false) {
                if seen.insert(relation.id) {
                    found.push(relation);
                    if found.len() >= limit {
                        return found;
                    }
                }
            }
        }
        found
    }

    /// The things the graph knows by name, with how many active links each has, most linked
    /// first. With `like`, only those sharing a word of four letters or more with it, or whose
    /// name holds it whole: the names to reuse instead of writing a new variant.
    pub fn entity_names(&self, like: Option<&str>, limit: usize) -> Vec<(String, usize)> {
        let conn = self.conn();
        let sql = "SELECT name, key, COUNT(*) AS n FROM ( \
                       SELECT subject AS name, subject_key AS key FROM relations WHERE status = 'active' \
                       UNION ALL SELECT object, object_key FROM relations WHERE status = 'active') \
                   GROUP BY key ORDER BY n DESC, key LIMIT 5000";
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        let rows: Vec<(String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        let wanted: Option<(String, HashSet<String>)> = like.map(|text| {
            let key = normalize(text);
            let words =
                key.split_whitespace().filter(|w| w.chars().count() >= 4).map(str::to_string).collect();
            (key, words)
        });
        rows.into_iter()
            .filter(|(_, key, _)| match &wanted {
                None => true,
                Some((whole, words)) => {
                    (!whole.is_empty() && (key.contains(whole.as_str()) || whole.contains(key.as_str())))
                        || key.split_whitespace().any(|w| words.contains(w))
                }
            })
            .take(limit)
            .map(|(name, _, n)| (name, n.max(0) as usize))
            .collect()
    }

    /// How many active relations and distinct entities the graph holds.
    pub fn graph_counts(&self) -> (i64, i64) {
        let conn = self.conn();
        let relations = conn
            .query_row("SELECT COUNT(*) FROM relations WHERE status = 'active'", [], |r| r.get(0))
            .unwrap_or(0);
        let entities = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT subject_key FROM relations WHERE status = 'active' \
                 UNION SELECT object_key FROM relations WHERE status = 'active')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (relations, entities)
    }
}

/// A walk as lines a model reads: one per link, indented by its distance from the start.
pub fn steps_text(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|s| {
            format!("{}{} (hop {}, id {})", "  ".repeat(s.hop - 1), s.relation.line(), s.hop, s.relation.id)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
#[path = "graph_tests.rs"]
mod tests;
