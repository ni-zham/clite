//! The ACP server end to end: a small client speaks to [`super::serve`] over an in-memory pipe,
//! line by line, with the offline mock model behind it.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, WriteHalf};

use super::session::{permission_choice, permission_options, plan_entries, tool_kind};
use super::*;
use crate::hub::DefaultFactory;
use clite_core::ApprovalChoice;

const QUIET: &str = "approvals:\n  mode: normal\n  ask: destructive\nmemory:\n  memory_enabled: false\n  \
user_profile_enabled: false\ntitle:\n  enabled: false\n";
const WAIT: Duration = Duration::from_secs(15);

struct Editor {
    _dir: tempfile::TempDir,
    work: String,
    home: std::path::PathBuf,
    writer: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    next: u64,
    /// Messages read while waiting for something else.
    seen: Vec<Value>,
}

async fn editor() -> Editor {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join("config.yaml"), QUIET).unwrap();
    editor_at(dir, home, work).await
}

async fn editor_at(dir: tempfile::TempDir, home: std::path::PathBuf, work: std::path::PathBuf) -> Editor {
    let mut factory = DefaultFactory::new(clite_core::Paths::at(&home));
    factory.provider = Some("mock".into());
    let (client, agent) = tokio::io::duplex(1 << 20);
    let (agent_in, agent_out) = tokio::io::split(agent);
    let server = tokio::spawn(serve(Arc::new(factory), agent_in, agent_out));
    let (client_in, client_out) = tokio::io::split(client);
    Editor {
        _dir: dir,
        work: work.display().to_string(),
        home,
        writer: client_out,
        lines: BufReader::new(client_in).lines(),
        server,
        next: 0,
        seen: Vec::new(),
    }
}

impl Editor {
    async fn send(&mut self, message: Value) {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
    }

    async fn send_raw(&mut self, text: &str) {
        self.writer.write_all(text.as_bytes()).await.unwrap();
    }

    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.lines.next_line()).await.expect("timed out").unwrap();
        serde_json::from_str(&line.expect("closed")).unwrap()
    }

    /// The first message (already seen or new) that `matches`.
    async fn wait(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        if let Some(at) = self.seen.iter().position(&matches) {
            return self.seen.remove(at);
        }
        loop {
            let message = self.read().await;
            if matches(&message) {
                return message;
            }
            self.seen.push(message);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
        self.wait(|m| m["id"] == json!(id) && m.get("method").is_none()).await
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params).await;
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }

    async fn start(&mut self) -> String {
        self.ok("initialize", json!({"protocolVersion": 1, "clientCapabilities": {"fs": {}}})).await;
        let cwd = self.work.clone();
        let result = self.ok("session/new", json!({"cwd": cwd, "mcpServers": []})).await;
        result["sessionId"].as_str().unwrap().to_string()
    }

    async fn update(&mut self, kind: &str) -> Value {
        let kind = kind.to_string();
        self.wait(move |m| m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind)
            .await
    }

    /// Every update read so far of this kind, waiting for none.
    fn updates(&self, kind: &str) -> Vec<Value> {
        self.seen
            .iter()
            .filter(|m| m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind)
            .cloned()
            .collect()
    }

    fn prompt(text: &str, session: &str) -> Value {
        json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
    }
}

