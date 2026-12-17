//! Persistence the agent writes through.
//!
//! The agent never talks to `SessionDb` directly: it holds an `Arc<dyn Store>`, so the loop
//! runs with no database at all (`None`), with the real SQLite store, or with the small
//! in-memory store the tests use. The trait mirrors the `SessionDb` API one to one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clite_core::{Message, Usage};
use clite_state::journal::{Event, Journal};
use clite_state::{SearchHit, SessionDb, SessionInfo};

pub trait Store: Send + Sync {
    fn create_session(
        &self,
        id: &str,
        source: &str,
        model: &str,
        parent_id: Option<&str>,
    ) -> anyhow::Result<()>;
    fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionInfo>>;
    fn list_sessions(&self, limit: usize, include_archived: bool) -> anyhow::Result<Vec<SessionInfo>>;
    fn resolve_session(&self, needle: &str) -> anyhow::Result<Option<String>>;
    fn append_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()>;
    fn replace_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()>;
    fn load_messages(&self, session_id: &str) -> anyhow::Result<Vec<Message>>;
    fn set_title(&self, session_id: &str, title: &str) -> anyhow::Result<()>;
    fn set_model(&self, session_id: &str, model: &str) -> anyhow::Result<()>;
    fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<()>;
    fn set_archived(&self, session_id: &str, archived: bool) -> anyhow::Result<()>;
    fn add_usage(&self, session_id: &str, usage: &Usage) -> anyhow::Result<()>;
    /// One model call's tokens and, when the model is priced, its estimated cost.
    fn add_usage_cost(&self, session_id: &str, usage: &Usage, cost_usd: Option<f64>) -> anyhow::Result<()> {
        let _ = cost_usd;
        self.add_usage(session_id, usage)
    }
    /// `(model calls, estimated cost)` over the life of a session. Default: unknown.
    fn session_cost(&self, session_id: &str) -> anyhow::Result<(u64, Option<f64>)> {
        let _ = session_id;
        Ok((0, None))
    }
    fn delete_session(&self, session_id: &str) -> anyhow::Result<bool>;
    fn search(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> anyhow::Result<Vec<SearchHit>>;
    /// Keep a session out of the session list (subagent transcripts). Default: no-op.
    fn set_hidden(&self, session_id: &str, hidden: bool) -> anyhow::Result<()> {
        let _ = (session_id, hidden);
        Ok(())
    }
}

impl Store for SessionDb {
    fn set_hidden(&self, session_id: &str, hidden: bool) -> anyhow::Result<()> {
        SessionDb::set_hidden(self, session_id, hidden)
    }
    fn create_session(
        &self,
        id: &str,
        source: &str,
        model: &str,
        parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        SessionDb::create_session(self, id, source, model, parent_id)
    }
    fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionInfo>> {
        SessionDb::get_session(self, id)
    }
    fn list_sessions(&self, limit: usize, include_archived: bool) -> anyhow::Result<Vec<SessionInfo>> {
        SessionDb::list_sessions(self, limit, include_archived)
    }
    fn resolve_session(&self, needle: &str) -> anyhow::Result<Option<String>> {
        SessionDb::resolve_session(self, needle)
    }
    fn append_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        SessionDb::append_messages(self, session_id, messages)
    }
    fn replace_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        SessionDb::replace_messages(self, session_id, messages)
    }
    fn load_messages(&self, session_id: &str) -> anyhow::Result<Vec<Message>> {
        SessionDb::load_messages(self, session_id)
    }
    fn set_title(&self, session_id: &str, title: &str) -> anyhow::Result<()> {
        SessionDb::set_title(self, session_id, title)
    }
    fn set_model(&self, session_id: &str, model: &str) -> anyhow::Result<()> {
        SessionDb::set_model(self, session_id, model)
    }
    fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<()> {
        SessionDb::set_pinned(self, session_id, pinned)
    }
    fn set_archived(&self, session_id: &str, archived: bool) -> anyhow::Result<()> {
        SessionDb::set_archived(self, session_id, archived)
    }
    fn add_usage(&self, session_id: &str, usage: &Usage) -> anyhow::Result<()> {
        SessionDb::add_usage(self, session_id, usage)
    }
    fn add_usage_cost(&self, session_id: &str, usage: &Usage, cost_usd: Option<f64>) -> anyhow::Result<()> {
        SessionDb::add_usage_with(self, session_id, usage, 1, cost_usd)
    }
    fn session_cost(&self, session_id: &str) -> anyhow::Result<(u64, Option<f64>)> {
        SessionDb::session_cost(self, session_id)
    }
    fn delete_session(&self, session_id: &str) -> anyhow::Result<bool> {
        SessionDb::delete_session(self, session_id)
    }
    fn search(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> anyhow::Result<Vec<SearchHit>> {
        SessionDb::search(self, query, limit, exclude_session)
    }
}

