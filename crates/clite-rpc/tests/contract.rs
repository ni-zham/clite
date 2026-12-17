//! The wire contract every front-end is built against: `contracts.generated.ts` of the Python
//! tree, copied unchanged into `tests/fixtures/`. These tests read the method, event and
//! server-request names from that file and check that this server answers every method, can
//! send every event, and that what it sends has the fields and types the contract promises.
//!
//! Extra fields are allowed (the Rust server adds a few, see the crate docs); a missing
//! required field or a value of the wrong type is not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use clite_rpc::hub::DefaultFactory;
use clite_rpc::protocol::{self, METHOD_NOT_FOUND};
use clite_rpc::{ChannelTransport, Hub, HubOptions, RpcServer};

const CONTRACT: &str = include_str!("fixtures/contracts.generated.ts");

/// One field of an interface: name, whether it is optional, its TypeScript type.
type Field = (String, bool, String);

// ── reading the contract ─────────────────────────────────────────────────────────────────

struct Contract {
    version: u64,
    methods: Vec<String>,
    events: Vec<String>,
    server_requests: Vec<String>,
    /// interface name -> [(field, optional, type)]
    interfaces: BTreeMap<String, Vec<Field>>,
    /// `export type X = ...` aliases.
    aliases: BTreeMap<String, String>,
    /// method -> (params type, result type)
    signatures: BTreeMap<String, (String, String)>,
    /// event type -> payload type
    payloads: BTreeMap<String, String>,
}

fn string_list(source: &str, constant: &str) -> Vec<String> {
    let marker = format!("export const {constant} = [");
    let start = source.find(&marker).unwrap_or_else(|| panic!("{constant} missing")) + marker.len();
    let end = start + source[start..].find(']').unwrap();
    source[start..end]
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The `"name": X;` or `"name": { params: P; result: R };` lines of one `export interface`.
fn block<'a>(source: &'a str, name: &str) -> Vec<&'a str> {
    let marker = format!("export interface {name} {{");
    let start = source.find(&marker).unwrap_or_else(|| panic!("interface {name} missing"));
    source[start + marker.len()..]
        .lines()
        .take_while(|l| *l != "}")
        .map(str::trim)
        .filter(|l| l.starts_with('"'))
        .collect()
}

fn parse_contract() -> Contract {
    let source = CONTRACT;
    let version = source
        .lines()
        .find_map(|l| l.strip_prefix("export const PROTOCOL_VERSION = "))
        .and_then(|v| v.trim_end_matches(';').parse().ok())
        .expect("PROTOCOL_VERSION");
    let mut interfaces = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    let mut current: Option<(String, Vec<Field>)> = None;
    for line in source.lines() {
        if let Some(rest) = line.strip_prefix("export interface ") {
            let name = rest.trim_end_matches(" {").trim().to_string();
            current = Some((name, Vec::new()));
            continue;
        }
        if let Some(rest) = line.strip_prefix("export type ")
            && let Some((name, ty)) = rest.split_once(" = ")
            && !ty.starts_with('{')
            && !ty.starts_with("keyof")
        {
            aliases.insert(name.trim().to_string(), ty.trim_end_matches(';').trim().to_string());
            continue;
        }
        if line == "}" {
            if let Some((name, fields)) = current.take() {
                interfaces.insert(name, fields);
            }
            continue;
        }
        let Some((_, fields)) = current.as_mut() else { continue };
        let field = line.trim();
        if field.starts_with("/**") || field.starts_with('"') || field.is_empty() {
            continue;
        }
        let (name, ty) = field.split_once(": ").unwrap_or_else(|| panic!("odd field line {field:?}"));
        let optional = name.ends_with('?');
        fields.push((name.trim_end_matches('?').to_string(), optional, ty.trim_end_matches(';').to_string()));
    }
    let mut signatures = BTreeMap::new();
    for line in block(source, "Methods") {
        let (name, rest) = line.split_once(": {").unwrap();
        let params = rest.split("params: ").nth(1).unwrap().split(';').next().unwrap().trim();
        let result = rest.split("result: ").nth(1).unwrap().split(' ').next().unwrap().trim();
        signatures.insert(name.trim_matches('"').to_string(), (params.to_string(), result.to_string()));
    }
    let mut payloads = BTreeMap::new();
    for line in block(source, "Events") {
        let (name, ty) = line.split_once(": ").unwrap();
        payloads.insert(name.trim_matches('"').to_string(), ty.trim_end_matches(';').to_string());
    }
    Contract {
        version,
        methods: string_list(source, "METHOD_NAMES"),
        events: string_list(source, "EVENT_TYPES"),
        server_requests: string_list(source, "SERVER_REQUEST_NAMES"),
        interfaces,
        aliases,
        signatures,
        payloads,
    }
}

