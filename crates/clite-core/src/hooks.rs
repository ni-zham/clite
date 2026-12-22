//! Lifecycle hooks: the bus core fires and extensions subscribe to (port of
//! `plugins/hooks.py`).
//!
//! A leaf module: any layer (tools, agent, gateway) can fire a hook without depending on the
//! extension crate that registers them. Each home (profile) has its own bus.
//!
//! Contracts, as in C-lite:
//!
//! * [`HookBus::invoke`] returns the non-null results in registration order.
//! * One callback failing never affects the others or the caller, except on a policy hook
//!   ([`FAIL_CLOSED_HOOKS`]): a guard that failed or timed out made no decision, and "no
//!   decision" on a security check means *block*.
//! * The keyword arguments are one JSON object, so a new key never breaks an older callback.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use once_cell::sync::Lazy;
use serde_json::{Map, Value, json};

/// Every event a hook may subscribe to.
pub const VALID_HOOKS: &[&str] = &[
    // Tools. pre_tool_call may return {"action": "block", "message": ..} or
    // {"action": "modify", "args": {...}}; transform_* return a replacement string.
    "pre_tool_call",
    "post_tool_call",
    "transform_tool_result",
    "transform_terminal_output",
    // Model calls. pre_llm_call may return {"context": "..."}, appended to the user message.
    "pre_llm_call",
    "post_llm_call",
    "transform_llm_output",
    "pre_api_request",
    "post_api_request",
    "api_request_error",
    // Sessions.
    "on_session_start",
    "on_session_end",
    "on_session_reset",
    // Memory (fail-closed: a bad entry reaches every later system prompt).
    "pre_memory_write",
    // Context (observers only).
    "on_compaction",
    // Delegation.
    "subagent_start",
    "subagent_stop",
    "subagent_result",
    // Approvals (observers only; use pre_tool_call to veto).
    "pre_approval_request",
    "post_approval_response",
    // Skills and gateway.
    "on_skill_lifecycle",
    "pre_gateway_dispatch",
];

/// Policy hooks: a callback that failed or timed out blocks.
pub const FAIL_CLOSED_HOOKS: &[&str] = &["pre_tool_call", "pre_memory_write"];

/// The arguments of one hook invocation.
pub type HookArgs = Map<String, Value>;
/// A callback: `Ok(None)` for "no opinion", `Err` for a failure.
pub type HookFn = Arc<dyn Fn(&HookArgs) -> Result<Option<Value>, String> + Send + Sync>;

pub fn is_valid_hook(name: &str) -> bool {
    VALID_HOOKS.contains(&name)
}

#[derive(Clone)]
struct Registration {
    id: u64,
    plugin: String,
    label: String,
    callback: HookFn,
    /// Calls that ran into the time limit and have not come back yet.
    stuck: Arc<AtomicUsize>,
}

/// A hook to register: the event, who it is for, its name in the log, and what to call.
pub struct Hook {
    pub event: String,
    pub plugin: String,
    pub label: String,
    pub callback: HookFn,
}

/// Hook registrations for one home.
#[derive(Default)]
pub struct HookBus {
    hooks: RwLock<HashMap<String, Vec<Registration>>>,
    next_id: std::sync::atomic::AtomicU64,
    /// Seconds per callback (`plugins.hook_callback_timeout`); None runs inline, unbounded.
    timeout: RwLock<Option<Duration>>,
}

fn timed_out_message(name: &str) -> String {
    format!("{name} plugin callback timed out or is still running")
}

