//! Standing queries: things the user asked C-lite to keep an eye on ("kabari kalau ada kabar
//! soal tender gudang"). Each new piece of information is compared with every watch by meaning
//! (the built-in hashing embedder, best matching passage); a close match becomes a hit, and an
//! unraised hit is a topic for the initiative ([`crate::initiative`]), so C-lite brings it up
//! by itself, still within the initiative's limits.
//!
//! What is compared: memory items learned or changed since the last scan (facts, episodes,
//! open loops: what conversations taught it), and tasks queued or finished since then (files
//! dropped in the inbox, what plugin discoverers bring in, the results of autonomous runs).
//!
//! Stored in `<autonomy>/watches.json`. Added and removed by the user (`clite-rust cron watch`,
//! or the agent's `agent_task` tool with `watch_add` / `watch_list` / `watch_remove`).

use std::path::PathBuf;

use clite_providers::embeddings::{HashingEmbedder, cosine};
use serde_json::{Map, Value, json};

use crate::answers::Autonomy;
use crate::tasks::{clip, num, text};

/// How close a passage must be to a watch's words to count, by default.
pub const DEFAULT_THRESHOLD: f64 = 0.45;
pub const MAX_WATCHES: usize = 50;
const HITS_KEPT: usize = 20;
const DIMENSIONS: usize = 1024;
/// A hit older than this is no longer news.
pub const HIT_FRESH_SECONDS: f64 = 7.0 * 86400.0;

/// One passage that matched a watch.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub watch_id: String,
    pub query: String,
    /// Where it came from (`memory:<id>`, `task:<id>`).
    pub source: String,
    pub passage: String,
    pub score: f64,
    pub at: f64,
}

#[derive(Debug, Clone)]
pub struct WatchStore {
    pub directory: PathBuf,
}

fn field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn number(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Split `text` into passages a short query can match: lines, and long lines in sentences.
fn passages(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.chars().count() <= 240 {
            out.push(line.to_string());
            continue;
        }
        let mut current = String::new();
        for piece in line.split_inclusive(['.', '!', '?', ';']) {
            if current.chars().count() + piece.chars().count() > 240 && !current.is_empty() {
                out.push(std::mem::take(&mut current).trim().to_string());
            }
            current.push_str(piece);
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_string());
        }
    }
    out
}

/// How well `text` matches `query`, and the passage that matched best.
pub fn best_match(embedder: &HashingEmbedder, query: &str, text: &str) -> Option<(f64, String)> {
    let q = embedder.embed(query);
    passages(text)
        .into_iter()
        .map(|p| (cosine(&q, &embedder.embed(&p)), p))
        .max_by(|a, b| a.0.total_cmp(&b.0))
}

impl WatchStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        WatchStore { directory: directory.into() }
    }

    pub fn for_home(home: &Autonomy) -> Self {
        WatchStore::new(&home.queue.directory)
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join("watches.json")
    }

    pub fn read(&self) -> Map<String, Value> {
        let mut data = std::fs::read_to_string(self.path())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if !data.get("watches").is_some_and(Value::is_array) {
            data.insert("watches".into(), json!([]));
        }
        data
    }

    fn change<T>(&self, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
        std::fs::create_dir_all(&self.directory).ok()?;
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".watches.lock")).ok()?;
        let mut data = self.read();
        let out = f(&mut data);
        let bytes = serde_json::to_vec_pretty(&data).ok()?;
        clite_core::io::atomic_write(&self.path(), &bytes).ok()?;
        Some(out)
    }

    pub fn list(&self) -> Vec<Value> {
        self.read()["watches"].as_array().cloned().unwrap_or_default()
    }

    /// Keep an eye on `query`. Returns the new watch, or why not.
    pub fn add(&self, query: &str, threshold: Option<f64>, now: f64) -> Result<Value, String> {
        let query = query.trim();
        if query.chars().count() < 3 {
            return Err("a watch needs a few words to look for".into());
        }
        let threshold = threshold.unwrap_or(DEFAULT_THRESHOLD).clamp(0.1, 0.95);
        self.change(|data| {
            let watches = data["watches"].as_array_mut().unwrap();
            if watches.len() >= MAX_WATCHES {
                return Err(format!("at most {MAX_WATCHES} watches; remove one first"));
            }
            if let Some(same) = watches.iter().find(|w| field(w, "query").eq_ignore_ascii_case(query)) {
                return Ok(same.clone());
            }
            let watch = json!({
                "id": uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
                "query": clip(query, 300),
                "threshold": threshold,
                "created_at": now,
                "hits": [],
            });
            watches.push(watch.clone());
            Ok(watch)
        })
        .unwrap_or_else(|| Err("the watch list could not be written".into()))
    }

    /// Stop watching; whether a watch was removed.
    pub fn remove(&self, id: &str) -> bool {
        self.change(|data| {
            let watches = data["watches"].as_array_mut().unwrap();
            let before = watches.len();
            watches.retain(|w| field(w, "id") != id);
            before != watches.len()
        })
        .unwrap_or(false)
    }

    /// Compare what is new since the last scan with every watch; store and return the new hits.
    /// The first scan of a home only sets the mark, so old material does not flood in.
    pub fn scan(&self, home: &Autonomy, now: f64) -> Vec<Hit> {
        let data = self.read();
        let watches = data["watches"].as_array().cloned().unwrap_or_default();
        let since = data.get("scanned_until").and_then(Value::as_f64);
        let mark = |data: &mut Map<String, Value>| {
            data.insert("scanned_until".into(), json!(now));
        };
        let Some(since) = since.filter(|_| !watches.is_empty()) else {
            self.change(mark);
            return Vec::new();
        };
        let fresh = fresh_material(home, since, now);
        let embedder = HashingEmbedder::new(DIMENSIONS);
        let mut hits = Vec::new();
        for watch in &watches {
            let query = field(watch, "query");
            let threshold = watch.get("threshold").and_then(Value::as_f64).unwrap_or(DEFAULT_THRESHOLD);
            let seen: Vec<String> =
                watch["hits"].as_array().into_iter().flatten().map(|h| field(h, "source")).collect();
            for (source, body) in &fresh {
                if seen.contains(source) {
                    continue;
                }
                if let Some((score, passage)) = best_match(&embedder, &query, body)
                    && score >= threshold
                {
                    hits.push(Hit {
                        watch_id: field(watch, "id"),
                        query: query.clone(),
                        source: source.clone(),
                        passage: clip(&passage, 300),
                        score,
                        at: now,
                    });
                }
            }
        }
        self.change(|data| {
            mark(data);
            for watch in data["watches"].as_array_mut().unwrap() {
                let id = field(watch, "id");
                let list = watch["hits"].as_array_mut().unwrap();
                for hit in hits.iter().filter(|h| h.watch_id == id) {
                    list.push(json!({"source": hit.source, "passage": hit.passage,
                                     "score": (hit.score * 1000.0).round() / 1000.0, "at": hit.at}));
                }
                let skip = list.len().saturating_sub(HITS_KEPT);
                list.drain(..skip);
            }
        });
        hits
    }

    /// Hits of the last week, newest first.
    pub fn recent_hits(&self, now: f64) -> Vec<Hit> {
        let mut out: Vec<Hit> = self
            .list()
            .iter()
            .flat_map(|w| {
                let (id, query) = (field(w, "id"), field(w, "query"));
                w["hits"].as_array().cloned().unwrap_or_default().into_iter().map(move |h| Hit {
                    watch_id: id.clone(),
                    query: query.clone(),
                    source: field(&h, "source"),
                    passage: field(&h, "passage"),
                    score: number(&h, "score"),
                    at: number(&h, "at"),
                })
            })
            .filter(|h| now - h.at < HIT_FRESH_SECONDS)
            .collect();
        out.sort_by(|a, b| b.at.total_cmp(&a.at));
        out
    }
}

