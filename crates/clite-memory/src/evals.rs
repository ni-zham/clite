//! Offline memory benchmarks (ports of `evals/memory.py` and `evals/retrieval.py`).
//!
//! * **Memory over time** replays a timeline of consolidation operations (the same
//!   [`apply_operations`] the real pass uses) into a fresh vault, then checks the context a
//!   turn would get for each question: after a change the present answer is the new one
//!   (`update`), the past is found when asked about and marked as no longer true
//!   (`temporal`), what ended is not offered as current (`ended`), a conclusion did not
//!   overwrite what the user said (`origin`), facts from different sessions are both found
//!   (`multi_session`), and a question nothing covers gets nothing (`abstain`). Links between
//!   things (`relations` in a step) are attached for the things a question names (`links`),
//!   and a walk from one thing reaches what several links away depends on it, but not over a
//!   link that ended (`multi_hop`, judged on what `memory_graph` explore gives).
//! * **Retrieval** compares keyword search, keyword search with concept relatives, the
//!   built-in hashing embedder and their rank fusion on a labelled set, per kind of query.
//!
//! The datasets ship with the binary; `<home>/evals/memory.yaml` or `retrieval.yaml`
//! replaces them, and so does an explicit path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;
use serde_json::{Map, Value};

use clite_providers::embeddings::{HashingEmbedder, cosine, reciprocal_rank_fusion};

use crate::concepts::query_terms;
use crate::consolidate::apply_operations;
use crate::keywords::extract_keywords;
use crate::vault::{MemoryVault, SearchOptions, asks_about_past, time_note};

pub const MEMORY_SCENARIO: &str = include_str!("../data/memory.yaml");
pub const RETRIEVAL_DATASET: &str = include_str!("../data/retrieval.yaml");

/// Facts a turn is given, as `memory.vault_recall_limit`.
const SHOWN: usize = 4;
/// How deep each retriever ranks before fusion and scoring.
const DEPTH: usize = 10;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct EvalError(pub String);

fn eerr<T>(message: impl Into<String>) -> Result<T, EvalError> {
    Err(EvalError(message.into()))
}

/// The dataset text: `path` when given, else `<home>/evals/<name>`, else the bundled one.
fn dataset(path: Option<&Path>, home: Option<&Path>, name: &str, bundled: &str) -> Result<String, EvalError> {
    let candidate: Option<PathBuf> = match path {
        Some(p) => Some(p.to_path_buf()),
        None => home.map(|h| h.join("evals").join(name)).filter(|p| p.is_file()),
    };
    match candidate {
        Some(p) => std::fs::read_to_string(&p).map_err(|e| EvalError(format!("{}: {e}", p.display()))),
        None => Ok(bundled.to_string()),
    }
}

fn parse_yaml(text: &str) -> Result<Value, EvalError> {
    serde_yaml::from_str::<Value>(text).map_err(|e| EvalError(format!("bad YAML: {e}")))
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).map(|a| a.iter().map(text_of).collect()).unwrap_or_default()
}

// ── memory over time ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub query: String,
    pub kind: String,
    pub expect: Vec<String>,
    pub reject: Vec<String>,
    /// For `multi_hop`: the thing the walk through the graph starts from.
    pub from: String,
}

/// Local midnight of a `YYYY-MM-DD` (what a step's `at` is).
fn when(value: Option<&Value>) -> Result<f64, EvalError> {
    let text = value.map(text_of).unwrap_or_default();
    let day: String = text.chars().take(10).collect();
    chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|dt| dt.and_local_timezone(chrono::Local).earliest())
        .map(|dt| dt.timestamp() as f64)
        .ok_or_else(|| EvalError(format!("a step needs a date as YYYY-MM-DD, not {text:?}")))
}

/// A scenario's steps (raw operation maps) and its questions.
pub type Scenario = (Vec<Map<String, Value>>, Vec<Question>);

pub fn load_scenario(text: &str) -> Result<Scenario, EvalError> {
    let data = parse_yaml(text)?;
    let steps: Vec<Map<String, Value>> = data
        .get("steps")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|s| s.as_object().cloned()).collect())
        .unwrap_or_default();
    let mut questions = Vec::new();
    for item in data.get("questions").and_then(Value::as_array).into_iter().flatten() {
        let Some(query) = item.get("query") else { return eerr("a question needs a query") };
        let kind = item.get("kind").map(text_of).filter(|k| !k.is_empty()).unwrap_or_else(|| "update".into());
        questions.push(Question {
            query: text_of(query),
            kind,
            expect: strings(item.get("expect")),
            reject: strings(item.get("reject")),
            from: item.get("from").map(text_of).unwrap_or_default(),
        });
    }
    if steps.is_empty() || questions.is_empty() {
        return eerr("the memory scenario needs steps and questions");
    }
    Ok((steps, questions))
}