impl HookBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_timeout(&self, timeout: Option<Duration>) {
        *self.timeout.write().unwrap() = timeout.filter(|t| !t.is_zero());
    }
    pub fn timeout(&self) -> Option<Duration> {
        *self.timeout.read().unwrap()
    }

    /// Subscribe `callback` (labelled `label` in logs) to `name` on behalf of `plugin`.
    pub fn register(&self, name: &str, plugin: &str, label: &str, callback: HookFn) -> Result<u64, String> {
        if !is_valid_hook(name) {
            return Err(format!("unknown hook {name:?}; valid hooks: {}", VALID_HOOKS.join(", ")));
        }
        let hook = Hook { event: name.into(), plugin: plugin.into(), label: label.into(), callback };
        Ok(self.add(&mut self.hooks.write().unwrap(), hook))
    }

    fn add(&self, hooks: &mut HashMap<String, Vec<Registration>>, hook: Hook) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let Hook { event, plugin, label, callback } = hook;
        let registration = Registration { id, plugin, label, callback, stuck: Arc::default() };
        hooks.entry(event).or_default().push(registration);
        id
    }

    /// Put `new` in place of everything `plugins` registered, in one step: what happens
    /// meanwhile meets the old guards or the new ones, never none.
    pub fn replace(&self, plugins: &[String], new: Vec<Hook>) {
        let mut hooks = self.hooks.write().unwrap();
        for entries in hooks.values_mut() {
            entries.retain(|r| !plugins.contains(&r.plugin));
        }
        for hook in new {
            if is_valid_hook(&hook.event) {
                self.add(&mut hooks, hook);
            } else {
                tracing::warn!("unknown hook {:?} from plugin {:?}", hook.event, hook.plugin);
            }
        }
    }

    pub fn unregister(&self, id: u64) {
        for entries in self.hooks.write().unwrap().values_mut() {
            entries.retain(|r| r.id != id);
        }
    }

    /// Drop everything `plugin` registered. Returns how many callbacks went.
    pub fn unregister_plugin(&self, plugin: &str) -> usize {
        let mut removed = 0;
        for entries in self.hooks.write().unwrap().values_mut() {
            let before = entries.len();
            entries.retain(|r| r.plugin != plugin);
            removed += before - entries.len();
        }
        removed
    }

    pub fn has(&self, name: &str) -> bool {
        self.hooks.read().unwrap().get(name).is_some_and(|e| !e.is_empty())
    }

    /// `(event, plugin, label)` for every registration, for listings.
    pub fn registrations(&self) -> Vec<(String, String, String)> {
        let map = self.hooks.read().unwrap();
        let mut out: Vec<(String, String, String)> = map
            .iter()
            .flat_map(|(name, entries)| {
                entries.iter().map(move |r| (name.clone(), r.plugin.clone(), r.label.clone()))
            })
            .collect();
        out.sort();
        out
    }

    /// Fire `name` and collect the non-null results. Blocking: callbacks may run processes.
    pub fn invoke(&self, name: &str, args: &HookArgs) -> Vec<Value> {
        let registrations = self.hooks.read().unwrap().get(name).cloned().unwrap_or_default();
        let fail_closed = FAIL_CLOSED_HOOKS.contains(&name);
        let timeout = self.timeout();
        let mut results = Vec::new();
        for registration in registrations {
            let outcome = match timeout {
                None => (registration.callback)(args).map_err(Failure::Error),
                Some(limit) => call_with_timeout(&registration, args, limit),
            };
            match outcome {
                Ok(Some(value)) if !value.is_null() => results.push(value),
                Ok(_) => {}
                Err(Failure::TimedOut) => {
                    tracing::warn!("hook {name} from plugin {:?} timed out", registration.plugin);
                    if fail_closed {
                        results.push(json!({"action": "block", "message": timed_out_message(name)}));
                    }
                }
                Err(Failure::Error(error)) => {
                    tracing::warn!("hook {name} from plugin {:?} failed: {error}", registration.plugin);
                    if fail_closed {
                        let label = if registration.plugin.is_empty() {
                            &registration.label
                        } else {
                            &registration.plugin
                        };
                        results.push(json!({
                            "action": "block",
                            "message": format!("{name} guard {label:?} failed: {error}"),
                        }));
                    }
                }
            }
        }
        results
    }
}

enum Failure {
    TimedOut,
    Error(String),
}

type Answer = Result<Option<Value>, String>;

/// One call of a callback on its own thread, as the thread and the caller see it.
enum Call {
    Running,
    Finished(Answer),
    /// The caller stopped waiting.
    GivenUp,
}

