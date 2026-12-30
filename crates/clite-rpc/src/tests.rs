use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::hub::{DefaultFactory, Hub, HubOptions};
use crate::protocol::*;
use crate::replay::EventLog;
use crate::server::RpcServer;
use crate::transport::ChannelTransport;

const QUIET: &str = "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  \
user_profile_enabled: false\ntitle:\n  enabled: false\n";

struct Harness {
    _dir: tempfile::TempDir,
    hub: Arc<Hub>,
    work: std::path::PathBuf,
}

fn harness_with(grace: Duration) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join("config.yaml"), QUIET).unwrap();
    let mut factory = DefaultFactory::new(clite_core::Paths::at(&home));
    factory.provider = Some("mock".into());
    let hub = Hub::new(Arc::new(factory), HubOptions { grace, ..HubOptions::default() });
    Harness { _dir: dir, hub, work }
}

fn harness() -> Harness {
    harness_with(Duration::from_secs(30))
}

struct Client {
    server: Arc<RpcServer>,
    rx: UnboundedReceiver<Value>,
    next: u64,
    /// Messages read while waiting for something else.
    seen: Vec<Value>,
}

impl Harness {
    fn connect(&self) -> Client {
        let (transport, rx) = ChannelTransport::new();
        let server = RpcServer::new(self.hub.clone(), transport, "test");
        Client { server, rx, next: 0, seen: Vec::new() }
    }
}

impl Client {
    async fn recv(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
            .await
            .expect("timed out")
            .expect("closed")
    }

