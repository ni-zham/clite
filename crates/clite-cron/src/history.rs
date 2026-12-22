//! Persistent cron execution history and the retryable delivery queue (port of
//! `cron/history.py`): `<home>/cron/history.json` holding `{"runs": [...], "deliveries": [...]}`.

use std::path::PathBuf;

use clite_core::InstanceLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::keep_last;

pub const MAX_RUNS: usize = 1000;
const LOCK: &str = ".history.lock";

/// Completed runs, and outputs waiting to be delivered again.
#[derive(Debug, Clone)]
pub struct CronHistory {
    pub directory: PathBuf,
    pub path: PathBuf,
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    runs: Vec<Value>,
    #[serde(default)]
    deliveries: Vec<Value>,
}

impl CronHistory {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        CronHistory { path: directory.join("history.json"), directory }
    }

    fn change<R>(&self, f: impl FnOnce(&mut Data) -> R) -> Option<R> {
        crate::try_change(&self.path, LOCK, f)
    }

    /// Append one run record (the file keeps the last [`MAX_RUNS`]).
    pub fn record(&self, entry: Value) {
        self.change(|data| {
            data.runs.push(entry);
            keep_last(&mut data.runs, MAX_RUNS);
        });
    }

    /// The runs of jobs whose id starts with `job_id` (all when `None` or empty).
    pub fn list(&self, job_id: Option<&str>) -> Vec<Value> {
        let runs = crate::load::<Data>(&self.path).runs;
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
        crate::load::<Data>(&self.path).deliveries
    }

    pub fn enqueue_delivery(&self, job: &Value, target: &str, text: &str, error: &str, now: f64) {
        self.change(|data| {
            data.deliveries.push(json!({
                "id": uuid::Uuid::new_v4().simple().to_string(),
                "job": job,
                "target": target,
                "text": text,
                "attempts": 1,
                "last_error": error,
                "queued_at": now,
            }));
        });
    }

    /// Send every waiting output once more; one that has had `max_attempts` is given up. One
    /// process at a time does this. Each attempt is noted before it is made and settled right
    /// after it, so that a restart in between can repeat one message, and not all of them for ever.
    /// Returns how many were delivered.
    pub async fn retry_deliveries<F, Fut>(
        &self,
        mut deliver: F,
        max_attempts: u64,
        stop: &CancellationToken,
    ) -> usize
    where
        F: FnMut(Value, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        if self.pending_deliveries().is_empty() {
            return 0;
        }
        let _turn = match InstanceLock::try_acquire(&self.directory.join(".deliveries.lock")) {
            Ok(Some(turn)) => turn,
            Ok(None) => return 0, // another process sends them
            Err(e) => {
                tracing::warn!("no output is delivered again: {e}");
                return 0;
            }
        };
        let mut delivered = 0;
        for entry in self.pending_deliveries() {
            if stop.is_cancelled() {
                break;
            }
            let attempts = entry.get("attempts").and_then(Value::as_u64).unwrap_or(0) + 1;
            let this = |data: &Data| data.deliveries.iter().position(|e| e.get("id") == entry.get("id"));
            let noted =
                self.change(|data| this(data).map(|i| data.deliveries[i]["attempts"] = json!(attempts)));
            match noted {
                Some(Some(())) => {}
                Some(None) => continue, // no longer there
                None => break,          // what is sent now could not be taken off the list
            }
            let mut job = entry.get("job").cloned().unwrap_or_else(|| json!({}));
            if let Value::Object(map) = &mut job {
                map.insert("deliver".into(), entry.get("target").cloned().unwrap_or(Value::Null));
            }
            let text = entry.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let sent = deliver(job, text).await;
            delivered += usize::from(sent.is_ok());
            self.change(|data| {
                let Some(i) = this(data) else { return };
                match &sent {
                    Err(error) if attempts < max_attempts => data.deliveries[i]["last_error"] = json!(error),
                    Err(error) => {
                        tracing::warn!("an output is given up after {attempts} attempts: {error}");
                        data.deliveries.remove(i);
                    }
                    Ok(()) => drop(data.deliveries.remove(i)),
                }
            });
        }
        delivered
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
        crate::write_json(&history.path, &json!({"runs": runs, "deliveries": []})).unwrap();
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
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(sent, 1);
        let left = history.pending_deliveries();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0]["attempts"].as_u64(), left[0]["last_error"].as_str()),
            (Some(2), Some("still down"))
        );
        let down = |_, _| async { Err("no".to_string()) };
        history.retry_deliveries(down, 3, &CancellationToken::new()).await;
        assert!(history.pending_deliveries().is_empty(), "dropped at the third attempt");
    }

    #[tokio::test]
    async fn one_process_at_a_time_delivers_again_and_a_stop_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let history = CronHistory::new(dir.path());
        for n in 0..3 {
            history.enqueue_delivery(&json!({"id": n}), "telegram:1", "text", "down", 0.0);
        }
        let stop = CancellationToken::new();
        let sent = std::sync::atomic::AtomicUsize::new(0);
        let send = |_, _| async {
            sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            stop.cancel();
            Ok(())
        };
        // Both find the same three, and one of them sends.
        let both = tokio::join!(
            history.retry_deliveries(send, 3, &stop),
            history.retry_deliveries(|_, _| async { panic!("sent twice") }, 3, &stop)
        );
        assert_eq!((both, sent.load(std::sync::atomic::Ordering::SeqCst)), ((1, 0), 1));
        // What was sent is off the list, although the round did not get to its end.
        assert_eq!(history.pending_deliveries().len(), 2);
    }

    #[tokio::test]
    async fn a_send_that_was_cut_short_is_repeated_a_few_times_at_most() {
        let dir = tempfile::tempdir().unwrap();
        let history = CronHistory::new(dir.path());
        history.enqueue_delivery(&json!({"id": "j"}), "telegram:1", "text", "down", 0.0);
        let stop = CancellationToken::new();
        for expected in [2, 3] {
            // The process ends in the middle of the send.
            let hang = |_, _| std::future::pending::<Result<(), String>>();
            let round = history.retry_deliveries(hang, 3, &stop);
            assert!(tokio::time::timeout(std::time::Duration::from_millis(20), round).await.is_err());
            assert_eq!(history.pending_deliveries()[0]["attempts"], expected);
        }
        history.retry_deliveries(|_, _| async { Err("down".to_string()) }, 3, &stop).await;
        assert!(history.pending_deliveries().is_empty());
    }
}