/// `(source, text)` of everything new since `since`.
fn fresh_material(home: &Autonomy, since: f64, now: f64) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(memory) = home.memory() {
        for item in memory.items(&["fact", "episode", "open_loop"], 200, now) {
            if item.changed_at() > since {
                out.push((format!("memory:{}", item.id), item.text));
            }
        }
    }
    for task in home.queue.list(None) {
        if num(&task, "created_at") > since || num(&task, "finished_at") > since {
            let result = match task.get("result") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let body = [text(&task, "title"), text(&task, "prompt"), clip(&result, 4000)]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            out.push((format!("task:{}", text(&task, "id")), body));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;
    use crate::tasks::NewTask;

    const NOW: f64 = 1_795_600_800.0;

    fn home() -> (tempfile::TempDir, Autonomy) {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(dir.path().join("autonomy"), Limits::default());
        (dir, home)
    }

    #[test]
    fn related_words_match_and_unrelated_ones_do_not() {
        let e = HashingEmbedder::new(DIMENSIONS);
        let query = "tender gudang Cikarang";
        let near =
            best_match(&e, query, "Kabar baru: tender gudang di Cikarang dibuka minggu depan.").unwrap();
        let far = best_match(&e, query, "Resep nasi goreng dengan telur dan kecap manis.").unwrap();
        assert!(near.0 >= DEFAULT_THRESHOLD, "{near:?}");
        assert!(far.0 < DEFAULT_THRESHOLD, "{far:?}");
    }

    #[test]
    fn a_long_text_is_matched_by_its_best_passage() {
        let e = HashingEmbedder::new(DIMENSIONS);
        let filler = "Laporan harian mesin produksi berjalan normal tanpa gangguan. ".repeat(20);
        let body = format!("{filler}\nHarga resin PLA naik 15 persen mulai bulan depan.");
        let (score, passage) = best_match(&e, "harga resin PLA", &body).unwrap();
        assert!(score >= DEFAULT_THRESHOLD, "{score}");
        assert!(passage.contains("resin"));
    }

    #[test]
    fn watches_are_added_once_listed_and_removed() {
        let (_d, home) = home();
        let store = WatchStore::for_home(&home);
        let w = store.add("harga resin PLA", None, NOW).unwrap();
        assert_eq!(store.add("Harga resin PLA", None, NOW).unwrap()["id"], w["id"]);
        assert!(store.add("x", None, NOW).is_err());
        assert_eq!(store.list().len(), 1);
        assert!(store.remove(&field(&w, "id")));
        assert!(store.list().is_empty());
    }

    #[test]
    fn new_tasks_that_match_become_hits_once() {
        let (_d, home) = home();
        let store = WatchStore::for_home(&home);
        store.add("harga resin PLA", None, NOW).unwrap();
        assert!(store.scan(&home, NOW).is_empty(), "the first scan only sets the mark");
        let mut t = NewTask::new("Email pemasok");
        t.prompt = "Pemasok: harga resin PLA naik 15 persen mulai Januari.".into();
        home.queue.add(t, NOW + 10.0).unwrap();
        home.queue.add(NewTask::new("Cek backup server"), NOW + 11.0).unwrap();
        let hits = store.scan(&home, NOW + 20.0);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].passage.contains("resin"));
        assert!(store.scan(&home, NOW + 30.0).is_empty(), "the same source is not a new hit");
        assert_eq!(store.recent_hits(NOW + 40.0).len(), 1);
        assert!(store.recent_hits(NOW + HIT_FRESH_SECONDS + 60.0).is_empty());
    }
}