    /// Send a request and wait for its response (events met on the way are kept in `seen`).
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.server.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.recv().await;
            if message["id"] == json!(id) && message.get("method").is_none() {
                return message;
            }
            self.seen.push(message);
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params).await;
        assert!(reply.get("error").is_none(), "{method} failed: {reply}");
        reply["result"].clone()
    }

    async fn err(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params).await;
        reply.get("error").cloned().unwrap_or_else(|| panic!("{method} should fail: {reply}"))
    }

    /// Read until an event of `kind` arrives (checking what was already seen first).
    async fn event(&mut self, kind: &str) -> Value {
        if let Some(at) = self.seen.iter().position(|m| m["params"]["type"] == kind) {
            return self.seen.remove(at)["params"].clone();
        }
        loop {
            let message = self.recv().await;
            if message["method"] == "event" && message["params"]["type"] == kind {
                return message["params"].clone();
            }
            self.seen.push(message);
        }
    }

    async fn server_request(&mut self, name: &str) -> Value {
        if let Some(at) = self.seen.iter().position(|m| m["method"] == name) {
            return self.seen.remove(at);
        }
        loop {
            let message = self.recv().await;
            if message["method"] == name {
                return message;
            }
            self.seen.push(message);
        }
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        self.seen.iter().filter(|m| m["params"]["type"] == kind).map(|m| m["params"].clone()).collect()
    }

    async fn create(&mut self, h: &Harness) -> String {
        let info = self.ok("session.create", json!({"cwd": h.work.display().to_string()})).await;
        info["session_id"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn protocol_errors_have_their_codes() {
    let h = harness();
    let mut c = h.connect();
    c.server.handle_line("{not json");
    let reply = c.recv().await;
    assert_eq!(reply["error"]["code"], PARSE_ERROR);
    assert_eq!(reply["id"], "");

    c.server.handle_message(json!([1, 2]));
    assert_eq!(c.recv().await["error"]["code"], INVALID_REQUEST);

    assert_eq!(c.err("no.such", json!({})).await["code"], METHOD_NOT_FOUND);
    let bad = c.err("session.info", json!({})).await;
    assert_eq!(bad["code"], INVALID_PARAMS);
    assert_eq!(bad["data"][0]["field"], "session_id");
    assert_eq!(c.err("session.info", json!({"session_id": "nope"})).await["code"], SESSION_NOT_FOUND);

    let pong = c.ok("ping", json!({})).await;
    assert_eq!(pong["pong"], true);

    // A notification (no id) gets no response.
    c.server.handle_message(json!({"jsonrpc": "2.0", "method": "ping"}));
    let after = c.ok("ping", json!({})).await;
    assert_eq!(after["pong"], true);
    assert!(c.seen.is_empty(), "{:?}", c.seen);
}

#[tokio::test]
async fn announce_and_system_info() {
    let h = harness();
    let mut c = h.connect();
    c.server.announce();
    let ready = c.recv().await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["protocol_version"], PROTOCOL_VERSION);
    let info = c.ok("system.info", json!({})).await;
    assert_eq!(info["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(info["profile"], "default");
}

#[tokio::test]
async fn a_turn_streams_events_and_ends_with_turn_complete() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    let started = c.ok("prompt.submit", json!({"session_id": sid, "text": "hello there"})).await;
    assert_eq!(started["accepted"], true);
    assert_eq!(started["queued"], false);
    let turn_id = started["turn_id"].as_str().unwrap().to_string();

    let start = c.event("turn.start").await;
    assert_eq!(start["payload"]["turn_id"], turn_id);
    assert_eq!(start["session_id"], sid);
    let done = c.event("turn.complete").await;
    assert_eq!(done["payload"]["turn_id"], turn_id);
    assert_eq!(done["payload"]["completed"], true);
    assert!(done["payload"]["final_response"].as_str().unwrap().contains("hello there"));
    assert!(done["payload"]["usage"]["prompt_tokens"].is_u64());
    // session.info comes just before turn.complete, and the session is idle by then.
    let infos = c.events("session.info");
    assert_eq!(infos.last().unwrap()["payload"]["busy"], false);
    assert!(!c.events("message.delta").is_empty());
    // Numbering only goes up.
    let seqs: Vec<u64> = c.seen.iter().filter_map(|m| m["params"]["seq"].as_u64()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert!(done["seq"].as_u64().unwrap() > *seqs.last().unwrap());

    let history = c.ok("session.history", json!({"session_id": sid})).await;
    let roles: Vec<&str> =
        history["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant"]);
    assert_eq!(history["messages"][0]["text"], "hello there");

    let empty = c.err("prompt.submit", json!({"session_id": sid, "text": "  "})).await;
    assert_eq!(empty["code"], REQUEST_FAILED);
}

#[tokio::test]
async fn busy_modes_queue_reject_and_steer() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.6"})).await;
    c.event("message.delta").await; // the model has its request

    let rejected =
        c.err("prompt.submit", json!({"session_id": sid, "text": "x", "busy_mode": "reject"})).await;
    assert_eq!(rejected["code"], SESSION_BUSY);
    let steered =
        c.ok("prompt.submit", json!({"session_id": sid, "text": "go left", "busy_mode": "steer"})).await;
    assert_eq!(steered["turn_id"], "");
    let queued =
        c.ok("prompt.submit", json!({"session_id": sid, "text": "second", "busy_mode": "queue"})).await;
    assert_eq!(queued["queued"], true);
    let second = queued["turn_id"].as_str().unwrap().to_string();
    let enq = c.event("queue.update").await;
    assert_eq!(enq["payload"]["event"], "enqueued");
    let listed = c.ok("queue.list", json!({"session_id": sid})).await;
    assert_eq!(listed["items"][0]["turn_id"], second);
    let bad = c.err("prompt.submit", json!({"session_id": sid, "text": "x", "busy_mode": "later"})).await;
    assert_eq!(bad["code"], INVALID_PARAMS);

    // The turn goes on until it has read what was added.
    let done = c.event("turn.complete").await;
    assert!(done["payload"]["final_response"].as_str().unwrap().contains("go left"), "{done}");
    let started = c.event("queue.update").await;
    assert_eq!(started["payload"]["event"], "started");
    let done = c.event("turn.complete").await;
    assert_eq!(done["payload"]["turn_id"], second);
}

#[tokio::test]
async fn queue_remove_and_clear() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.5"})).await;
    let a = c.ok("prompt.submit", json!({"session_id": sid, "text": "a"})).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "b"})).await;
    c.ok("queue.remove", json!({"session_id": sid, "turn_id": a["turn_id"]})).await;
    assert_eq!(
        c.err("queue.remove", json!({"session_id": sid, "turn_id": "zzz"})).await["code"],
        REQUEST_FAILED
    );
    assert_eq!(c.ok("queue.list", json!({"session_id": sid})).await["items"].as_array().unwrap().len(), 1);
    c.ok("queue.clear", json!({"session_id": sid})).await;
    assert!(c.ok("queue.list", json!({"session_id": sid})).await["items"].as_array().unwrap().is_empty());
    c.event("turn.complete").await;
    assert!(c.server.wait_idle(Duration::from_secs(5)).await);
    let kinds: Vec<String> = c
        .events("queue.update")
        .iter()
        .map(|e| e["payload"]["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["enqueued", "enqueued", "removed", "clear"]);
}

#[tokio::test]
async fn interrupt_mode_stops_the_running_turn_and_runs_the_new_one() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 5"})).await;
    c.event("turn.start").await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "now", "busy_mode": "interrupt"})).await;
    let first = c.event("turn.complete").await;
    assert_eq!(first["payload"]["interrupted"], true);
    let second = c.event("turn.complete").await;
    assert!(second["payload"]["final_response"].as_str().unwrap().contains("now"));
}