/// Put the durable journal in front of `store` when `journal.enabled` (the default), and prune
/// journals older than `journal.keep_days`. A journal directory that cannot be opened logs a
/// warning and leaves the store as it is.
pub fn journaled(
    store: Arc<dyn Store>,
    paths: &clite_core::Paths,
    config: &clite_core::Config,
) -> Arc<dyn Store> {
    if !config.get_bool("journal.enabled", true) {
        return store;
    }
    match Journal::open(&paths.journal_dir(), config.get_bool("journal.fsync", true)) {
        Ok(journal) => {
            let pruned = journal.prune(config.get_f64("journal.keep_days").unwrap_or(30.0));
            if pruned > 0 {
                tracing::info!("session journal: pruned {pruned} old journal(s)");
            }
            Arc::new(Journaled::new(store, Arc::new(journal)))
        }
        Err(e) => {
            tracing::warn!("session journal off: {e:#}");
            store
        }
    }
}

/// A store that writes every session change to the durable journal before the inner store.
///
/// Write-ahead: the journal line is on disk (fsynced when `journal.fsync` is on) before the
/// database sees the change, so a machine crash can lose at most a write that never returned.
/// A journal that cannot be written logs a warning and never stops the chat. Reads go to the
/// inner store alone.
pub struct Journaled {
    inner: Arc<dyn Store>,
    journal: Arc<Journal>,
}

impl Journaled {
    pub fn new(inner: Arc<dyn Store>, journal: Arc<Journal>) -> Self {
        Journaled { inner, journal }
    }

    pub fn journal(&self) -> &Arc<Journal> {
        &self.journal
    }

    fn log(&self, session_id: &str, event: Event) {
        if let Err(e) = self.journal.record(session_id, event) {
            tracing::warn!("session journal: {e:#}");
        }
    }
}

