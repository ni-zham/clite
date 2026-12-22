//! `send_message` and `send_file`: reach the user over a connected chat platform (ports of
//! `builtin/send_message.py` and `builtin/send_file.py`).
//!
//! Both are offered only in a process where a gateway is running. Where a message may go is
//! the gateway's decision: the chat the conversation came from, a platform's home channel, and
//! the chats listed in `gateway.send_targets`. A file must sit inside the working directory or
//! the files the user sent, and the agent's own credentials are refused even there.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clite_core::messaging::{active, origin_of};
use clite_core::{Config, Tool, ToolContext};
use serde_json::{Value, json};

use crate::env::resolve_path;
use crate::gate::check_file_read;
use crate::util::{arg_str, error};

pub struct SendMessageTool;

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        "send_message"
    }
    fn toolset(&self) -> &str {
        "messaging"
    }
    fn description(&self) -> &str {
        "Send a message to a chat on a connected platform, for example to tell the user something later \
         on Telegram while working elsewhere. The target is a platform name (its configured home channel) \
         or 'platform:chat id'. Allowed destinations are the current conversation, a home channel, and any \
         chat listed in gateway.send_targets; anything else is refused. Use this to reach the user, not to \
         spam other chats."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "A platform name (home channel) or 'platform:chat id'."},
                "text": {"type": "string", "description": "The message to send."},
            },
            "required": ["target", "text"],
        })
    }
    fn is_available(&self, _config: &Config) -> bool {
        active().is_some()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let Some(gateway) = active() else {
            return error("No gateway is running, so there is no chat to send to. Tell the user instead.");
        };
        let target = arg_str(&args, "target").unwrap_or_default().trim().to_string();
        let text = arg_str(&args, "text").unwrap_or_default().trim().to_string();
        if target.is_empty() {
            return error("target is required: a platform name or 'platform:chat id'");
        }
        if text.is_empty() {
            return error("text is required and cannot be empty");
        }
        let origin = origin_of(&ctx.session_id).map(|o| o.origin);
        match gateway.send_to(&target, &text, origin.as_ref()).await {
            Ok(destination) => json!({"delivered": true, "destination": destination}).to_string(),
            Err(e) => error(e),
        }
    }
}

pub struct SendFileTool;

/// Where a file may be sent from: the working directory and the session's media directory.
fn allowed_roots(ctx: &ToolContext) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if !ctx.cwd.as_os_str().is_empty() {
        roots.push(ctx.cwd.clone());
    }
    if let Some(dir) = origin_of(&ctx.session_id).and_then(|o| o.media_dir) {
        roots.push(dir);
    }
    roots
}

fn within(path: &Path, root: &Path) -> bool {
    match (path.canonicalize(), root.canonicalize()) {
        (Ok(p), Ok(r)) => p.starts_with(r),
        _ => false,
    }
}