#[tokio::test]
async fn approvals_go_to_the_client_and_no_is_respected() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!terminal {\"command\": \"rm -rf build\"}"}))
        .await;
    let ask = c.server_request("approval.request").await;
    assert_eq!(ask["params"]["session_id"], sid);
    assert!(ask["params"]["command"].as_str().unwrap().contains("rm -rf build"));
    assert!(ask["params"]["choices"].as_array().unwrap().contains(&json!("deny")));
    assert!(ask["id"].as_str().unwrap().starts_with("srq-"));
    c.server.handle_message(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"choice": "deny"}}));
    let tool = c.event("tool.complete").await;
    assert_eq!(tool["payload"]["name"], "terminal");
    assert_eq!(tool["payload"]["failed"], true);
    c.event("turn.complete").await;
}

#[tokio::test]
async fn an_error_reply_to_an_approval_is_a_no() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!terminal {\"command\": \"rm -rf build\"}"}))
        .await;
    let ask = c.server_request("approval.request").await;
    c.server
        .handle_message(json!({"jsonrpc": "2.0", "id": ask["id"], "error": {"code": 1, "message": "no"}}));
    let tool = c.event("tool.complete").await;
    assert_eq!(tool["payload"]["failed"], true);
}

#[tokio::test]
async fn a_dropped_client_reattaches_and_gets_what_it_missed() {
    let h = harness();
    let mut first = h.connect();
    let sid = first.create(&h).await;
    first.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.4"})).await;
    let start = first.event("turn.start").await;
    let last_seq = start["seq"].as_u64().unwrap();
    first.server.close();
    assert_eq!(h.hub.detached.count(), 1);

    tokio::time::sleep(Duration::from_millis(700)).await; // the turn ends while nobody listens
    let mut second = h.connect();
    let attached = second.ok("session.attach", json!({"session_id": sid, "last_seq": last_seq})).await;
    assert_eq!(attached["complete"], true);
    let kinds: Vec<&str> =
        attached["events"].as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"turn.complete"), "{kinds:?}");
    assert!(!kinds.contains(&"turn.start"));
    assert_eq!(attached["session"]["session_id"], sid);
    // The session belongs to the new connection now.
    let done = second.ok("prompt.submit", json!({"session_id": sid, "text": "again"})).await;
    assert_eq!(done["accepted"], true);
    second.event("turn.complete").await;
}