/// Run the callback for at most `limit`. A callback that is still stuck in an earlier call is
/// not started again: each time would leave one more thread behind.
fn call_with_timeout(
    registration: &Registration,
    args: &HookArgs,
    limit: Duration,
) -> Result<Option<Value>, Failure> {
    let stuck = registration.stuck.clone();
    if stuck.load(Ordering::SeqCst) > 0 {
        return Err(Failure::TimedOut);
    }
    let shared = Arc::new((Mutex::new(Call::Running), Condvar::new()));
    let call = shared.clone();
    let callback = registration.callback.clone();
    let args = args.clone();
    let run = move || {
        let answer = catch_unwind(AssertUnwindSafe(|| callback(&args)))
            .unwrap_or_else(|_| Err("the callback panicked".to_string()));
        let mut state = call.0.lock().unwrap();
        if matches!(*state, Call::GivenUp) {
            stuck.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        *state = Call::Finished(answer);
        call.1.notify_one();
    };
    std::thread::Builder::new()
        .name(format!("clite-hook-{}", registration.label))
        .spawn(run)
        .map_err(|e| Failure::Error(format!("could not start the callback: {e}")))?;
    let (state, done) = &*shared;
    let mut state = done
        .wait_timeout_while(state.lock().unwrap(), limit, |call| matches!(call, Call::Running))
        .unwrap()
        .0;
    match std::mem::replace(&mut *state, Call::GivenUp) {
        Call::Finished(answer) => answer.map_err(Failure::Error),
        Call::Running | Call::GivenUp => {
            // Under the lock, so the thread sees this count when it comes back.
            registration.stuck.fetch_add(1, Ordering::SeqCst);
            Err(Failure::TimedOut)
        }
    }
}

static BUSES: Lazy<RwLock<HashMap<PathBuf, Arc<HookBus>>>> = Lazy::new(Default::default);

/// The bus of the home at `home` (one per profile).
pub fn bus_for(home: &Path) -> Arc<HookBus> {
    if let Some(bus) = BUSES.read().unwrap().get(home) {
        return bus.clone();
    }
    BUSES.write().unwrap().entry(home.to_path_buf()).or_insert_with(|| Arc::new(HookBus::new())).clone()
}

/// Whether anything listens to `name` in `home`.
pub fn has_hook(home: &Path, name: &str) -> bool {
    BUSES.read().unwrap().get(home).is_some_and(|b| b.has(name))
}

/// Fire `name` on `home`'s bus (blocking). Cheap when nothing is registered.
pub fn invoke_hook(home: &Path, name: &str, args: HookArgs) -> Vec<Value> {
    if !has_hook(home, name) {
        return Vec::new();
    }
    bus_for(home).invoke(name, &args)
}

/// Fire `name` from async code: the callbacks run on a blocking thread.
pub async fn invoke_hook_async(home: &Path, name: &str, args: HookArgs) -> Vec<Value> {
    if !has_hook(home, name) {
        return Vec::new();
    }
    let bus = bus_for(home);
    let name = name.to_string();
    tokio::task::spawn_blocking(move || bus.invoke(&name, &args)).await.unwrap_or_default()
}

/// Fire an observer hook without waiting for it (session end, post_tool_call ...).
pub fn fire_and_forget(home: &Path, name: &str, args: HookArgs) {
    if !has_hook(home, name) {
        return;
    }
    let bus = bus_for(home);
    let name = name.to_string();
    let run = move || {
        bus.invoke(&name, &args);
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(run);
        }
        Err(_) => run(),
    }
}

/// Build hook arguments from `(key, value)` pairs.
pub fn hook_args<I, K>(pairs: I) -> HookArgs
where
    I: IntoIterator<Item = (K, Value)>,
    K: Into<String>,
{
    pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
}

/// What `pre_tool_call` results decide: block with a message, or the (possibly modified) args.
pub enum ToolCallDirective {
    Block(String),
    Proceed(Value),
}

/// Apply `pre_tool_call` results in order: the first block wins; each modify replaces the args.
pub fn apply_pre_tool_call(results: &[Value], args: Value) -> ToolCallDirective {
    let mut args = args;
    for directive in results {
        match directive.get("action").and_then(Value::as_str) {
            Some("block") => {
                let message = directive
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|m| !m.is_empty())
                    .unwrap_or("Blocked by a plugin");
                return ToolCallDirective::Block(message.to_string());
            }
            Some("modify") => {
                if let Some(new_args) = directive.get("args").filter(|a| a.is_object()) {
                    args = new_args.clone();
                }
            }
            _ => {}
        }
    }
    ToolCallDirective::Proceed(args)
}

/// The first string among results (transform hooks: first non-null wins).
pub fn first_string(results: &[Value]) -> Option<String> {
    results.iter().find_map(|r| r.as_str().map(str::to_string))
}