impl Store for Journaled {
    fn create_session(
        &self,
        id: &str,
        source: &str,
        model: &str,
        parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        // `create_session` is idempotent; journal only a session the store does not know yet.
        if !matches!(self.inner.get_session(id), Ok(Some(_))) {
            self.log(
                id,
                Event::Session {
                    source: source.to_string(),
                    model: model.to_string(),
                    parent_id: parent_id.map(str::to_string),
                },
            );
        }
        self.inner.create_session(id, source, model, parent_id)
    }
    fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionInfo>> {
        self.inner.get_session(id)
    }
    fn list_sessions(&self, limit: usize, include_archived: bool) -> anyhow::Result<Vec<SessionInfo>> {
        self.inner.list_sessions(limit, include_archived)
    }
    fn resolve_session(&self, needle: &str) -> anyhow::Result<Option<String>> {
        self.inner.resolve_session(needle)
    }
    fn append_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        if !messages.is_empty() {
            self.log(session_id, Event::Append { messages: messages.to_vec() });
        }
        self.inner.append_messages(session_id, messages)
    }
    fn replace_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        self.log(session_id, Event::Replace { messages: messages.to_vec() });
        self.inner.replace_messages(session_id, messages)
    }
    fn load_messages(&self, session_id: &str) -> anyhow::Result<Vec<Message>> {
        self.inner.load_messages(session_id)
    }
    fn set_title(&self, session_id: &str, title: &str) -> anyhow::Result<()> {
        self.log(session_id, Event::Title { title: title.to_string() });
        self.inner.set_title(session_id, title)
    }
    fn set_model(&self, session_id: &str, model: &str) -> anyhow::Result<()> {
        self.log(session_id, Event::Model { model: model.to_string() });
        self.inner.set_model(session_id, model)
    }
    fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<()> {
        self.log(session_id, Event::Pinned { pinned });
        self.inner.set_pinned(session_id, pinned)
    }
    fn set_archived(&self, session_id: &str, archived: bool) -> anyhow::Result<()> {
        self.log(session_id, Event::Archived { archived });
        self.inner.set_archived(session_id, archived)
    }
    fn add_usage(&self, session_id: &str, usage: &Usage) -> anyhow::Result<()> {
        self.inner.add_usage(session_id, usage)
    }
    fn add_usage_cost(&self, session_id: &str, usage: &Usage, cost_usd: Option<f64>) -> anyhow::Result<()> {
        self.inner.add_usage_cost(session_id, usage, cost_usd)
    }
    fn session_cost(&self, session_id: &str) -> anyhow::Result<(u64, Option<f64>)> {
        self.inner.session_cost(session_id)
    }
    fn delete_session(&self, session_id: &str) -> anyhow::Result<bool> {
        let deleted = self.inner.delete_session(session_id)?;
        // A deleted session leaves no copy behind.
        if let Err(e) = self.journal.remove(session_id) {
            tracing::warn!("session journal: {e:#}");
        }
        Ok(deleted)
    }
    fn search(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> anyhow::Result<Vec<SearchHit>> {
        self.inner.search(query, limit, exclude_session)
    }
    fn set_hidden(&self, session_id: &str, hidden: bool) -> anyhow::Result<()> {
        self.log(session_id, Event::Hidden { hidden });
        self.inner.set_hidden(session_id, hidden)
    }
}

/// A store that lives in memory: tests, and runs that must not touch the disk.
#[derive(Default)]
pub struct MemStore {
    inner: Mutex<MemInner>,
}

#[derive(Default)]
struct MemInner {
    sessions: HashMap<String, SessionInfo>,
    messages: HashMap<String, Vec<(Message, f64)>>,
    /// Model calls and estimated cost per session.
    costs: HashMap<String, (u64, Option<f64>)>,
    clock: f64,
}