/// The message that is sent next, without waiting for the answer.
fn send(c: &Client, method: &str, params: Value) {
    c.server.handle_message(json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_client_sends_takes_effect_in_the_order_it_was_sent() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 30"})).await;
    for n in 0..50 {
        send(&c, "prompt.submit", json!({"session_id": sid, "text": n.to_string()}));
    }
    let items = c.ok("queue.list", json!({"session_id": sid})).await["items"].clone();
    let texts: Vec<&str> = items.as_array().unwrap().iter().map(|i| i["text"].as_str().unwrap()).collect();
    assert_eq!(texts, (0..50).map(|n| n.to_string()).collect::<Vec<_>>());
    c.ok("queue.clear", json!({"session_id": sid})).await;
    c.ok("session.interrupt", json!({"session_id": sid})).await;
    c.event("turn.complete").await;
    // A stop sent right after a message stops that message.
    for _ in 0..20 {
        send(&c, "prompt.submit", json!({"session_id": sid, "text": "!sleep 30"}));
        send(&c, "session.interrupt", json!({"session_id": sid}));
        assert_eq!(c.event("turn.complete").await["payload"]["interrupted"], true);
    }
}

#[tokio::test]
async fn an_open_session_moves_to_the_connection_that_asks_for_it() {
    let h = harness();
    let (mut old, mut new) = (h.connect(), h.connect());
    let sid = old.create(&h).await;
    old.ok("prompt.submit", json!({"session_id": sid, "text": "!terminal {\"command\": \"rm -rf build\"}"}))
        .await;
    let asked = old.server_request("approval.request").await;
    // The connection may be dead without anybody having noticed.
    let attached = new.ok("session.attach", json!({"session_id": sid, "last_seq": 0})).await;
    assert_eq!(attached["session"]["busy"], true);
    assert!(attached["events"].as_array().unwrap().iter().any(|e| e["type"] == "turn.start"));
    // The question that is still open is asked where the client is now.
    let again = new.server_request("approval.request").await;
    assert_eq!(again["params"], asked["params"]);
    old.server.handle_message(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"choice": "once"}}));
    new.server.handle_message(json!({"jsonrpc": "2.0", "id": again["id"], "result": {"choice": "deny"}}));
    assert_eq!(new.event("tool.complete").await["payload"]["failed"], true);
    new.event("turn.complete").await;
    // The old connection was told, and has nothing to do with the session any more.
    assert!(old.event("error").await["payload"]["message"].as_str().unwrap().contains("another window"));
    assert_eq!(old.err("session.info", json!({"session_id": sid})).await["code"], SESSION_NOT_FOUND);
    old.server.close();
    assert_eq!(h.hub.detached.count(), 0);
    new.ok("session.info", json!({"session_id": sid})).await;
}

#[tokio::test]
async fn a_question_waits_for_a_client_that_comes_back() {
    let h = harness();
    let (mut first, mut second) = (h.connect(), h.connect());
    let sid = first.create(&h).await;
    first
        .ok("prompt.submit", json!({"session_id": sid, "text": "!terminal {\"command\": \"rm -rf build\"}"}))
        .await;
    first.server_request("approval.request").await;
    first.server.close();
    second.ok("session.attach", json!({"session_id": sid, "last_seq": 0})).await;
    let again = second.server_request("approval.request").await;
    second.server.handle_message(json!({"jsonrpc": "2.0", "id": again["id"], "result": {"choice": "deny"}}));
    second.event("turn.complete").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conversation_is_open_only_once() {
    let h = harness();
    let (mut a, mut b) = (h.connect(), h.connect());
    let sid = a.create(&h).await;
    a.ok("prompt.submit", json!({"session_id": sid, "text": "hello"})).await;
    a.event("turn.complete").await;
    let stored = a.ok("session.info", json!({"session_id": sid})).await["stored_session_id"].clone();

    // Opened again, in this window or another one, it is the same session.
    a.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 1"})).await;
    assert_eq!(a.ok("session.create", json!({"resume": stored})).await["session_id"], sid);
    let info = b.ok("session.create", json!({"resume": stored})).await;
    assert_eq!((info["session_id"].as_str(), info["busy"].as_bool()), (Some(sid.as_str()), Some(true)));
    // Somewhere else it would be another agent on the same conversation.
    let elsewhere = json!({"resume": stored, "cwd": h.work.display().to_string()});
    assert_eq!(b.err("session.create", elsewhere.clone()).await["code"], REQUEST_FAILED);
    assert_eq!(b.err("session.delete", json!({"stored_session_id": stored})).await["code"], REQUEST_FAILED);
    b.event("turn.complete").await;

    // A session that only waits for its client is no reason to refuse.
    b.server.close();
    let mut c = h.connect();
    let fresh = c.ok("session.create", elsewhere).await["session_id"].as_str().unwrap().to_string();
    assert_ne!(fresh, sid);
    c.ok("session.close", json!({"session_id": fresh})).await;

    // Asked for twice at the same time.
    let mut d = h.connect();
    let resume = json!({"resume": stored});
    let (one, two) =
        tokio::join!(c.ok("session.create", resume.clone()), d.ok("session.create", resume.clone()));
    assert_eq!(one["session_id"], two["session_id"]);
    assert_eq!(h.hub.sessions().len(), 1);
}

/// A client that comes back again and again, while events are sent without a pause, gets every
/// one of them once and in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_moves_misses_and_repeats_nothing() {
    let h = harness();
    h.hub.log.lock().unwrap().per_session = 100_000;
    let mut c = h.connect();
    let sid = c.create(&h).await;
    let session = c.server.get_session(&sid).unwrap();
    let telling = std::thread::spawn(move || (0..3000).for_each(|_| session.emit_info()));
    let mut seen: Vec<u64> = Vec::new();
    for round in 0..60 {
        // It has read some of what came, and not the rest.
        for _ in 0..20 {
            if let Ok(message) = c.rx.try_recv() {
                seen.push(message["params"]["seq"].as_u64().unwrap());
            }
        }
        let old = std::mem::replace(&mut c, h.connect());
        if round % 2 == 0 {
            old.server.close();
        }
        let last = seen.last().copied().unwrap_or(0);
        let back = c.ok("session.attach", json!({"session_id": sid, "last_seq": last})).await;
        assert!(c.seen.is_empty(), "nothing arrives before what was missed");
        seen.extend(back["events"].as_array().unwrap().iter().map(|e| e["seq"].as_u64().unwrap()));
    }
    telling.join().unwrap();
    while let Ok(message) = c.rx.try_recv() {
        seen.push(message["params"]["seq"].as_u64().unwrap());
    }
    let (all, _) = h.hub.log.lock().unwrap().missed(&sid, 0);
    assert_eq!(seen, all.iter().map(|e| e["seq"].as_u64().unwrap()).collect::<Vec<_>>());
}