#[async_trait]
impl Tool for SendFileTool {
    fn name(&self) -> &str {
        "send_file"
    }
    fn toolset(&self) -> &str {
        "messaging"
    }
    fn description(&self) -> &str {
        "Send a local file to the user through a connected chat platform, for example a report or a \
         generated image. The path must be inside the working directory or a file the user sent you; the \
         agent's own settings and credentials can never be sent. The target is a platform name (its home \
         channel) or 'platform:chat id', and defaults to the chat this conversation is in."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file to send."},
                "caption": {"type": "string", "description": "Optional text to send with the file."},
                "target": {"type": "string", "description": "A platform name or 'platform:chat id'; defaults to this chat."},
            },
            "required": ["path"],
        })
    }
    fn is_available(&self, _config: &Config) -> bool {
        active().is_some()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let Some(gateway) = active() else {
            return error("No gateway is running, so there is no chat to send a file to.");
        };
        let raw = arg_str(&args, "path").unwrap_or_default().trim().to_string();
        if raw.is_empty() {
            return error("path is required");
        }
        let path = resolve_path(ctx, &raw);
        if !path.is_file() {
            return error(format!("no file at {}; check the path and try again", path.display()));
        }
        let readable = crate::environments::confine(ctx, &path).and_then(|()| check_file_read(&path, ctx));
        if let Err(reason) = readable {
            return error(format!("refusing to send {}: {reason}", path.display()));
        }
        let roots = allowed_roots(ctx);
        if roots.is_empty() {
            return error(format!(
                "refusing to send {}: no working directory or media directory is known for this \
                 conversation, so the file cannot be verified as sendable",
                path.display()
            ));
        }
        if !roots.iter().any(|root| within(&path, root)) {
            let allowed = roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ");
            return error(format!(
                "refusing to send {}: it is outside the directories the agent may send from ({allowed})",
                path.display()
            ));
        }
        let origin = origin_of(&ctx.session_id).map(|o| o.origin);
        let mut target = arg_str(&args, "target").unwrap_or_default().trim().to_string();
        if target.is_empty() {
            let platform = origin.as_ref().and_then(|o| o.get("platform")).and_then(Value::as_str);
            let chat = origin.as_ref().and_then(|o| o.get("chat_id")).and_then(Value::as_str);
            match (platform, chat) {
                (Some(p), Some(c)) if !p.is_empty() => target = format!("{p}:{c}"),
                _ => return error("no target given and this conversation has no chat to reply to"),
            }
        }
        let caption = arg_str(&args, "caption").unwrap_or_default();
        let shown = path.display().to_string();
        match gateway.send_file_to(&target, &shown, &caption, origin.as_ref()).await {
            Ok(destination) => {
                json!({"delivered": true, "destination": destination, "path": shown}).to_string()
            }
            Err(e) => error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use clite_core::Paths;
    use clite_core::messaging::{MessageGateway, SessionOrigin, set_active, set_origin};

    use super::*;

    #[derive(Default)]
    struct Fake {
        sent: Mutex<Vec<(String, String, Option<Value>)>>,
    }

    #[async_trait]
    impl MessageGateway for Fake {
        async fn send_to(&self, target: &str, text: &str, origin: Option<&Value>) -> Result<String, String> {
            self.sent.lock().unwrap().push((target.into(), text.into(), origin.cloned()));
            Ok(target.into())
        }
        async fn send_file_to(
            &self,
            target: &str,
            path: &str,
            _caption: &str,
            _origin: Option<&Value>,
        ) -> Result<String, String> {
            self.sent.lock().unwrap().push((target.into(), path.into(), None));
            Ok(target.into())
        }
    }

    // One test, because the active gateway is shared by the whole process.
    #[tokio::test]
    async fn the_tools_send_through_the_active_gateway_and_guard_files() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("report.txt"), "data").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "secret").unwrap();
        let mut ctx = ToolContext::for_test(work.clone(), Paths::at(dir.path().join("home")));
        ctx.session_id = "tool-test-session".into();
        let config = Config::default();

        assert!(!SendMessageTool.is_available(&config) || active().is_some());
        let fake = Arc::new(Fake::default());
        set_active(Some(fake.clone() as Arc<dyn MessageGateway>));
        set_origin(
            "tool-test-session",
            SessionOrigin {
                origin: json!({"platform": "telegram", "chat_id": "42"}),
                session_key: "k".into(),
                media_dir: None,
            },
        );
        assert!(SendMessageTool.is_available(&config));

        let out = SendMessageTool.call(json!({"target": "telegram", "text": "hi"}), &ctx).await;
        assert!(out.contains("\"delivered\":true"), "{out}");
        let empty = SendMessageTool.call(json!({"target": "telegram", "text": "  "}), &ctx).await;
        assert!(empty.contains("cannot be empty"), "{empty}");

        let ok = SendFileTool.call(json!({"path": "report.txt"}), &ctx).await;
        assert!(ok.contains("telegram:42"), "the file goes back to the origin chat: {ok}");
        let outside = SendFileTool.call(json!({"path": "../outside.txt"}), &ctx).await;
        assert!(outside.contains("refusing"), "{outside}");

        let sent = fake.sent.lock().unwrap().clone();
        assert_eq!(sent[0].2.as_ref().unwrap()["chat_id"], "42");
        assert_eq!(sent.len(), 2);
        set_active(None);
    }
}
