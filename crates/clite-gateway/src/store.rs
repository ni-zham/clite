//! The gateway's small JSON files under `<home>/gateway/` (ports of `session.py`,
//! `pairing.py` and `runtime/home_channel.py`): which stored session each chat continues,
//! each platform's home channel, who was paired in, and the messages kept for the next start.
//! Every change happens under a file lock, so `clite-rust gateway pair approve` in another
//! process cannot lose a write.

use std::path::{Path, PathBuf};

use clite_core::Config;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::event::{ChatType, MessageEvent, SessionSource};

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn read_object(path: &Path) -> Map<String, Value> {
    clite_core::io::read_json(path)
        .unwrap_or_else(|e| {
            tracing::warn!("gateway: {e}");
            None
        })
        .unwrap_or_default()
}

/// Change what the file holds under its lock, saving when `change` says so. `failed` is the
/// answer when it could not be read or written: what was not stored did not happen.
fn update_file<T, R>(path: &Path, failed: R, change: impl FnOnce(&mut T) -> (R, bool)) -> R
where
    T: DeserializeOwned + Serialize + Default,
{
    clite_core::io::update_json(path, &path.with_extension("lock"), change).unwrap_or_else(|e| {
        tracing::warn!("gateway: could not change {}: {e}", path.display());
        failed
    })
}

/// [`update_file`] for a file with one object.
fn update<R>(path: &Path, failed: R, change: impl FnOnce(&mut Map<String, Value>) -> (R, bool)) -> R {
    update_file(path, failed, change)
}

// ── session keys ─────────────────────────────────────────────────────────────────────────

/// Which conversation a message belongs to. A direct chat is one session; a group is one per
/// chat and thread, and by default per user too, so two people do not share one context.
pub fn build_session_key(source: &SessionSource, group_sessions_per_user: bool) -> String {
    if source.chat_type == ChatType::Dm {
        return format!("{}:dm:{}", source.platform, source.chat_id);
    }
    let mut parts =
        vec![source.platform.clone(), source.chat_type.as_str().to_string(), source.chat_id.clone()];
    if let Some(thread) = source.thread_id.as_ref().filter(|t| !t.is_empty()) {
        parts.push(format!("thread:{thread}"));
    }
    if group_sessions_per_user && !source.user_id.is_empty() {
        parts.push(format!("user:{}", source.user_id));
    }
    parts.join(":")
}

/// `session key -> stored session id`, in `<home>/gateway/sessions.json`, so a restart
/// continues every conversation where it left off.
#[derive(Debug, Clone)]
pub struct SessionMap {
    pub path: PathBuf,
}

impl SessionMap {
    pub fn new(home: &Path) -> Self {
        SessionMap { path: home.join("gateway").join("sessions.json") }
    }
    pub fn get(&self, key: &str) -> Option<String> {
        self.entry(key).and_then(|e| e.get("session_id").and_then(Value::as_str).map(str::to_string))
    }
    pub fn entry(&self, key: &str) -> Option<Value> {
        read_object(&self.path).get(key).filter(|v| v.is_object()).cloned()
    }
    pub fn set(&self, key: &str, session_id: &str, source: &SessionSource, last_activity: Option<f64>) {
        update(&self.path, (), |data| {
            data.insert(
                key.to_string(),
                json!({"session_id": session_id, "source": source.to_value(), "last_activity": last_activity.unwrap_or_else(now)}),
            );
            ((), true)
        })
    }
    pub fn touch(&self, key: &str, at: Option<f64>) {
        update(&self.path, (), |data| match data.get_mut(key).and_then(Value::as_object_mut) {
            Some(entry) => {
                entry.insert("last_activity".into(), json!(at.unwrap_or_else(now)));
                ((), true)
            }
            None => ((), false),
        })
    }
    pub fn entries(&self) -> Vec<Value> {
        read_object(&self.path).into_values().filter(Value::is_object).collect()
    }
    pub fn reset(&self, key: &str) {
        update(&self.path, (), |data| ((), data.remove(key).is_some()))
    }
}

// ── messages for the next start ──────────────────────────────────────────────────────────

/// How long a message is kept. The platforms keep what they cannot deliver about as long.
const KEPT_SECONDS: f64 = 86_400.0;

/// Messages one gateway leaves to the next that starts on its home.
#[derive(Debug, Clone)]
pub struct HeldMessages {
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Held {
    at: f64,
    #[serde(flatten)]
    event: MessageEvent,
}

impl HeldMessages {
    /// Those it could not answer any more, in `<home>/gateway/held.json`.
    pub fn new(home: &Path) -> Self {
        HeldMessages { path: home.join("gateway").join("held.json") }
    }
    /// The `/restart` messages, in `<home>/gateway/restart.json`: whoever sent one is told when
    /// the gateway is back.
    pub fn restarts(home: &Path) -> Self {
        HeldMessages { path: home.join("gateway").join("restart.json") }
    }