#[tokio::test]
async fn what_a_background_subagent_does_after_the_turn_is_told() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    let task = json!({"tasks": [{"goal": "!sleep 0.4"}], "background": true});
    c.ok("prompt.submit", json!({"session_id": sid, "text": format!("!delegate_task {task}")})).await;
    c.event("turn.complete").await;
    c.seen.clear();
    while c.event("subagent.update").await["payload"]["event"] != "complete" {}
}

#[tokio::test]
async fn without_a_grace_period_a_dropped_session_closes() {
    let h = harness_with(Duration::ZERO);
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.server.close();
    assert_eq!(h.hub.detached.count(), 0);
    let mut again = h.connect();
    assert_eq!(again.err("session.attach", json!({"session_id": sid})).await["code"], SESSION_NOT_FOUND);
}

#[test]
fn event_log_reports_holes() {
    let mut log = EventLog::new(2, 2);
    let push = |log: &mut EventLog, sid: &str| {
        let seq = log.next_seq();
        log.remember(&json!({"type": "x", "session_id": sid, "payload": {}, "seq": seq}));
    };
    push(&mut log, "a"); // 1
    push(&mut log, "a"); // 2
    push(&mut log, "a"); // 3: 1 is dropped
    assert_eq!(log.missed("a", 3), (vec![], true));
    let (events, complete) = log.missed("a", 1);
    assert!(complete);
    assert_eq!(events.len(), 2);
    assert!(!log.missed("a", 0).1);
    push(&mut log, "b"); // 4
    push(&mut log, "c"); // 5: evicts a
    assert!(!log.missed("a", 2).1);
    assert!(!log.missed("zzz", 0).1);
    // Connection events are not kept.
    log.remember(&json!({"type": "gateway.ready", "session_id": "", "seq": 9}));
    assert!(!log.missed("", 0).1);
}

