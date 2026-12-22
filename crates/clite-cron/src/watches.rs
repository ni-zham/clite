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
use crate::{items, keep_last, list_mut};

/// How close a passage must be to a watch's words to count, by default.
pub const DEFAULT_THRESHOLD: f64 = 0.45;
pub const MAX_WATCHES: usize = 50;
const HITS_KEPT: usize = 20;
const DIMENSIONS: usize = 1024;
/// A memory item carries the time the work on it began, and is written when that ends: a scan
/// looks this far back again for what it could not see yet.
const LOOK_BACK_SECONDS: f64 = 3600.0;
const LOCK: &str = ".watches.lock";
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

    fn read(&self) -> Map<String, Value> {
        crate::load(&self.path())
    }

    fn change<T>(&self, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
        crate::try_change(&self.path(), LOCK, f)
    }

    pub fn list(&self) -> Vec<Value> {
        items(&self.read(), "watches").to_vec()
    }

    /// Keep an eye on `query`. Returns the new watch, or why not.
    pub fn add(&self, query: &str, threshold: Option<f64>, now: f64) -> Result<Value, String> {
        let query = query.trim();
        if query.chars().count() < 3 {
            return Err("a watch needs a few words to look for".into());
        }
        let threshold = threshold.unwrap_or(DEFAULT_THRESHOLD).clamp(0.1, 0.95);
        self.change(|data| {
            let watches = list_mut(data, "watches");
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
            let watches = list_mut(data, "watches");
            let before = watches.len();
            watches.retain(|w| field(w, "id") != id);
            before != watches.len()
        })
        .unwrap_or(false)
    }

    /// Compare what is new since the last scan with every watch; store and return the new hits.
    /// What was there before a watch was added is not news to it.
    pub fn scan(&self, home: &Autonomy, now: f64) -> Vec<Hit> {
        let data = self.read();
        let watches = items(&data, "watches");
        if watches.is_empty() {
            return Vec::new();
        }
        let scanned = data.get("scanned_until").and_then(Value::as_f64).unwrap_or(0.0);
        let fresh = fresh_material(home, scanned - LOOK_BACK_SECONDS, now);
        let embedder = HashingEmbedder::new(DIMENSIONS);
        let mut found = Vec::new();
        for watch in watches {
            let query = field(watch, "query");
            let threshold = watch.get("threshold").and_then(Value::as_f64).unwrap_or(DEFAULT_THRESHOLD);
            for material in fresh.iter().filter(|m| m.at > number(watch, "created_at")) {
                if has_hit(watch, &material.source) {
                    continue;
                }
                if let Some((score, passage)) = best_match(&embedder, &query, &material.text)
                    && score >= threshold
                {
                    found.push(Hit {
                        watch_id: field(watch, "id"),
                        query: query.clone(),
                        source: material.source.clone(),
                        passage: clip(&passage, 300),
                        score,
                        at: now,
                    });
                }
            }
        }
        let added = self.change(|data| {
            data.insert("scanned_until".into(), json!(now.max(scanned)));
            for watch in list_mut(data, "watches") {
                // Another process may have found it meanwhile: then it is not new.
                found.retain(|hit| hit.watch_id != field(watch, "id") || !has_hit(watch, &hit.source));
                let new = found.iter().filter(|hit| hit.watch_id == field(watch, "id"));
                let new: Vec<Value> = new
                    .map(|hit| {
                        json!({"source": hit.source, "passage": hit.passage,
                               "score": (hit.score * 1000.0).round() / 1000.0, "at": hit.at})
                    })
                    .collect();
                if let Some(watch) = watch.as_object_mut().filter(|_| !new.is_empty()) {
                    let hits = list_mut(watch, "hits");
                    hits.extend(new);
                    keep_last(hits, HITS_KEPT);
                }
            }
            found
        });
        added.unwrap_or_default()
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

/// Something new a watch may be about.
struct Material {
    /// `memory:<id>` or `task:<id>`.
    source: String,
    text: String,
    at: f64,
}

fn has_hit(watch: &Value, source: &str) -> bool {
    watch
        .get("hits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|hit| field(hit, "source") == source)
}

/// Everything new since `since`.
fn fresh_material(home: &Autonomy, since: f64, now: f64) -> Vec<Material> {
    let mut out = Vec::new();
    if let Some(memory) = home.memory() {
        for item in memory.items(&["fact", "episode", "open_loop"], 200, now) {
            let at = item.changed_at();
            if at > since {
                out.push(Material { source: format!("memory:{}", item.id), text: item.text, at });
            }
        }
    }
    for task in home.queue.list(None) {
        let at = num(&task, "created_at").max(num(&task, "finished_at"));
        if at > since {
            let result = task.get("result").and_then(Value::as_str).unwrap_or("");
            let body = [text(&task, "title"), text(&task, "prompt"), clip(result, 4000)]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            out.push(Material { source: format!("task:{}", text(&task, "id")), text: body, at });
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
        let mut old = NewTask::new("Email lama");
        old.prompt = "Pemasok: harga resin PLA turun 5 persen.".into();
        home.queue.add(old, NOW - 10.0).unwrap();
        assert!(store.scan(&home, NOW).is_empty(), "it was there before the watch");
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

    #[test]
    fn what_was_begun_before_a_scan_and_written_after_it_is_still_found() {
        let (_d, home) = home();
        let store = WatchStore::for_home(&home);
        store.add("harga resin PLA", None, NOW).unwrap();
        store.scan(&home, NOW + 100.0);
        // Its time is that of the start of the work, before the scan.
        home.queue.add(NewTask::new("Harga resin PLA naik lagi"), NOW + 50.0).unwrap();
        assert_eq!(store.scan(&home, NOW + 200.0).len(), 1);
        assert!(store.scan(&home, NOW + 300.0).is_empty());
    }

    #[test]
    fn two_processes_that_scan_at_once_keep_a_hit_once() {
        let (_d, home) = home();
        let store = WatchStore::for_home(&home);
        store.add("harga resin PLA", None, NOW).unwrap();
        home.queue.add(NewTask::new("Harga resin PLA naik"), NOW + 1.0).unwrap();
        let found: usize = std::thread::scope(|scope| {
            let scans: Vec<_> = (0..4).map(|_| scope.spawn(|| store.scan(&home, NOW + 2.0).len())).collect();
            scans.into_iter().map(|scan| scan.join().unwrap()).sum()
        });
        assert_eq!((found, store.recent_hits(NOW + 3.0).len()), (1, 1));
    }
}
