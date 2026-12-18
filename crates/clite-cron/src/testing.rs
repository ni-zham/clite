//! Helpers shared by the crate's tests.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::scheduler::{SideModel, SideReply};

/// Answers each call with the next scripted text and keeps the prompts.
pub struct Scripted {
    pub answers: Mutex<Vec<String>>,
    pub prompts: Mutex<Vec<(String, String)>>,
}

impl Scripted {
    pub fn new(answers: &[&str]) -> Self {
        Scripted {
            answers: Mutex::new(answers.iter().rev().map(|a| a.to_string()).collect()),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl SideModel for Scripted {
    async fn complete(&self, task: &str, prompt: &str, _max: u64, _t: f64) -> anyhow::Result<SideReply> {
        self.prompts.lock().unwrap().push((task.into(), prompt.into()));
        match self.answers.lock().unwrap().pop() {
            Some(text) => Ok(SideReply { text, tokens: 50, cost_usd: 0.001 }),
            None => anyhow::bail!("no answer scripted"),
        }
    }
}

/// A memory vault in memory: items found by word similarity, every write kept.
#[derive(Debug, Default)]
pub struct FakeMemory {
    pub items: Mutex<Vec<crate::memory::MemoryItem>>,
    pub added: Mutex<Vec<crate::memory::NewMemory>>,
    /// What [`crate::memory::CronMemory::changed_facts`] answers.
    pub changed: Mutex<Vec<(crate::memory::MemoryItem, crate::memory::MemoryItem)>>,
    /// Refuse every write.
    pub refuse: bool,
}

impl FakeMemory {
    pub fn push(&self, kind: &str, text: &str, confidence: f64, at: f64) -> i64 {
        let mut items = self.items.lock().unwrap();
        let id = items.len() as i64 + 1;
        items.push(crate::memory::MemoryItem {
            id,
            kind: kind.into(),
            text: text.into(),
            confidence,
            created_at: at,
            updated_at: at,
            ..Default::default()
        });
        id
    }

    fn labelled(item: &crate::memory::MemoryItem) -> crate::memory::MemoryItem {
        let label = if item.kind == "lesson" && item.confidence < 0.5 {
            " (hypothesis: did not hold up in recent tasks)"
        } else {
            ""
        };
        crate::memory::MemoryItem { label: label.into(), ..item.clone() }
    }
}

impl crate::memory::CronMemory for FakeMemory {
    fn changed_facts(
        &self,
        _since: f64,
        limit: usize,
        _now: f64,
    ) -> Vec<(crate::memory::MemoryItem, crate::memory::MemoryItem)> {
        self.changed.lock().unwrap().iter().take(limit).cloned().collect()
    }

    fn search(&self, query: &str, kinds: &[&str], limit: usize, _now: f64) -> Vec<crate::memory::MemoryItem> {
        use clite_providers::embeddings::{HashingEmbedder, cosine};
        let embedder = HashingEmbedder::new(256);
        let wanted = embedder.embed_query(query);
        let mut scored: Vec<(f64, crate::memory::MemoryItem)> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|i| kinds.is_empty() || kinds.contains(&i.kind.as_str()))
            .map(|i| (cosine(&wanted, &embedder.embed(&i.text)), Self::labelled(i)))
            .filter(|(score, _)| *score >= 0.2)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().take(limit).map(|(_, i)| i).collect()
    }

    fn items(&self, kinds: &[&str], limit: usize, _now: f64) -> Vec<crate::memory::MemoryItem> {
        let mut found: Vec<_> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|i| kinds.is_empty() || kinds.contains(&i.kind.as_str()))
            .map(Self::labelled)
            .collect();
        found.sort_by(|a, b| b.changed_at().total_cmp(&a.changed_at()));
        found.truncate(limit);
        found
    }

    fn stale_facts(
        &self,
        min_uses: i64,
        older_than_days: f64,
        limit: usize,
        now: f64,
    ) -> Vec<crate::memory::MemoryItem> {
        let cutoff = now - older_than_days * 86400.0;
        let mut found: Vec<_> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.kind == "fact" && i.use_count >= min_uses && i.changed_at() < cutoff)
            .map(Self::labelled)
            .collect();
        found.truncate(limit);
        found
    }

    fn add(&self, item: crate::memory::NewMemory) -> Option<i64> {
        if self.refuse {
            return None;
        }
        let id = self.push(&item.kind, &item.text, item.confidence, item.at);
        if let Some(last) = self.items.lock().unwrap().last_mut() {
            last.source = item.source.clone();
        }
        self.added.lock().unwrap().push(item);
        Some(id)
    }

    fn adjust_confidence(&self, ids: &[i64], delta: f64) {
        for item in self.items.lock().unwrap().iter_mut().filter(|i| ids.contains(&i.id)) {
            item.confidence = (item.confidence + delta).clamp(0.05, 1.0);
        }
    }
}