#[tokio::test]
async fn slash_commands_run_and_busy_ones_wait() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    let help = c.ok("slash.exec", json!({"session_id": sid, "command": "/help"})).await;
    assert!(help["text"].as_str().unwrap().contains("/goal"));
    assert!(help["action"].is_null());
    let title = c.ok("slash.exec", json!({"session_id": sid, "command": "title Berkebun"})).await;
    assert!(title["text"].as_str().unwrap().contains("Berkebun"), "{title}");
    assert_eq!(c.ok("session.title", json!({"session_id": sid})).await["title"], "Berkebun");

    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.5"})).await;
    let busy = c.err("slash.exec", json!({"session_id": sid, "command": "/new"})).await;
    assert_eq!(busy["code"], SESSION_BUSY);
    let status = c.ok("slash.exec", json!({"session_id": sid, "command": "/status"})).await;
    assert!(status["text"].as_str().unwrap().contains("Session"));
    let queued = c.ok("slash.exec", json!({"session_id": sid, "command": "/queue later please"})).await;
    assert_eq!(queued["action"], "queue");
    assert!(!queued["turn_id"].as_str().unwrap().is_empty());
    c.event("turn.complete").await;
    let next = c.event("turn.complete").await;
    assert!(next["payload"]["final_response"].as_str().unwrap().contains("later please"));

    let catalog = c.ok("commands.catalog", json!({})).await;
    assert!(catalog["commands"].as_array().unwrap().iter().any(|e| e["name"] == "rollback"));
    let complete = c.ok("complete.slash", json!({"prefix": "/go"})).await;
    assert_eq!(complete["items"][0]["name"], "goal");
}

#[tokio::test]
async fn stored_sessions_list_rename_pin_export_and_delete() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "kebun tomat"})).await;
    c.event("turn.complete").await;
    let stored = c.ok("session.info", json!({"session_id": sid})).await["stored_session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let list = c.ok("session.list", json!({})).await;
    assert!(list["sessions"].as_array().unwrap().iter().any(|s| s["id"] == stored));
    let renamed = c.ok("session.rename", json!({"stored_session_id": stored, "title": "Tomat"})).await;
    assert_eq!(renamed["title"], "Tomat");
    assert_eq!(c.ok("session.title", json!({"session_id": sid})).await["title"], "Tomat");
    c.ok("session.pin", json!({"stored_session_id": stored, "pinned": true})).await;
    let pinned = c.ok("session.list", json!({})).await;
    assert_eq!(pinned["sessions"][0]["pinned"], true);
    let hits = c.ok("session.search", json!({"query": "tomat"})).await;
    assert!(hits["hits"].as_array().unwrap().iter().any(|h| h["stored_session_id"] == stored));
    let export = c.ok("session.export", json!({"stored_session_id": stored})).await;
    let doc: Value = serde_json::from_str(export["content"].as_str().unwrap()).unwrap();
    assert_eq!(doc["session"]["id"], stored);
    assert_eq!(export["count"], 2);

    assert_eq!(c.err("session.delete", json!({"stored_session_id": stored})).await["code"], REQUEST_FAILED);
    c.ok("session.close", json!({"session_id": sid})).await;
    c.ok("session.delete", json!({"stored_session_id": stored})).await;
    assert_eq!(
        c.err("session.pin", json!({"stored_session_id": stored, "pinned": false})).await["code"],
        REQUEST_FAILED
    );
}

#[tokio::test]
async fn config_set_needs_confirm_for_security_keys() {
    let h = harness();
    let mut c = h.connect();
    let refused = c.err("config.set", json!({"key": "approvals.mode", "value": "auto"})).await;
    assert!(refused["message"].as_str().unwrap().contains("confirm"));
    c.ok("config.set", json!({"key": "approvals.mode", "value": "auto", "confirm": true})).await;
    assert_eq!(c.ok("config.get", json!({"key": "approvals.mode"})).await["value"], "auto");
    c.ok("config.set", json!({"key": "display.busy_input_mode", "value": "reject"})).await;
    assert_eq!(c.err("config.set", json!({"key": "_x", "value": 1})).await["code"], REQUEST_FAILED);
    let list = c.ok("config.list", json!({})).await;
    let entry =
        list["entries"].as_array().unwrap().iter().find(|e| e["key"] == "approvals.mode").unwrap().clone();
    assert_eq!(entry["sensitive"], true);
    assert_eq!(entry["value"], "auto");

    // The new default busy mode applies to the next line.
    let sid = c.create(&h).await;
    c.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.3"})).await;
    assert_eq!(c.err("prompt.submit", json!({"session_id": sid, "text": "x"})).await["code"], SESSION_BUSY);
}