    /// Keep `events`, after those kept before.
    pub fn add(&self, events: Vec<MessageEvent>) {
        if events.is_empty() {
            return;
        }
        let at = now();
        update_file(&self.path, (), |held: &mut Vec<Held>| {
            held.extend(events.into_iter().map(|event| Held { at, event }));
            ((), true)
        })
    }

    /// Take out the messages of these platforms, in order. The others stay.
    pub fn take(&self, platforms: &[String]) -> Vec<MessageEvent> {
        if !self.path.exists() {
            return Vec::new();
        }
        let now = now();
        update_file(&self.path, Vec::new(), |held: &mut Vec<Held>| {
            let kept = std::mem::take(held).into_iter().filter(|h| now - h.at < KEPT_SECONDS);
            let (due, others) = kept.partition(|h| platforms.contains(&h.event.source.platform));
            *held = others;
            (Vec::from_iter(due).into_iter().map(|h: Held| h.event).collect(), true)
        })
    }
}

// ── home channels ────────────────────────────────────────────────────────────────────────

/// `platform -> home chat id`, in `<home>/gateway/home_channels.json`, with
/// `gateway.home_channels` from config as the fallback.
#[derive(Debug, Clone)]
pub struct HomeChannels {
    pub path: PathBuf,
}

impl HomeChannels {
    pub fn new(home: &Path) -> Self {
        HomeChannels { path: home.join("gateway").join("home_channels.json") }
    }
    pub fn get(&self, platform: &str, config: &Config) -> Option<String> {
        let stored = read_object(&self.path).get(platform).map(value_text).filter(|s| !s.is_empty());
        stored.or_else(|| {
            config
                .get(&format!("gateway.home_channels.{platform}"))
                .map(json_of)
                .map(|v| value_text(&v))
                .filter(|s| !s.is_empty())
        })
    }
    pub fn set(&self, platform: &str, chat_id: &str) {
        update(&self.path, (), |data| {
            data.insert(platform.to_string(), json!(chat_id));
            ((), true)
        })
    }
}

fn json_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// A JSON scalar as text (`123` and `"123"` both read as `123`).
pub fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

// ── pairing ──────────────────────────────────────────────────────────────────────────────

/// No 0/O or 1/I/L: a code is read aloud or retyped by hand.
pub const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const CODE_LENGTH: usize = 8;
pub const CODE_TTL_SECONDS: f64 = 3600.0;
pub const REQUEST_INTERVAL_SECONDS: f64 = 600.0;
pub const MAX_PENDING_PER_PLATFORM: usize = 3;
pub const MAX_FAILED_ATTEMPTS: u64 = 5;
pub const LOCKOUT_SECONDS: f64 = 3600.0;

/// How an unknown user gets access without the owner editing config: they get a one-time
/// code, and the owner approves it on the machine running the gateway.
#[derive(Debug, Clone)]
pub struct PairingStore {
    pub path: PathBuf,
}

/// A user the owner approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedUser {
    pub user_id: String,
    pub user_name: String,
}

fn section<'a>(data: &'a mut Map<String, Value>, name: &str) -> &'a mut Map<String, Value> {
    let slot = data.entry(name.to_string()).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().unwrap()
}

fn random_code() -> String {
    let mut bytes = [0u8; CODE_LENGTH];
    getrandom::getrandom(&mut bytes).expect("the system random source failed");
    // 256 is not a multiple of 31, so draw again past the last whole multiple.
    let mut out = String::new();
    let mut pool = bytes.to_vec();
    while out.len() < CODE_LENGTH {
        if pool.is_empty() {
            let mut more = [0u8; CODE_LENGTH];
            getrandom::getrandom(&mut more).expect("the system random source failed");
            pool = more.to_vec();
        }
        let b = pool.pop().unwrap() as usize;
        if b < 248 {
            out.push(ALPHABET[b % ALPHABET.len()] as char);
        }
    }
    out
}

impl PairingStore {
    pub fn new(home: &Path) -> Self {
        PairingStore { path: home.join("gateway").join("pairing.json") }
    }

    pub fn is_approved(&self, platform: &str, user_id: &str) -> bool {
        !user_id.is_empty()
            && read_object(&self.path)
                .get("approved")
                .and_then(|a| a.get(platform))
                .and_then(|p| p.get(user_id))
                .is_some()
    }