/// Split a TypeScript type at its top-level `|`.
fn alternatives(ty: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in ty.char_indices() {
        match c {
            '(' | '<' | '{' => depth += 1,
            ')' | '>' | '}' => depth -= 1,
            '|' if depth == 0 => {
                parts.push(ty[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(ty[start..].trim());
    parts
}

impl Contract {
    /// Problems with `value` as a `ty`, each prefixed by where it was found.
    fn check(&self, ty: &str, value: &Value, at: &str, problems: &mut Vec<String>) {
        let options = alternatives(ty);
        if options.len() > 1 {
            let fits = options.iter().any(|t| {
                let mut p = Vec::new();
                self.check(t, value, at, &mut p);
                p.is_empty()
            });
            if !fits {
                problems.push(format!("{at}: {value} is not {ty}"));
            }
            return;
        }
        let ty = ty.trim();
        if let Some(inner) = ty.strip_suffix("[]") {
            let inner = inner.trim_start_matches('(').trim_end_matches(')');
            match value.as_array() {
                Some(items) => {
                    for (i, item) in items.iter().enumerate() {
                        self.check(inner, item, &format!("{at}[{i}]"), problems);
                    }
                }
                None => problems.push(format!("{at}: {value} is not an array")),
            }
            return;
        }
        let ok = match ty {
            "string" => value.is_string(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            "unknown" | "any" => true,
            t if t.starts_with("Record<") => value.is_object(),
            t if t.starts_with('"') => value.as_str() == Some(t.trim_matches('"')),
            t if self.aliases.contains_key(t) => {
                self.check(&self.aliases[t].clone(), value, at, problems);
                return;
            }
            t if self.interfaces.contains_key(t) => {
                let Some(object) = value.as_object() else {
                    problems.push(format!("{at}: {value} is not an object ({t})"));
                    return;
                };
                for (field, optional, field_ty) in &self.interfaces[t] {
                    match object.get(field) {
                        None if *optional => {}
                        None => problems.push(format!("{at}.{field}: missing ({t})")),
                        Some(v) => self.check(field_ty, v, &format!("{at}.{field}"), problems),
                    }
                }
                return;
            }
            other => panic!("the test does not know the type {other:?}"),
        };
        if !ok {
            problems.push(format!("{at}: {value} is not {ty}"));
        }
    }

    fn assert_fits(&self, ty: &str, value: &Value, at: &str) {
        let mut problems = Vec::new();
        self.check(ty, value, at, &mut problems);
        assert!(
            problems.is_empty(),
            "{at} does not fit the contract:\n{}\nvalue: {value:#}",
            problems.join("\n")
        );
    }

    fn assert_result(&self, method: &str, value: &Value) {
        let (_, result) = &self.signatures[method];
        self.assert_fits(result, value, method);
    }
}

// ── a server to talk to ──────────────────────────────────────────────────────────────────

const QUIET: &str = "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n\
hooks:\n  pre_tool_call:\n    - command: ./guard.sh\n      matcher: terminal\n      timeout: 5\n";

struct Harness {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    work: std::path::PathBuf,
    server: Arc<RpcServer>,
    rx: UnboundedReceiver<Value>,
}

fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join("config.yaml"), QUIET).unwrap();
    let mut factory = DefaultFactory::new(clite_core::Paths::at(&home));
    factory.provider = Some("mock".into());
    let hub =
        Hub::new(Arc::new(factory), HubOptions { grace: Duration::from_secs(5), ..HubOptions::default() });
    let (transport, rx) = ChannelTransport::new();
    let server = RpcServer::new(hub, transport, "test");
    Harness { _dir: dir, home, work, server, rx }
}

impl Harness {
    async fn ok(&self, method: &str, params: Value) -> Value {
        match self.server.call(method, params).await {
            Ok(v) => v,
            Err(e) => panic!("{method} failed: {} {}", e.code, e.message),
        }
    }

    /// Every event up to and including `turn.complete`.
    async fn events_until_complete(&mut self) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(20), self.rx.recv())
                .await
                .expect("timed out waiting for turn.complete")
                .expect("transport closed");
            if message["method"] != "event" {
                continue;
            }
            let params = message["params"].clone();
            let done = params["type"] == "turn.complete";
            seen.push(params);
            if done {
                return seen;
            }
        }
    }
}

// ── the tests ────────────────────────────────────────────────────────────────────────────

fn set(names: &[impl AsRef<str>]) -> BTreeSet<String> {
    names.iter().map(|n| n.as_ref().to_string()).collect()
}

#[test]
fn the_server_knows_exactly_the_names_the_contract_lists() {
    let contract = parse_contract();
    assert_eq!(contract.version, protocol::PROTOCOL_VERSION);
    assert_eq!(set(&contract.methods), set(protocol::METHOD_NAMES));
    assert_eq!(set(&contract.events), set(protocol::EVENT_TYPES));
    assert_eq!(set(&contract.server_requests), set(protocol::SERVER_REQUEST_NAMES));
    // The parser read every method and event signature, and every type they use exists.
    assert_eq!(set(&contract.methods), contract.signatures.keys().cloned().collect());
    assert_eq!(set(&contract.events), contract.payloads.keys().cloned().collect());
    let known =
        |t: &str| t == "Empty" || contract.interfaces.contains_key(t) || contract.aliases.contains_key(t);
    for (method, (params, result)) in &contract.signatures {
        assert!(known(params) && known(result), "{method}: {params} / {result}");
    }
}

#[tokio::test]
async fn every_method_has_a_handler() {
    let contract = parse_contract();
    let h = harness();
    for method in &contract.methods {
        // Empty params: a method that needs some answers "invalid params", never "unknown".
        if let Err(e) = h.server.call(method, json!({})).await {
            assert_ne!(e.code, METHOD_NOT_FOUND, "{method} has no handler");
            assert!(!e.message.contains("not in this build"), "{method} is a stub: {}", e.message);
        }
    }
}

/// Every event the contract lists is sent from somewhere in the server crates.
#[test]
fn every_event_is_emitted_somewhere() {
    let contract = parse_contract();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut source = String::new();
    for dir in [root.join("src"), root.join("../clite-server/src")] {
        let mut stack = vec![dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                if path.is_dir() {
                    stack.push(path);
                } else if name.ends_with(".rs") && !name.contains("tests") && name != "protocol.rs" {
                    source.push_str(&std::fs::read_to_string(&path).unwrap());
                }
            }
        }
    }
    for event in contract.events.iter().chain(&contract.server_requests) {
        assert!(source.contains(&format!("\"{event}\"")), "nothing sends {event}");
    }
}