impl MemInner {
    fn tick(&mut self) -> f64 {
        self.clock += 1.0;
        1_700_000_000.0 + self.clock
    }
    fn touch(&mut self, id: &str) {
        let now = self.tick();
        let count = self.messages.get(id).map(|m| m.len() as u64).unwrap_or(0);
        if let Some(s) = self.sessions.get_mut(id) {
            s.updated_at = now;
            s.message_count = count;
        }
    }
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn missing(id: &str) -> anyhow::Error {
    anyhow::anyhow!("no session {id}")
}

impl Store for MemStore {
    fn create_session(
        &self,
        id: &str,
        source: &str,
        model: &str,
        parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        let now = g.tick();
        g.sessions.entry(id.to_string()).or_insert_with(|| SessionInfo {
            id: id.to_string(),
            source: source.to_string(),
            model: model.to_string(),
            parent_id: parent_id.map(str::to_string),
            created_at: now,
            updated_at: now,
            ..Default::default()
        });
        g.messages.entry(id.to_string()).or_default();
        Ok(())
    }
    fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionInfo>> {
        Ok(self.inner.lock().unwrap().sessions.get(id).cloned())
    }
    fn list_sessions(&self, limit: usize, include_archived: bool) -> anyhow::Result<Vec<SessionInfo>> {
        let g = self.inner.lock().unwrap();
        let mut v: Vec<SessionInfo> =
            g.sessions.values().filter(|s| include_archived || !s.archived).cloned().collect();
        v.sort_by(|a, b| b.updated_at.partial_cmp(&a.updated_at).unwrap_or(std::cmp::Ordering::Equal));
        v.truncate(limit);
        Ok(v)
    }
    fn resolve_session(&self, needle: &str) -> anyhow::Result<Option<String>> {
        let g = self.inner.lock().unwrap();
        let needle = needle.trim();
        if g.sessions.contains_key(needle) {
            return Ok(Some(needle.to_string()));
        }
        let prefixed: Vec<&String> = g.sessions.keys().filter(|k| k.starts_with(needle)).collect();
        if prefixed.len() == 1 && !needle.is_empty() {
            return Ok(Some(prefixed[0].clone()));
        }
        Ok(g.sessions.values().find(|s| !s.title.is_empty() && s.title == needle).map(|s| s.id.clone()))
    }
    fn append_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.sessions.contains_key(session_id) {
            return Err(missing(session_id));
        }
        let now = g.tick();
        g.messages
            .entry(session_id.to_string())
            .or_default()
            .extend(messages.iter().map(|m| (m.clone(), now)));
        g.touch(session_id);
        Ok(())
    }
    fn replace_messages(&self, session_id: &str, messages: &[Message]) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.sessions.contains_key(session_id) {
            return Err(missing(session_id));
        }
        let now = g.tick();
        g.messages.insert(session_id.to_string(), messages.iter().map(|m| (m.clone(), now)).collect());
        g.touch(session_id);
        Ok(())
    }
    fn load_messages(&self, session_id: &str) -> anyhow::Result<Vec<Message>> {
        let g = self.inner.lock().unwrap();
        Ok(g.messages.get(session_id).map(|v| v.iter().map(|(m, _)| m.clone()).collect()).unwrap_or_default())
    }
    fn set_title(&self, session_id: &str, title: &str) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.get_mut(session_id).ok_or_else(|| missing(session_id))?.title = title.to_string();
        Ok(())
    }
    fn set_model(&self, session_id: &str, model: &str) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.get_mut(session_id).ok_or_else(|| missing(session_id))?.model = model.to_string();
        Ok(())
    }
    fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.get_mut(session_id).ok_or_else(|| missing(session_id))?.pinned = pinned;
        Ok(())
    }
    fn set_archived(&self, session_id: &str, archived: bool) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.get_mut(session_id).ok_or_else(|| missing(session_id))?.archived = archived;
        Ok(())
    }
    fn add_usage(&self, session_id: &str, usage: &Usage) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.get_mut(session_id).ok_or_else(|| missing(session_id))?.usage.add(usage);
        Ok(())
    }
    fn add_usage_cost(&self, session_id: &str, usage: &Usage, cost_usd: Option<f64>) -> anyhow::Result<()> {
        self.add_usage(session_id, usage)?;
        let mut g = self.inner.lock().unwrap();
        let entry = g.costs.entry(session_id.to_string()).or_default();
        entry.0 += 1;
        if let Some(c) = cost_usd {
            entry.1 = Some(entry.1.unwrap_or(0.0) + c);
        }
        Ok(())
    }
    fn session_cost(&self, session_id: &str) -> anyhow::Result<(u64, Option<f64>)> {
        Ok(self.inner.lock().unwrap().costs.get(session_id).copied().unwrap_or_default())
    }
    fn delete_session(&self, session_id: &str) -> anyhow::Result<bool> {
        let mut g = self.inner.lock().unwrap();
        g.messages.remove(session_id);
        Ok(g.sessions.remove(session_id).is_some())
    }
    fn search(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> anyhow::Result<Vec<SearchHit>> {
        let g = self.inner.lock().unwrap();
        let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let mut hits = Vec::new();
        for (sid, msgs) in &g.messages {
            if Some(sid.as_str()) == exclude_session {
                continue;
            }
            let title = g.sessions.get(sid).map(|s| s.title.clone()).unwrap_or_default();
            for (m, ts) in msgs {
                if !matches!(m.role, clite_core::Role::User | clite_core::Role::Assistant) {
                    continue;
                }
                let text = m.text().to_lowercase();
                if words.iter().any(|w| text.contains(w.as_str())) {
                    hits.push(SearchHit {
                        session_id: sid.clone(),
                        title: title.clone(),
                        role: m.role.as_str().to_string(),
                        snippet: m.text().chars().take(200).collect(),
                        timestamp: *ts,
                    });
                }
            }
        }
        hits.sort_by(|a, b| b.timestamp.partial_cmp(&a.timestamp).unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(limit);
        Ok(hits)
    }
}
