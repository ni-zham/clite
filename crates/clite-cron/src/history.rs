//! Persistent cron execution history and the retryable delivery queue (port of
//! `cron/history.py`): `<home>/cron/history.json` holding `{"runs": [...], "deliveries": [...]}`.

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::write_json;

pub const MAX_RUNS: usize = 1000;

/// Completed runs, and outputs waiting to be delivered again.
#[derive(Debug, Clone)]
pub struct CronHistory {
    pub directory: PathBuf,
    pub path: PathBuf,
}

#[derive(Default)]
struct Data {
    runs: Vec<Value>,
    deliveries: Vec<Value>,
}

impl CronHistory {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        CronHistory { path: directory.join("history.json"), directory }
    }

    fn lock(&self) -> std::io::Result<clite_state::FileLock> {
        clite_state::FileLock::acquire(&self.directory.join(".history.lock"))
    }

    fn load(&self) -> Data {
        let value: Value = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        let list = |key: &str| value.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        Data { runs: list("runs"), deliveries: list("deliveries") }
    }

    fn save(&self, data: &Data) {
        if let Err(e) = write_json(&self.path, &json!({"runs": data.runs, "deliveries": data.deliveries})) {
            tracing::warn!("could not write {}: {e}", self.path.display());
        }
    }

    /// Append one run record (the file keeps the last [`MAX_RUNS`]).
    pub fn record(&self, entry: Value) -> Value {
        match self.lock() {
            Ok(_lock) => {
                let mut data = self.load();
                data.runs.push(entry.clone());
                let excess = data.runs.len().saturating_sub(MAX_RUNS);
                data.runs.drain(..excess);
                self.save(&data);
            }
            Err(e) => tracing::warn!("cron history not recorded: {e}"),
        }
        entry
    }

    /// The runs of jobs whose id starts with `job_id` (all when `None` or empty).
    pub fn list(&self, job_id: Option<&str>) -> Vec<Value> {
        let runs = self.load().runs;
        match job_id.filter(|j| !j.is_empty()) {
            Some(prefix) => runs
                .into_iter()
                .filter(|r| r.get("job_id").and_then(Value::as_str).unwrap_or("").starts_with(prefix))
                .collect(),
            None => runs,
        }
    }

    /// Outputs waiting for another delivery attempt.
    pub fn pending_deliveries(&self) -> Vec<Value> {
        self.load().deliveries
    }

    pub fn enqueue_delivery(&self, job: &Value, target: &str, text: &str, error: &str, now: f64) {
        let Ok(_lock) = self.lock() else { return };
        let mut data = self.load();
        data.deliveries.push(json!({
            "id": uuid::Uuid::new_v4().simple().to_string(),
            "job": job,
            "target": target,
            "text": text,
            "attempts": 1,
            "last_error": error,
            "queued_at": now,
        }));
        self.save(&data);
    }

    /// Retry every pending send once; drop entries that reach `max_attempts`. The sends
    /// happen outside the lock, and the queue is reconciled by entry id afterwards, so entries
    /// queued meanwhile are kept untouched. Returns how many were delivered.
    pub async fn retry_deliveries<F, Fut>(&self, mut deliver: F, max_attempts: u64) -> usize
    where
        F: FnMut(Value, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let pending = match self.lock() {
            Ok(_lock) => self.load().deliveries,
            Err(_) => return 0,
        };
        if pending.is_empty() {
            return 0;
        }
        let mut succeeded = std::collections::HashSet::new();
        let mut failed = std::collections::HashMap::new();
        for entry in pending {
            let id = entry.get("id").map(|v| v.to_string()).unwrap_or_default();
            let mut job = entry.get("job").cloned().unwrap_or_else(|| json!({}));
            if let Value::Object(map) = &mut job {
                map.insert("deliver".into(), entry.get("target").cloned().unwrap_or(Value::Null));
            }
            let text = entry.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            match deliver(job, text).await {
                Ok(()) => {
                    succeeded.insert(id);
                }
                Err(e) => {
                    failed.insert(id, e);
                }
            }
        }
        let Ok(_lock) = self.lock() else { return succeeded.len() };
        let mut data = self.load();
        let mut keep = Vec::new();
        for mut entry in data.deliveries {
            let id = entry.get("id").map(|v| v.to_string()).unwrap_or_default();
            if succeeded.contains(&id) {
                continue;
            }
            if let Some(error) = failed.get(&id) {
                let attempts = entry.get("attempts").and_then(Value::as_u64).unwrap_or(0) + 1;
                entry["attempts"] = json!(attempts);
                entry["last_error"] = json!(error);
                if attempts >= max_attempts {
                    continue;
                }
            }
            keep.push(entry);
        }
        data.deliveries = keep;
        self.save(&data);
        succeeded.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_bounded_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let history = CronHistory::new(dir.path());
        let id = |n: usize| if n.is_multiple_of(2) { "aaaa1111" } else { "bbbb2222" };
        let runs: Vec<Value> = (0..MAX_RUNS).map(|n| json!({"job_id": id(n), "n": n})).collect();
        write_json(&history.path, &json!({"runs": runs, "deliveries": []})).unwrap();
        for n in MAX_RUNS..(MAX_RUNS + 5) {
            history.record(json!({"job_id": id(n), "n": n}));
        }
        let all = history.list(None);
        assert_eq!(all.len(), MAX_RUNS);
        assert_eq!(all[0]["n"], 5);
        assert!(history.list(Some("aaaa")).iter().all(|r| r["job_id"] == "aaaa1111"));
    }

    #[tokio::test]
    async fn deliveries_are_retried_then_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let history = CronHistory::new(dir.path());
        history.enqueue_delivery(&json!({"id": "j1", "deliver": "local"}), "telegram:1", "one", "down", 0.0);
        history.enqueue_delivery(&json!({"id": "j2"}), "telegram:2", "two", "down", 0.0);
        let sent = history
            .retry_deliveries(
                |job, text| async move {
                    if job["id"] == "j1" {
                        assert_eq!((job["deliver"].as_str(), text.as_str()), (Some("telegram:1"), "one"));
                        Ok(())
                    } else {
                        Err("still down".to_string())
                    }
                },
                3,
            )
            .await;
        assert_eq!(sent, 1);
        let left = history.pending_deliveries();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0]["attempts"].as_u64(), left[0]["last_error"].as_str()),
            (Some(2), Some("still down"))
        );
        history.retry_deliveries(|_, _| async { Err("no".to_string()) }, 3).await;
        assert!(history.pending_deliveries().is_empty(), "dropped at the third attempt");
    }
}