/// Apply every step's operations in order; the refs and the ids they became.
pub fn replay(vault: &MemoryVault, steps: &[Map<String, Value>]) -> Result<HashMap<String, i64>, EvalError> {
    let mut refs: HashMap<String, i64> = HashMap::new();
    for (number, step) in steps.iter().enumerate() {
        let number = number + 1;
        let at = when(step.get("at"))?;
        for op in step.get("facts").and_then(Value::as_array).into_iter().flatten() {
            let Some(mut op) = op.as_object().cloned() else { continue };
            let reference = op.remove("ref").map(|r| text_of(&r));
            if let Some(target) = op.remove("of") {
                let target = text_of(&target);
                let Some(id) = refs.get(&target) else {
                    return eerr(format!("step {number} points at unknown ref {target:?}"));
                };
                op.insert("id".into(), Value::from(*id));
            }
            let before: HashSet<i64> =
                vault.items(&["fact"], "active", 10_000).iter().map(|i| i.id).collect();
            let data = serde_json::json!({"facts": [Value::Object(op)]});
            apply_operations(vault, &data, &format!("step:{number}"), at, Some(at));
            if let Some(reference) = reference
                && let Some(new) =
                    vault.items(&["fact"], "active", 10_000).into_iter().find(|i| !before.contains(&i.id))
            {
                refs.insert(reference, new.id);
            }
        }
        if let Some(relations) = step.get("relations").filter(|r| r.is_array()) {
            let data = serde_json::json!({"relations": relations});
            apply_operations(vault, &data, &format!("step:{number}"), at, Some(at));
        }
    }
    Ok(refs)
}

/// What a turn is given for a question: the lines, and the facts offered as current.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    pub text: String,
    pub current: String,
    pub shown: usize,
}

/// The "Known facts" a turn would get for `query`.
pub fn context_for(vault: &MemoryVault, query: &str) -> Context {
    let options = SearchOptions::new(SHOWN).kinds(&["fact"]).past(asks_about_past(query));
    let found = vault.search(query, &options);
    let lines: Vec<String> = found
        .iter()
        .map(|item| {
            let earlier = if item.status == "active" { vault.history(item.id, 1) } else { Vec::new() };
            format!("- {}{}", item.text, time_note(item, &earlier))
        })
        .collect();
    let mut current: Vec<String> =
        found.iter().filter(|i| i.status == "active").map(|i| i.text.clone()).collect();
    let mut lines = lines;
    // The links between the things the question names, as a turn gets them.
    let links = vault.relations_mentioned(query, 2 * SHOWN);
    if !links.is_empty() {
        lines.push("How these connect:".into());
        lines.extend(links.iter().map(|r| format!("- {}", r.line())));
        current.extend(links.iter().map(|r| r.line()));
    }
    Context { text: lines.join("\n"), current: current.join("\n"), shown: found.len() + links.len() }
}

/// What a walk through the graph from `from` reaches (three links out), as `memory_graph`
/// gives it: the context a `multi_hop` question is judged on.
pub fn walk_for(vault: &MemoryVault, from: &str) -> Context {
    let steps = vault.explore(from, 3);
    let text = crate::graph::steps_text(&steps);
    Context { current: text.clone(), text, shown: steps.len() }
}