#[tokio::test]
async fn results_have_the_shape_the_contract_promises() {
    let contract = parse_contract();
    let h = harness();
    let work = h.work.display().to_string();

    for method in [
        "ping",
        "system.info",
        "profiles.list",
        "session.list",
        "commands.catalog",
        "config.get",
        "config.list",
        "providers.list",
        "tools.list",
        "skills.list",
        "plugins.list",
        "credentials.list",
        "memory.get",
        "hooks.status",
        "mcp.status",
        "cron.list",
        "cron.history",
        "logs.tail",
    ] {
        let value = h.ok(method, json!({})).await;
        contract.assert_result(method, &value);
    }
    contract.assert_result("model.list", &h.ok("model.list", json!({"provider": "mock"})).await);
    contract.assert_result("complete.slash", &h.ok("complete.slash", json!({"prefix": "/he"})).await);
    contract.assert_result("config.get", &h.ok("config.get", json!({"key": "model.default"})).await);
    contract.assert_result("session.search", &h.ok("session.search", json!({"query": "nothing"})).await);
    contract.assert_result(
        "attachment.save",
        &h.ok("attachment.save", json!({"name": "note.txt", "data": "aGVsbG8=", "mime": "text/plain"})).await,
    );
    contract.assert_result(
        "memory.set",
        &h.ok("memory.set", json!({"action": "add", "target": "memory", "content": "likes tea"})).await,
    );

    let info = h.ok("session.create", json!({"cwd": work})).await;
    contract.assert_result("session.create", &info);
    let sid = info["session_id"].as_str().unwrap().to_string();
    let r = json!({"session_id": sid});
    for method in ["session.info", "session.history", "session.title", "session.usage", "queue.list"] {
        contract.assert_result(method, &h.ok(method, r.clone()).await);
    }
    contract.assert_result("tools.list", &h.ok("tools.list", r.clone()).await);
    contract.assert_result("commands.catalog", &h.ok("commands.catalog", r.clone()).await);
    contract.assert_result(
        "slash.exec",
        &h.ok("slash.exec", json!({"session_id": sid, "command": "/help"})).await,
    );
    contract.assert_result(
        "session.title",
        &h.ok("session.title", json!({"session_id": sid, "title": "contract check"})).await,
    );
}