#[tokio::test]
async fn the_handshake_and_a_text_turn() {
    let mut e = editor().await;
    let init = e.ok("initialize", json!({"protocolVersion": 1})).await;
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["agentCapabilities"]["loadSession"], true);
    assert_eq!(init["agentCapabilities"]["promptCapabilities"]["image"], false);
    assert_eq!(init["agentInfo"]["name"], "c-lite");
    assert_eq!(init["authMethods"], json!([]));

    let cwd = e.work.clone();
    let session = e.ok("session/new", json!({"cwd": cwd})).await["sessionId"].as_str().unwrap().to_string();
    // The command list follows the reply and names the session it belongs to.
    let commands = e.update("available_commands_update").await;
    assert_eq!(commands["params"]["sessionId"], session);
    let listed = commands["params"]["update"]["availableCommands"].as_array().unwrap().clone();
    assert!(listed.iter().any(|c| c["name"] == "help"), "{listed:?}");

    let result = e.ok("session/prompt", Editor::prompt("hello there", &session)).await;
    assert_eq!(result["stopReason"], "end_turn");
    let text: String = e
        .updates("agent_message_chunk")
        .iter()
        .map(|m| m["params"]["update"]["content"]["text"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(text, "You said: hello there");
    assert!(e.updates("agent_message_chunk").iter().all(|m| m["params"]["sessionId"] == session));
}

#[tokio::test]
async fn protocol_errors_are_replies_not_crashes() {
    let mut e = editor().await;
    e.send_raw("this is not json\n").await;
    let reply = e.read().await;
    assert_eq!((reply["id"].clone(), reply["error"]["code"].clone()), (Value::Null, json!(PARSE_ERROR)));

    let reply = e.request("session/new", json!({"cwd": "/tmp"})).await;
    assert_eq!(reply["error"]["code"], INVALID_REQUEST, "initialize first");
    let reply = e.request("initialize", json!({"protocolVersion": "1"})).await;
    assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    let reply = e.request("nope/nothing", json!({})).await;
    assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    let reply = e.request("initialize", json!([1, 2])).await;
    assert_eq!(reply["error"]["code"], INVALID_PARAMS);

    let session = e.start().await;
    let reply = e.request("session/new", json!({"cwd": "relative/dir"})).await;
    assert!(reply["error"]["message"].as_str().unwrap().contains("absolute cwd"), "{reply}");
    let reply = e.request("session/prompt", Editor::prompt("hi", "no-such-session")).await;
    assert_eq!(reply["error"]["code"], SESSION_NOT_FOUND);
    let image = json!({"sessionId": session, "prompt": [{"type": "image", "data": "AAAA"}]});
    let reply = e.request("session/prompt", image).await;
    assert!(reply["error"]["message"].as_str().unwrap().contains("text prompts only"), "{reply}");
    let reply = e.request("session/prompt", json!({"sessionId": session, "prompt": []})).await;
    assert_eq!(reply["error"]["code"], INVALID_PARAMS);

    // A notification for an unknown session gets no reply; the next request still does.
    e.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "nobody"}})).await;
    let reply = e.request("session/load", json!({"sessionId": "missing-id", "cwd": e.work.clone()})).await;
    assert_eq!(reply["error"]["code"], SESSION_NOT_FOUND, "{reply}");
    assert!(e.seen.iter().all(|m| m.get("id").is_none() || m.get("method").is_some()));
}

#[tokio::test]
async fn a_slash_command_is_answered_without_the_model() {
    let mut e = editor().await;
    let session = e.start().await;
    let result = e.ok("session/prompt", Editor::prompt("/help", &session)).await;
    assert_eq!(result["stopReason"], "end_turn");
    let chunk = e.update("agent_message_chunk").await;
    let text = chunk["params"]["update"]["content"]["text"].as_str().unwrap();
    assert!(!text.contains("You said"), "{text}");
    assert!(text.contains("/help"), "{text}");
}

#[tokio::test]
async fn tool_calls_are_announced_and_permissions_asked() {
    let mut e = editor().await;
    let session = e.start().await;
    let file = format!("{}/notes.txt", e.work);
    std::fs::write(&file, "line one\n").unwrap();

    // A read needs no permission: a tool_call then its completed update.
    let read = format!("!read_file {{\"path\": \"{file}\"}}");
    let result = e.ok("session/prompt", Editor::prompt(&read, &session)).await;
    assert_eq!(result["stopReason"], "end_turn");
    let call = e.update("tool_call").await["params"]["update"].clone();
    assert_eq!(call["kind"], "read");
    assert_eq!(call["status"], "in_progress");
    assert_eq!(call["locations"][0]["path"], file);
    let done = e.update("tool_call_update").await["params"]["update"].clone();
    assert_eq!(done["toolCallId"], call["toolCallId"]);
    assert_eq!(done["status"], "completed");
    assert!(done["content"][0]["content"]["text"].as_str().unwrap().contains("line one"));
    assert!(done.get("rawOutput").is_none());

    // A dangerous command asks the editor; a rejection stops it.
    e.next += 1;
    let id = e.next;
    let prompt = Editor::prompt("!terminal {\"command\": \"rm -rf build\"}", &session);
    e.send(json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": prompt})).await;
    let ask = e.wait(|m| m["method"] == "session/request_permission").await;
    assert_eq!(ask["params"]["sessionId"], session);
    assert!(
        ask["params"]["toolCall"]["rawInput"]["command"].as_str().unwrap().contains("rm -rf build"),
        "{ask}"
    );
    assert!(ask["params"]["toolCall"].get("sessionUpdate").is_none());
    // The question points at the running call, announced before it.
    let running = e.update("tool_call").await;
    assert_eq!(ask["params"]["toolCall"]["toolCallId"], running["params"]["update"]["toolCallId"]);
    assert_eq!(ask["params"]["toolCall"]["kind"], "execute");
    let options: Vec<&str> = ask["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["optionId"].as_str().unwrap())
        .collect();
    assert!(options.contains(&"allow_once") && options.contains(&"reject_once"), "{options:?}");
    e.send(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"outcome": {"outcome": "selected", "optionId": "reject_once"}}}))
        .await;
    let finished = e.wait(|m| m["id"] == json!(id) && m.get("method").is_none()).await;
    assert_eq!(finished["result"]["stopReason"], "end_turn");
    let failed = e.update("tool_call_update").await;
    let failed = if failed["params"]["update"]["status"] == "failed" {
        failed
    } else {
        e.update("tool_call_update").await
    };
    assert_eq!(failed["params"]["update"]["status"], "failed", "{failed}");
}