    /// A new code for this user, or `None` when the request is rate limited.
    pub fn request_code(
        &self,
        platform: &str,
        user_id: &str,
        user_name: &str,
        at: Option<f64>,
    ) -> Option<String> {
        let current = at.unwrap_or_else(now);
        update(&self.path, None, |data| {
            let last = section(data, "requests")
                .get(&format!("{platform}:{user_id}"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let pending = section(data, "pending");
            let mut live: Map<String, Value> = pending
                .get(platform)
                .and_then(Value::as_object)
                .map(|codes| {
                    codes
                        .iter()
                        .filter(|(_, e)| e.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) > current)
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if current - last < REQUEST_INTERVAL_SECONDS || live.len() >= MAX_PENDING_PER_PLATFORM {
                pending.insert(platform.to_string(), Value::Object(live));
                return (None, true);
            }
            let code = random_code();
            live.insert(
                code.clone(),
                json!({"user_id": user_id, "user_name": user_name, "expires_at": current + CODE_TTL_SECONDS}),
            );
            pending.insert(platform.to_string(), Value::Object(live));
            section(data, "requests").insert(format!("{platform}:{user_id}"), json!(current));
            (Some(code), true)
        })
    }

    /// Approve the user holding `code`. `Ok(None)` for a wrong or expired code; `Err` while
    /// approvals are locked after too many wrong codes.
    pub fn approve(&self, platform: &str, code: &str, at: Option<f64>) -> Result<Option<PairedUser>, String> {
        let current = at.unwrap_or_else(now);
        let normalized = code.trim().to_uppercase();
        let failed = Err(format!("the approval could not be stored in {}", self.path.display()));
        update(&self.path, failed, |data| {
            let failures = section(data, "failures")
                .get(platform)
                .cloned()
                .unwrap_or(json!({"count": 0, "locked_until": 0}));
            if failures.get("locked_until").and_then(Value::as_f64).unwrap_or(0.0) > current {
                return (
                    Err("too many wrong codes; approvals for this platform are locked for an hour"
                        .to_string()),
                    false,
                );
            }
            let entry = section(data, "pending").get(platform).and_then(|p| p.get(&normalized)).cloned();
            let valid = entry
                .as_ref()
                .filter(|e| e.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) > current);
            let Some(entry) = valid.cloned() else {
                let count = failures.get("count").and_then(Value::as_u64).unwrap_or(0) + 1;
                let next = if count >= MAX_FAILED_ATTEMPTS {
                    json!({"count": 0, "locked_until": current + LOCKOUT_SECONDS})
                } else {
                    json!({"count": count, "locked_until": 0})
                };
                section(data, "failures").insert(platform.to_string(), next);
                return (Ok(None), true);
            };
            if let Some(codes) = section(data, "pending").get_mut(platform).and_then(Value::as_object_mut) {
                codes.remove(&normalized);
            }
            let user_id = entry.get("user_id").map(value_text).unwrap_or_default();
            let user_name = entry.get("user_name").map(value_text).unwrap_or_default();
            let approved = section(data, "approved");
            let slot = approved.entry(platform.to_string()).or_insert_with(|| json!({}));
            if let Some(users) = slot.as_object_mut() {
                users.insert(user_id.clone(), json!({"user_name": user_name, "approved_at": current}));
            }
            section(data, "failures").insert(platform.to_string(), json!({"count": 0, "locked_until": 0}));
            (Ok(Some(PairedUser { user_id, user_name })), true)
        })
    }

    /// Whether the user was approved; `Err` when the change could not be stored.
    pub fn revoke(&self, platform: &str, user_id: &str) -> Result<bool, String> {
        let failed = Err(format!("the change could not be stored in {}", self.path.display()));
        update(&self.path, failed, |data| {
            let removed = section(data, "approved")
                .get_mut(platform)
                .and_then(Value::as_object_mut)
                .and_then(|users| users.remove(user_id))
                .is_some();
            (Ok(removed), removed)
        })
    }

    /// `(pending, approved)`: the live codes and the approved users, per platform.
    pub fn list(&self, at: Option<f64>) -> (Value, Value) {
        let current = at.unwrap_or_else(now);
        let data = read_object(&self.path);
        let mut pending = Map::new();
        if let Some(Value::Object(platforms)) = data.get("pending") {
            for (platform, codes) in platforms {
                let live: Map<String, Value> = codes
                    .as_object()
                    .map(|c| {
                        c.iter()
                            .filter(|(_, e)| {
                                e.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) > current
                            })
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                pending.insert(platform.clone(), Value::Object(live));
            }
        }
        (Value::Object(pending), data.get("approved").cloned().unwrap_or(json!({})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_messages_come_back_once_and_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let held = HeldMessages::new(dir.path());
        let from = |platform: &str, text: &str| MessageEvent {
            text: text.into(),
            source: SessionSource { platform: platform.into(), ..SessionSource::default() },
            ..MessageEvent::default()
        };
        assert!(held.take(&["a".into()]).is_empty());
        held.add(vec![from("a", "one"), from("b", "elsewhere")]);
        held.add(vec![from("a", "two")]);
        held.add(Vec::new());
        assert_eq!(held.take(&["a".into()]), [from("a", "one"), from("a", "two")]);
        assert!(held.take(&["a".into()]).is_empty());
        assert_eq!(held.take(&["a".into(), "b".into()]), [from("b", "elsewhere")]);

        // A day later nobody waits for the answer any more.
        held.add(vec![from("a", "old")]);
        let text = std::fs::read_to_string(&held.path).unwrap();
        let mut entries: Vec<Value> = serde_json::from_str(&text).unwrap();
        entries[0]["at"] = json!(now() - KEPT_SECONDS - 1.0);
        std::fs::write(&held.path, serde_json::to_string(&entries).unwrap()).unwrap();
        assert!(held.take(&["a".into()]).is_empty());
    }
}