/// The `context` texts of `pre_llm_call` results (a dict with `context`, or a bare string).
pub fn context_texts(results: &[Value]) -> Vec<String> {
    results
        .iter()
        .filter_map(|r| match r {
            Value::String(s) => Some(s.clone()),
            Value::Object(m) => m.get("context").and_then(Value::as_str).map(str::to_string),
            _ => None,
        })
        .filter(|s| !s.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cb(f: impl Fn(&HookArgs) -> Result<Option<Value>, String> + Send + Sync + 'static) -> HookFn {
        Arc::new(f)
    }

    #[test]
    fn unknown_hook_is_refused() {
        let bus = HookBus::new();
        assert!(bus.register("nope", "p", "x", cb(|_| Ok(None))).is_err());
        assert!(bus.register("post_tool_call", "p", "x", cb(|_| Ok(None))).is_ok());
        assert!(bus.has("post_tool_call"));
    }

    #[test]
    fn results_in_order_and_failures_isolated() {
        let bus = HookBus::new();
        bus.register("post_llm_call", "a", "a", cb(|_| Ok(Some(json!("one"))))).unwrap();
        bus.register("post_llm_call", "b", "b", cb(|_| Err("boom".into()))).unwrap();
        bus.register("post_llm_call", "c", "c", cb(|args| Ok(args.get("x").cloned()))).unwrap();
        let out = bus.invoke("post_llm_call", &hook_args([("x", json!(2))]));
        assert_eq!(out, vec![json!("one"), json!(2)]);
    }

    #[test]
    fn policy_hooks_fail_closed() {
        let bus = HookBus::new();
        bus.register("pre_tool_call", "guard", "g", cb(|_| Err("crashed".into()))).unwrap();
        let out = bus.invoke("pre_tool_call", &HookArgs::new());
        assert_eq!(out.len(), 1);
        match apply_pre_tool_call(&out, json!({})) {
            ToolCallDirective::Block(m) => assert!(m.contains("guard") && m.contains("crashed"), "{m}"),
            ToolCallDirective::Proceed(_) => panic!("should block"),
        }
    }

    #[test]
    fn timeout_blocks_policy_and_skips_observers() {
        let bus = HookBus::new();
        bus.set_timeout(Some(Duration::from_millis(50)));
        let slow = || {
            cb(|_| {
                std::thread::sleep(Duration::from_millis(400));
                Ok(Some(json!("late")))
            })
        };
        bus.register("pre_tool_call", "p", "slow", slow()).unwrap();
        bus.register("post_tool_call", "p", "slow", slow()).unwrap();
        let out = bus.invoke("pre_tool_call", &HookArgs::new());
        assert_eq!(out[0]["action"], "block");
        assert!(out[0]["message"].as_str().unwrap().contains("timed out"));
        assert!(bus.invoke("post_tool_call", &HookArgs::new()).is_empty());
    }

    #[test]
    fn a_stuck_callback_is_not_started_again_until_it_comes_back() {
        let bus = HookBus::new();
        bus.set_timeout(Some(Duration::from_millis(50)));
        let started = Arc::new(AtomicUsize::new(0));
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let count = started.clone();
        let stuck = cb(move |_| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = gate.lock().unwrap().recv();
            }
            Ok(None)
        });
        bus.register("pre_tool_call", "p", "guard", stuck).unwrap();
        for _ in 0..5 {
            assert_eq!(bus.invoke("pre_tool_call", &HookArgs::new())[0]["action"], "block");
        }
        assert_eq!(started.load(Ordering::SeqCst), 1, "one thread, however often it is asked");
        // It comes back: the guard decides again.
        open.send(()).unwrap();
        let again = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            bus.invoke("pre_tool_call", &HookArgs::new()).is_empty()
        });
        assert!(again, "the callback stayed out after it had returned");
    }

    #[test]
    fn a_callback_that_panics_is_a_failure_and_not_a_timeout() {
        let bus = HookBus::new();
        bus.set_timeout(Some(Duration::from_secs(30)));
        bus.register("pre_tool_call", "p", "guard", cb(|_| panic!("on purpose"))).unwrap();
        let started = std::time::Instant::now();
        let out = bus.invoke("pre_tool_call", &HookArgs::new());
        assert!(out[0]["message"].as_str().unwrap().contains("panicked"), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn hooks_are_replaced_without_a_moment_without_them() {
        let bus = Arc::new(HookBus::new());
        let guard = |label: &str| {
            let text = label.to_string();
            Hook {
                event: "pre_tool_call".into(),
                plugin: "guard".into(),
                label: label.into(),
                callback: cb(move |_| Ok(Some(json!(text)))),
            }
        };
        bus.register("pre_tool_call", "other", "x", cb(|_| Ok(None))).unwrap();
        bus.replace(&[], vec![guard("0")]);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let asker = {
            let (bus, stop) = (bus.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    assert_eq!(bus.invoke("pre_tool_call", &HookArgs::new()).len(), 1);
                }
            })
        };
        for n in 1..2000 {
            bus.replace(&["guard".to_string()], vec![guard(&n.to_string())]);
        }
        stop.store(true, Ordering::SeqCst);
        asker.join().unwrap();
        assert_eq!(bus.invoke("pre_tool_call", &HookArgs::new()), vec![json!("1999")]);
        assert_eq!(bus.registrations().len(), 2, "what others registered stays");
    }

    #[test]
    fn modify_then_block_and_unregister() {
        let results = vec![json!({"action": "modify", "args": {"a": 1}}), json!({"action": "noop"})];
        match apply_pre_tool_call(&results, json!({"a": 0})) {
            ToolCallDirective::Proceed(args) => assert_eq!(args, json!({"a": 1})),
            ToolCallDirective::Block(_) => panic!(),
        }
        let bus = HookBus::new();
        bus.register("on_session_end", "p", "x", cb(|_| Ok(None))).unwrap();
        bus.register("on_session_start", "p", "x", cb(|_| Ok(None))).unwrap();
        assert_eq!(bus.unregister_plugin("p"), 2);
        assert!(!bus.has("on_session_end"));
        assert_eq!(
            context_texts(&[json!({"context": "c1"}), json!("c2"), json!({"x": 1})]),
            vec!["c1", "c2"]
        );
        assert_eq!(first_string(&[json!({}), json!("t")]).as_deref(), Some("t"));
    }
}