#[tokio::test]
async fn cancel_stops_a_running_turn_and_a_second_prompt_is_busy() {
    let mut e = editor().await;
    let session = e.start().await;
    e.next += 1;
    let id = e.next;
    e.send(json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": Editor::prompt("!sleep 30", &session)}))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let busy = e.request("session/prompt", Editor::prompt("again", &session)).await;
    assert_eq!(busy["error"]["code"], SESSION_BUSY, "{busy}");
    e.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}})).await;
    let reply = e.wait(|m| m["id"] == json!(id) && m.get("method").is_none()).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    // The session takes the next prompt.
    let result = e.ok("session/prompt", Editor::prompt("after", &session)).await;
    assert_eq!(result["stopReason"], "end_turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_right_behind_a_prompt_stops_that_prompt() {
    let mut e = editor().await;
    let session = e.start().await;
    for _ in 0..30 {
        e.next += 1;
        let id = e.next;
        let prompt = Editor::prompt("!sleep 30", &session);
        let prompt = json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": prompt});
        let cancel = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}});
        e.send_raw(&format!("{prompt}\n{cancel}\n")).await;
        let reply = e.wait(|m| m["id"] == json!(id) && m.get("method").is_none()).await;
        assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    }
}

#[tokio::test]
async fn a_stored_session_is_loaded_and_replayed() {
    let mut first = editor().await;
    let session = first.start().await;
    first.ok("session/prompt", Editor::prompt("remember the tea", &session)).await;
    // Close the first connection: the editor goes away, the store keeps the conversation.
    first.writer.shutdown().await.unwrap();
    tokio::time::timeout(WAIT, &mut first.server).await.unwrap().unwrap().unwrap();

    let Editor { _dir, home, work, .. } = first;
    let mut second = editor_at(_dir, home, std::path::PathBuf::from(&work)).await;
    second.ok("initialize", json!({"protocolVersion": 1})).await;
    let loaded = second.ok("session/load", json!({"sessionId": session, "cwd": work})).await;
    assert_eq!(loaded, json!({}));
    let typed = second.update("user_message_chunk").await;
    assert_eq!(typed["params"]["update"]["content"]["text"], "remember the tea");
    assert_eq!(typed["params"]["sessionId"], session);
    let answered = second.update("agent_message_chunk").await;
    assert_eq!(answered["params"]["update"]["content"]["text"], "You said: remember the tea");
    // The same conversation is not opened twice.
    let again = second.request("session/load", json!({"sessionId": session, "cwd": work})).await;
    assert_eq!(again["error"]["code"], INVALID_REQUEST, "{again}");
}

#[test]
fn the_vocabulary_matches_python() {
    assert_eq!(tool_kind("patch"), "edit");
    assert_eq!(tool_kind("web_search"), "fetch");
    assert_eq!(tool_kind("image_generate"), "other");
    let all = [ApprovalChoice::Once, ApprovalChoice::Session, ApprovalChoice::Always, ApprovalChoice::Deny];
    assert_eq!(permission_options(&all).len(), 4);
    let narrow = permission_options(&[ApprovalChoice::Once, ApprovalChoice::Deny]);
    let ids: Vec<&str> = narrow.iter().map(|o| o["optionId"].as_str().unwrap()).collect();
    assert_eq!(ids, ["allow_once", "reject_once"]);
    let pick = |id: &str| json!({"outcome": {"outcome": "selected", "optionId": id}});
    assert_eq!(permission_choice(Some(&pick("allow_session")), &all), ApprovalChoice::Session);
    assert_eq!(permission_choice(Some(&pick("allow_always")), &[ApprovalChoice::Once]), ApprovalChoice::Deny);
    assert_eq!(permission_choice(Some(&pick("made_up")), &all), ApprovalChoice::Deny);
    assert_eq!(
        permission_choice(Some(&json!({"outcome": {"outcome": "cancelled"}})), &all),
        ApprovalChoice::Deny
    );
    assert_eq!(permission_choice(None, &all), ApprovalChoice::Deny);
    let todos = vec![
        clite_agent::TodoItem { id: "1".into(), content: "a".into(), status: "completed".into() },
        clite_agent::TodoItem { id: "2".into(), content: "b".into(), status: "cancelled".into() },
    ];
    assert_eq!(
        plan_entries(&todos),
        vec![json!({"content": "a", "priority": "medium", "status": "completed"})]
    );
    assert!(
        prompt_text(Some(&json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]))).unwrap()
            == "a\nb"
    );
}