/// Why the context fails the question; empty when it passes. `reject` texts may appear as
/// history ("before that: ..."), never as a fact offered as current.
pub fn judge(question: &Question, context: &Context) -> String {
    if question.kind == "abstain" {
        return if context.shown > 0 {
            format!("{} fact(s) offered for a question memory knows nothing about", context.shown)
        } else {
            String::new()
        };
    }
    let text = context.text.to_lowercase();
    let missing: Vec<&str> =
        question.expect.iter().filter(|t| !text.contains(&t.to_lowercase())).map(String::as_str).collect();
    if !missing.is_empty() {
        return format!("missing: {}", missing.join(", "));
    }
    let current = context.current.to_lowercase();
    let present: Vec<&str> =
        question.reject.iter().filter(|t| current.contains(&t.to_lowercase())).map(String::as_str).collect();
    if present.is_empty() { String::new() } else { format!("offered as current: {}", present.join(", ")) }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failure {
    pub query: String,
    pub kind: String,
    pub why: String,
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryReport {
    pub questions: usize,
    pub passed: usize,
    pub score: f64,
    pub by_kind: BTreeMap<String, f64>,
    pub failures: Vec<Failure>,
}

/// Replay the scenario into a fresh vault (built-in vectors only) and judge every question.
pub fn run_memory_benchmark(path: Option<&Path>, home: Option<&Path>) -> Result<MemoryReport, EvalError> {
    let text = dataset(path, home, "memory.yaml", MEMORY_SCENARIO)?;
    let (steps, questions) = load_scenario(&text)?;
    let dir = tempfile_dir()?;
    let vault = MemoryVault::open(&dir.join("vault.sqlite3"), 256)
        .map_err(|e| EvalError(e.to_string()))?
        .with_hook_home(None);
    let outcome = (|| {
        replay(&vault, &steps)?;
        Ok(questions
            .iter()
            .map(|q| {
                let context = if q.kind == "multi_hop" && !q.from.is_empty() {
                    walk_for(&vault, &q.from)
                } else {
                    context_for(&vault, &q.query)
                };
                (q.clone(), judge(q, &context), context.text)
            })
            .collect::<Vec<_>>())
    })();
    drop(vault);
    let _ = std::fs::remove_dir_all(&dir);
    let results = outcome?;
    let mut by_kind: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (q, why, _) in &results {
        let entry = by_kind.entry(q.kind.clone()).or_default();
        entry.1 += 1;
        if why.is_empty() {
            entry.0 += 1;
        }
    }
    let passed = results.iter().filter(|(_, why, _)| why.is_empty()).count();
    Ok(MemoryReport {
        questions: results.len(),
        passed,
        score: passed as f64 / results.len().max(1) as f64,
        by_kind: by_kind.into_iter().map(|(k, (p, n))| (k, p as f64 / n.max(1) as f64)).collect(),
        failures: results
            .into_iter()
            .filter(|(_, why, _)| !why.is_empty())
            .map(|(q, why, context)| Failure { query: q.query, kind: q.kind, why, context })
            .collect(),
    })
}

fn tempfile_dir() -> Result<PathBuf, EvalError> {
    let dir = std::env::temp_dir().join(format!(
        "clite-memory-eval-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| EvalError(format!("{}: {e}", dir.display())))?;
    Ok(dir)
}

/// The report as `clite-rust eval memory` prints it.
pub fn format_memory_report(report: &MemoryReport) -> String {
    let pct = |v: f64| format!("{:5.1}%", v * 100.0);
    let mut lines =
        vec![format!("Memory over time: {}/{} ({})", report.passed, report.questions, pct(report.score))];
    for (kind, score) in &report.by_kind {
        lines.push(format!("  {kind:<14} {}", pct(*score)));
    }
    for failure in &report.failures {
        lines.push(format!("\n✗ [{}] {}\n  {}", failure.kind, failure.query, failure.why));
        let context = if failure.context.is_empty() {
            "(nothing recalled)".to_string()
        } else {
            failure.context.clone()
        };
        lines.push(format!("  {}", context.replace('\n', "\n  ")));
    }
    lines.join("\n")
}

// ── retrieval ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub text: String,
    pub relevant: HashSet<String>,
    pub kind: String,
}

/// A retrieval dataset's `(id, text)` documents and its labelled queries.
pub type Dataset = (Vec<(String, String)>, Vec<Query>);

pub fn load_dataset(text: &str) -> Result<Dataset, EvalError> {
    let data = parse_yaml(text)?;
    let documents: Vec<(String, String)> = data
        .get("documents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| Some((text_of(d.get("id")?), text_of(d.get("text")?))))
        .collect();
    let queries: Vec<Query> = data
        .get("queries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|q| {
            Some(Query {
                text: text_of(q.get("query")?),
                relevant: strings(q.get("relevant")).into_iter().collect(),
                kind: q.get("kind").map(text_of).filter(|k| !k.is_empty()).unwrap_or_else(|| "exact".into()),
            })
        })
        .collect();
    let known: HashSet<&String> = documents.iter().map(|(id, _)| id).collect();
    let mut unknown: Vec<&String> =
        queries.iter().flat_map(|q| q.relevant.iter()).filter(|d| !known.contains(d)).collect();
    unknown.sort();
    unknown.dedup();
    if !unknown.is_empty() {
        return eerr(format!("queries point at unknown documents: {unknown:?}"));
    }
    if documents.is_empty() || queries.is_empty() {
        return eerr("the retrieval dataset needs documents and queries");
    }
    Ok((documents, queries))
}

type Retriever<'a> = Box<dyn Fn(&str) -> Vec<String> + 'a>;

fn keyword_retriever(
    documents: &[(String, String)],
    concepts: bool,
) -> Result<Retriever<'static>, EvalError> {
    let conn = Connection::open_in_memory().map_err(|e| EvalError(e.to_string()))?;
    conn.execute_batch("CREATE VIRTUAL TABLE docs USING fts5(doc_id UNINDEXED, body)")
        .map_err(|e| EvalError(e.to_string()))?;
    for (id, text) in documents {
        conn.execute("INSERT INTO docs VALUES (?1, ?2)", [id, text]).map_err(|e| EvalError(e.to_string()))?;
    }
    let conn = std::sync::Mutex::new(conn);
    Ok(Box::new(move |query: &str| {
        let words = if concepts {
            query_terms(query, None)
        } else {
            extract_keywords(query, crate::keywords::MAX_TERMS)
        };
        if words.is_empty() {
            return Vec::new();
        }
        let fts = clite_state::search::fts_query(&words.join(" "), true, 0);
        if fts.is_empty() {
            return Vec::new();
        }
        let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(mut stmt) =
            conn.prepare("SELECT doc_id FROM docs WHERE docs MATCH ?1 ORDER BY bm25(docs) LIMIT ?2")
        else {
            return Vec::new();
        };
        stmt.query_map(rusqlite::params![fts, DEPTH as i64], |r| r.get::<_, String>(0))
            .and_then(|rows| rows.collect())
            .unwrap_or_default()
    }))
}

fn hash_retriever(documents: &[(String, String)], embedder: HashingEmbedder) -> Retriever<'static> {
    let ids: Vec<String> = documents.iter().map(|(id, _)| id.clone()).collect();
    let vectors: Vec<Vec<f64>> = documents.iter().map(|(_, text)| embedder.embed(text)).collect();
    Box::new(move |query: &str| {
        let probe = embedder.embed_query(query);
        let mut scored: Vec<(&String, f64)> =
            ids.iter().zip(vectors.iter().map(|v| cosine(&probe, v))).collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.into_iter().take(DEPTH).map(|(id, _)| id.clone()).collect()
    })
}

fn score(ranking: &[String], relevant: &HashSet<String>) -> [f64; 3] {
    match ranking.iter().position(|d| relevant.contains(d)) {
        Some(first) => [f64::from(first == 0), f64::from(first < 5), 1.0 / (first as f64 + 1.0)],
        None => [0.0, 0.0, 0.0],
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RetrieverScore {
    pub name: String,
    #[serde(rename = "recall@1")]
    pub recall_at_1: f64,
    #[serde(rename = "recall@5")]
    pub recall_at_5: f64,
    pub mrr: f64,
    pub ms_per_query: f64,
    /// Recall@5 per kind of query.
    pub by_kind: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RetrievalReport {
    pub queries: usize,
    pub documents: usize,
    pub retrievers: Vec<RetrieverScore>,
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Recall@1, recall@5 and MRR per retriever, overall and per query kind (offline: the
/// built-in embedder only).
pub fn run_retrieval_benchmark(
    path: Option<&Path>,
    home: Option<&Path>,
    hash_dimensions: usize,
) -> Result<RetrievalReport, EvalError> {
    let text = dataset(path, home, "retrieval.yaml", RETRIEVAL_DATASET)?;
    let (documents, queries) = load_dataset(&text)?;
    let keyword = keyword_retriever(&documents, false)?;
    let concept = keyword_retriever(&documents, true)?;
    let hash = hash_retriever(&documents, HashingEmbedder::new(hash_dimensions));
    let fused = |a: &Retriever<'_>, b: &Retriever<'_>, query: &str| -> Vec<String> {
        reciprocal_rank_fusion(&[a(query), b(query)], 60).into_iter().map(|(k, _)| k).take(DEPTH).collect()
    };
    let retrievers: Vec<(&str, Retriever<'_>)> = vec![
        ("keyword", Box::new(|q: &str| keyword(q))),
        ("keyword+concepts", Box::new(|q: &str| concept(q))),
        ("hash", Box::new(|q: &str| hash(q))),
        ("hybrid:keyword+hash", Box::new(|q: &str| fused(&keyword, &hash, q))),
        // What runs with no provider.
        ("hybrid:local", Box::new(|q: &str| fused(&concept, &hash, q))),
    ];
    let kinds: Vec<String> = {
        let mut k: Vec<String> = queries.iter().map(|q| q.kind.clone()).collect();
        k.sort();
        k.dedup();
        k
    };
    let mut report =
        RetrievalReport { queries: queries.len(), documents: documents.len(), retrievers: Vec::new() };
    for (name, retrieve) in &retrievers {
        let started = std::time::Instant::now();
        let mut per_kind: BTreeMap<String, Vec<[f64; 3]>> =
            kinds.iter().map(|k| (k.clone(), Vec::new())).collect();
        for query in &queries {
            per_kind
                .entry(query.kind.clone())
                .or_default()
                .push(score(&retrieve(&query.text), &query.relevant));
        }
        let elapsed = started.elapsed().as_secs_f64() * 1000.0 / queries.len().max(1) as f64;
        let all: Vec<[f64; 3]> = per_kind.values().flatten().copied().collect();
        let mean = |scores: &[[f64; 3]], i: usize| {
            if scores.is_empty() {
                0.0
            } else {
                round3(scores.iter().map(|s| s[i]).sum::<f64>() / scores.len() as f64)
            }
        };
        report.retrievers.push(RetrieverScore {
            name: name.to_string(),
            recall_at_1: mean(&all, 0),
            recall_at_5: mean(&all, 1),
            mrr: mean(&all, 2),
            ms_per_query: (elapsed * 100.0).round() / 100.0,
            by_kind: per_kind.iter().map(|(k, s)| (k.clone(), mean(s, 1))).collect(),
        });
    }
    Ok(report)
}

/// The report as `clite-rust eval retrieval` prints it.
pub fn format_retrieval_report(report: &RetrievalReport) -> String {
    let mut lines =
        vec![format!("{} queries over {} documents (recall@5 per kind)\n", report.queries, report.documents)];
    let kinds: Vec<&String> =
        report.retrievers.first().map(|r| r.by_kind.keys().collect()).unwrap_or_default();
    lines.push(format!(
        "{:<34} {:>6} {:>6} {:>6} {:>6}  {}",
        "retriever",
        "R@1",
        "R@5",
        "MRR",
        "ms",
        kinds.iter().map(|k| format!("{k:>9}")).collect::<Vec<_>>().join("  ")
    ));
    for row in &report.retrievers {
        let cells: Vec<String> = kinds.iter().map(|k| format!("{:8.0}%", row.by_kind[*k] * 100.0)).collect();
        lines.push(format!(
            "{:<34} {:6.2} {:6.2} {:6.2} {:6.2}  {}",
            row.name,
            row.recall_at_1,
            row.recall_at_5,
            row.mrr,
            row.ms_per_query,
            cells.join("  ")
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_memory_scenario_passes() {
        let report = run_memory_benchmark(None, None).unwrap();
        assert_eq!(report.questions, 20);
        assert!(report.failures.is_empty(), "{}", format_memory_report(&report));
        assert_eq!(report.score, 1.0);
        assert!(format_memory_report(&report).starts_with("Memory over time: 20/20 (100.0%)"));
    }

    #[test]
    fn judge_catches_stale_and_invented_answers() {
        let q = Question {
            query: "x".into(),
            kind: "update".into(),
            expect: vec!["Bandung".into()],
            reject: vec!["Jakarta".into()],
            from: String::new(),
        };
        let stale =
            Context { text: "- Lives in Jakarta".into(), current: "Lives in Jakarta".into(), shown: 1 };
        assert_eq!(judge(&q, &stale), "missing: Bandung");
        let both = Context {
            text: "- Lives in Bandung\n- Lives in Jakarta".into(),
            current: "Lives in Bandung\nLives in Jakarta".into(),
            shown: 2,
        };
        assert_eq!(judge(&q, &both), "offered as current: Jakarta");
        let history = Context {
            text: "- Lives in Bandung (since 2026-03-01; before that: Lives in Jakarta)".into(),
            current: "Lives in Bandung".into(),
            shown: 1,
        };
        assert_eq!(judge(&q, &history), "");
        let abstain = Question {
            query: "x".into(),
            kind: "abstain".into(),
            expect: vec![],
            reject: vec![],
            from: String::new(),
        };
        assert!(judge(&abstain, &stale).contains("1 fact(s) offered"));
    }

    #[test]
    fn scenarios_are_checked() {
        assert!(
            load_scenario("steps: []\nquestions: []").unwrap_err().0.contains("needs steps and questions")
        );
        let bad_ref = "steps:\n  - at: 2026-01-01\n    facts:\n      - {op: end, of: nowhere}\nquestions:\n  - {query: q}\n";
        let (steps, _) = load_scenario(bad_ref).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let vault = MemoryVault::open(&dir.path().join("v.sqlite3"), 256).unwrap();
        assert!(replay(&vault, &steps).unwrap_err().0.contains("unknown ref \"nowhere\""));
        let bad_date = "steps:\n  - at: soon\n    facts: []\nquestions:\n  - {query: q}\n";
        let (steps, _) = load_scenario(bad_date).unwrap();
        assert!(replay(&vault, &steps).unwrap_err().0.contains("YYYY-MM-DD"));
    }

    #[test]
    fn a_home_dataset_replaces_the_bundled_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("evals")).unwrap();
        std::fs::write(
            dir.path().join("evals/memory.yaml"),
            "steps:\n  - at: 2026-01-01\n    facts:\n      - {op: add, text: \"The user's dog is called Bento.\", origin: user_said}\n\
             questions:\n  - {query: \"what is my dog called\", kind: multi_session, expect: [Bento]}\n  - {query: \"what is my blood type\", kind: abstain}\n",
        )
        .unwrap();
        let report = run_memory_benchmark(None, Some(dir.path())).unwrap();
        assert_eq!((report.questions, report.passed), (2, 2), "{}", format_memory_report(&report));
    }

    #[test]
    fn a_fact_offered_as_current_after_it_changed_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let scenario = dir.path().join("m.yaml");
        std::fs::write(
            &scenario,
            "steps:\n  - at: 2026-01-01\n    facts:\n      - {op: add, ref: home, text: \"The user lives in Jakarta.\", origin: user_said}\n\
             \x20 - at: 2026-02-01\n    facts:\n      - {op: add, text: \"The user lives in Bandung.\", origin: user_said}\n\
             questions:\n  - {query: \"where do I live\", kind: update, expect: [Bandung], reject: [Jakarta]}\n\
             \x20 - {query: \"what is my blood type\", kind: abstain}\n",
        )
        .unwrap();
        let report = run_memory_benchmark(Some(&scenario), None).unwrap();
        let kinds: Vec<&str> = report.failures.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(kinds, vec!["update"], "{}", format_memory_report(&report));
        assert!(report.failures[0].why.contains("offered as current: Jakarta"));
        let bundled = run_memory_benchmark(None, None).unwrap();
        let kinds: Vec<&String> = bundled.by_kind.keys().collect();
        assert_eq!(
            kinds,
            vec!["abstain", "ended", "links", "multi_hop", "multi_session", "origin", "temporal", "update"]
        );
    }

    #[test]
    fn retrieval_benchmark_scores_every_retriever() {
        let report = run_retrieval_benchmark(None, None, 256).unwrap();
        assert!(report.queries > 10 && report.documents == 24);
        let names: Vec<&str> = report.retrievers.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["keyword", "keyword+concepts", "hash", "hybrid:keyword+hash", "hybrid:local"]);
        let get = |name: &str| report.retrievers.iter().find(|r| r.name == name).unwrap().clone();
        assert!(get("hybrid:local").recall_at_5 >= get("keyword").recall_at_5);
        assert!(get("keyword+concepts").by_kind["crosslang"] >= get("keyword").by_kind["crosslang"]);
        assert!(report.retrievers.iter().all(|r| (0.0..=1.0).contains(&r.mrr)));
        let text = format_retrieval_report(&report);
        assert!(text.contains("hybrid:local"));
        assert!(load_dataset("documents: [{id: a, text: x}]\nqueries: [{query: q, relevant: [b]}]").is_err());
    }
}