#[tokio::test]
async fn credentials_are_stored_but_never_read_back() {
    let h = harness();
    let mut c = h.connect();
    let unknown = c.err("credentials.set", json!({"name": "WHATEVER", "value": "x"})).await;
    assert_eq!(unknown["code"], REQUEST_FAILED);
    let set = c.ok("credentials.set", json!({"name": "openrouter_api_key", "value": "sk-test-1"})).await;
    let entry = set["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "OPENROUTER_API_KEY")
        .unwrap()
        .clone();
    assert_eq!(entry["filled"], true);
    assert!(!set.to_string().contains("sk-test-1"));
    let env = std::fs::read_to_string(h.hub.factory.paths().env_file()).unwrap();
    assert!(env.contains("OPENROUTER_API_KEY=sk-test-1"));
    c.ok("credentials.delete", json!({"name": "OPENROUTER_API_KEY"})).await;
    assert_eq!(
        c.err("credentials.delete", json!({"name": "OPENROUTER_API_KEY"})).await["code"],
        REQUEST_FAILED
    );
}

#[tokio::test]
async fn attachments_memory_and_the_later_features() {
    use base64::Engine;
    let h = harness();
    let mut c = h.connect();
    let data = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nrest");
    let saved = c.ok("attachment.save", json!({"name": "../a b.png", "data": data})).await;
    assert_eq!(saved["name"], "a_b.png");
    assert_eq!(saved["image"], true);
    assert!(std::path::Path::new(saved["path"].as_str().unwrap()).is_file());
    assert_eq!(c.err("attachment.save", json!({"name": "x", "data": "%%%"})).await["code"], REQUEST_FAILED);

    let added = c.ok("memory.set", json!({"action": "add", "target": "user", "content": "Suka kopi"})).await;
    assert_eq!(added["success"], true);
    assert_eq!(c.ok("memory.get", json!({})).await["user"][0], "Suka kopi");

    assert!(c.ok("plugins.list", json!({})).await["plugins"].as_array().unwrap().is_empty());
    assert_eq!(c.err("cron.create", json!({})).await["code"], INVALID_PARAMS);
    let tools = c.ok("tools.list", json!({})).await;
    assert!(tools["toolsets"].as_array().unwrap().len() > 3);
}

#[tokio::test]
async fn the_log_is_shown_by_level_from_its_end() {
    let h = harness();
    let mut c = h.connect();
    assert!(c.ok("logs.tail", json!({"lines": 5})).await["lines"].as_array().unwrap().is_empty());
    let file = h.hub.factory.paths().log_file();
    let mut log = String::new();
    for n in 0..30_000 {
        log += &format!("2026-12-22T09:00:00.000000Z  INFO clite: step {n}\n");
        if n % 10_000 == 0 {
            log += &format!("2026-12-22T09:00:00.000000Z ERROR clite: broke {n}\n  because of this\n");
        }
    }
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, log).unwrap();
    let all = c.ok("logs.tail", json!({"lines": 2})).await;
    assert!(all["lines"][1].as_str().unwrap().ends_with("step 29999"));
    assert_eq!((all["lines"].as_array().unwrap().len(), all["truncated"].as_bool()), (2, Some(true)));
    for only in [json!({"source": "errors"}), json!({"level": "error"})] {
        let shown = c.ok("logs.tail", only).await;
        let lines: Vec<&str> =
            shown["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        assert_eq!(lines.len(), 6, "{lines:?}");
        assert!(lines[4].ends_with("broke 20000") && lines[5].trim() == "because of this", "{lines:?}");
    }
    assert!(c.ok("logs.tail", json!({"level": "warning"})).await["lines"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn an_attachment_may_be_as_large_as_its_kind_allows_and_is_private() {
    use base64::Engine;
    let h = harness();
    let config = format!("{QUIET}attachments:\n  max_bytes: 100\n  max_pdf_bytes: 200\n");
    std::fs::write(h.hub.factory.paths().config_file(), config).unwrap();
    let mut c = h.connect();
    let file = |start: &str, len: usize| {
        let bytes = format!("{start:x<len$}");
        json!({"name": "a b.pdf", "data": base64::engine::general_purpose::STANDARD.encode(bytes)})
    };
    assert_eq!(c.err("attachment.save", file("text", 150)).await["code"], REQUEST_FAILED);
    assert_eq!(c.err("attachment.save", file("%PDF-1.7", 250)).await["code"], REQUEST_FAILED);
    let saved = c.ok("attachment.save", file("%PDF-1.7", 150)).await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = std::path::Path::new(saved["path"].as_str().unwrap());
        let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(path), mode(path.parent().unwrap())), (0o600, 0o700));
    }
}

#[tokio::test]
async fn a_goal_status_reaches_the_client_as_its_own_kind() {
    let h = harness();
    let mut c = h.connect();
    let sid = c.create(&h).await;
    let session = c.server.get_session(&sid).unwrap();
    session.runtime.set_goal("say hi");
    c.ok("prompt.submit", json!({"session_id": sid, "text": "hi"})).await;
    c.event("turn.complete").await;
    let statuses = c.events("status.update");
    assert!(statuses.iter().any(|s| s["payload"]["kind"] == "goal"), "{statuses:?}");
}

#[tokio::test]
async fn scheduled_jobs_over_rpc() {
    let h = harness();
    let mut c = h.connect();
    assert!(c.ok("cron.list", json!({})).await["jobs"].as_array().unwrap().is_empty());
    assert!(c.ok("cron.history", json!({})).await["entries"].as_array().unwrap().is_empty());
    let job = c
        .ok(
            "cron.create",
            json!({"prompt": "check the disks", "schedule": "every 2h", "name": "disks", "repeat": 3}),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    assert_eq!(
        (job["schedule_display"].as_str(), job["deliver"].as_str()),
        (Some("every 2h"), Some("local"))
    );
    assert_eq!((job["enabled"].as_bool(), job["run_count"].as_i64()), (Some(true), Some(0)));
    assert!(job["last_status"].is_null() && job["next_run_at"].as_f64().is_some());
    let failed = c.err("cron.create", json!({"prompt": "x", "schedule": "whenever"})).await;
    assert_eq!(failed["code"], REQUEST_FAILED);
    assert!(failed["message"].as_str().unwrap().contains("cannot read schedule"));

    let paused = c.ok("cron.action", json!({"job_id": &id[..4], "action": "pause"})).await;
    assert_eq!(paused["jobs"][0]["enabled"], false);
    assert_eq!(
        c.err("cron.action", json!({"job_id": id, "action": "explode"})).await["code"],
        INVALID_PARAMS
    );
    assert_eq!(
        c.err("cron.action", json!({"job_id": "zzzz", "action": "run"})).await["code"],
        REQUEST_FAILED
    );

    // A run's output and history, as the scheduler leaves them.
    let paths = h.hub.factory.paths();
    let store = clite_cron::JobStore::for_home(&paths, &h.hub.factory.config());
    let out =
        store.save_output(&id, "Disk sda: 40% used. api_key=sk-fake-test-token-not-real-000", 1.0).unwrap();
    store.mark_finished(&id, "ok", None, Some(&out.display().to_string()));
    clite_cron::CronHistory::new(&store.directory).record(json!({
        "job_id": id, "started_at": 1.0, "duration_seconds": 0.5, "status": "ok",
        "usage": {"input_tokens": 3}, "output_path": out.display().to_string(), "error": null,
        "script_error": null, "verification": {"ok": true},
    }));
    let output = c.ok("cron.output", json!({"job_id": id})).await;
    let content = output["content"].as_str().unwrap();
    assert!(content.starts_with("Disk sda: 40% used.") && !content.contains("fake-test-token"), "{content}");
    assert_eq!(output["truncated"], false);
    let entries = c.ok("cron.history", json!({"job_id": &id[..3]})).await["entries"].clone();
    assert_eq!(entries[0]["usage"]["input_tokens"], 3);
    assert!(entries[0].get("verification").is_none());
    assert_eq!(c.ok("cron.list", json!({})).await["jobs"][0]["last_status"], "ok");

    let removed = c.ok("cron.action", json!({"job_id": id, "action": "remove"})).await;
    assert!(removed["jobs"].as_array().unwrap().is_empty());
    assert_eq!(c.err("cron.output", json!({"job_id": id})).await["code"], REQUEST_FAILED);
}