#[tokio::test]
async fn a_turn_sends_events_the_contract_describes() {
    let contract = parse_contract();
    let mut h = harness();
    h.server.announce();
    let info = h.ok("session.create", json!({"cwd": h.work.display().to_string()})).await;
    let sid = info["session_id"].as_str().unwrap().to_string();
    std::fs::write(h.work.join("note.txt"), "a line to read\n").unwrap();
    let path = h.work.join("note.txt").display().to_string();
    let submitted = h
        .ok(
            "prompt.submit",
            json!({"session_id": sid, "text": format!("!read_file {}", json!({"path": path}))}),
        )
        .await;
    contract.assert_result("prompt.submit", &submitted);

    let mut events = h.events_until_complete().await;
    // A second, queued turn shows the queue events.
    let first = h.ok("prompt.submit", json!({"session_id": sid, "text": "!sleep 0.3"})).await;
    assert_eq!(first["queued"], false);
    let queued =
        h.ok("prompt.submit", json!({"session_id": sid, "text": "after", "busy_mode": "queue"})).await;
    assert_eq!(queued["queued"], true);
    events.extend(h.events_until_complete().await);
    events.extend(h.events_until_complete().await);

    let mut kinds = BTreeSet::new();
    for event in &events {
        let kind = event["type"].as_str().unwrap().to_string();
        let payload_ty =
            contract.payloads.get(&kind).unwrap_or_else(|| panic!("{kind} is not in the contract"));
        contract.assert_fits(payload_ty, &event["payload"], &kind);
        assert!(event["session_id"].is_string() && event["seq"].is_u64(), "{event}");
        kinds.insert(kind);
    }
    for expected in [
        "gateway.ready",
        "session.info",
        "turn.start",
        "turn.step",
        "message.delta",
        "message.complete",
        "tool.start",
        "tool.complete",
        "queue.update",
        "turn.complete",
    ] {
        assert!(kinds.contains(expected), "no {expected} event in {kinds:?}");
    }

    let stored = h.ok("session.info", json!({"session_id": sid})).await["stored_session_id"].clone();
    contract
        .assert_result("session.export", &h.ok("session.export", json!({"stored_session_id": stored})).await);
    let list = h.ok("session.list", json!({})).await;
    contract.assert_result("session.list", &list);
    assert!(!list["sessions"].as_array().unwrap().is_empty());
    contract.assert_result("session.close", &h.ok("session.close", json!({"session_id": sid})).await);
}

#[tokio::test]
async fn plugins_and_hooks_come_from_the_home() {
    let contract = parse_contract();
    let h = harness();
    let plugin = h.home.join("plugins").join("hello");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: hello\nversion: 1.0.0\ndescription: says hello\nhooks:\n  on_session_start:\n    - command: ./hi.sh\n",
    )
    .unwrap();

    let listed = h.ok("plugins.list", json!({})).await;
    contract.assert_result("plugins.list", &listed);
    assert_eq!(listed["plugins"][0]["name"], "hello");
    assert_eq!(listed["plugins"][0]["status"], "not_enabled");

    let enabled = h.ok("plugins.set_enabled", json!({"name": "hello", "enabled": true})).await;
    contract.assert_result("plugins.set_enabled", &enabled);
    assert_eq!(enabled["plugins"][0]["status"], "loaded");
    let disabled = h.ok("plugins.set_enabled", json!({"name": "hello", "enabled": false})).await;
    assert_eq!(disabled["plugins"][0]["status"], "disabled");
    let missing = h.server.call("plugins.set_enabled", json!({"name": "nope", "enabled": true})).await;
    assert!(missing.unwrap_err().message.contains("no plugin named"));

    let hooks = h.ok("hooks.status", json!({})).await;
    contract.assert_result("hooks.status", &hooks);
    assert_eq!(hooks["hooks"][0]["event"], "pre_tool_call");
    assert_eq!(hooks["hooks"][0]["matcher"], "terminal");
    assert_eq!(hooks["hooks"][0]["approved"], false);
    assert_eq!(hooks["pending"], 1);

    let mcp = h.ok("mcp.status", json!({})).await;
    contract.assert_result("mcp.status", &mcp);
    assert_eq!(mcp["configured"], 0);
}

#[test]
fn the_shape_check_catches_what_is_wrong() {
    let contract = parse_contract();
    let mut problems = Vec::new();
    contract.check("PluginsListResult", &json!({"plugins": [{"name": "x"}]}), "p", &mut problems);
    assert!(problems.iter().any(|p| p.contains("p.plugins[0].version: missing")), "{problems:?}");
    problems.clear();
    contract.check("LogTailParams", &json!({"source": "elsewhere"}), "l", &mut problems);
    assert_eq!(problems.len(), 1, "{problems:?}");
    problems.clear();
    contract.check("SubagentPayload", &json!({}), "s", &mut problems);
    assert!(!problems.is_empty());
    problems.clear();
    contract.check("string | null", &json!(null), "n", &mut problems);
    contract.check(
        "UsageTotals",
        &json!({"input_tokens": 1, "output_tokens": 2, "cache_read_tokens": 0,
        "cache_write_tokens": 0, "reasoning_tokens": 0, "prompt_tokens": 1, "estimated_cost_usd": null}),
        "u",
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
}
