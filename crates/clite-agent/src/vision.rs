//! The working `vision_analyze` (port of `tools/builtin/vision.py`): the picture goes to the
//! `auxiliary.vision` route (default: the conversation's own model) and only the helper's text
//! answer comes back as the tool result. The main model never receives the image parts itself.
//! No provider profile here declares which models see, so (as Python does for a profile without
//! a vision list) the route is trusted and a model that cannot see answers with its own error.

use std::path::PathBuf;
use std::sync::Weak;
use std::time::Duration;

use clite_core::{
    ChatRequest, Message, RequestParams, StreamChunk, Tool, ToolContext, async_trait, tool_error, tool_result,
};
use clite_tools::media::vision::{DEFAULT_PROMPT, DESCRIPTION, MAX_PROMPT_CHARS, NAME, parameters};
use serde_json::{Value, json};

use crate::agent::Agent;

const VISION_TIMEOUT: Duration = Duration::from_secs(180);

pub struct AgentVisionTool {
    pub agent: Weak<Agent>,
}

fn expand(path: &str, cwd: &std::path::Path) -> PathBuf {
    let path = path.trim();
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => {
            std::env::var("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|_| path.into())
        }
        None => PathBuf::from(path),
    };
    if expanded.is_absolute() { expanded } else { cwd.join(expanded) }
}

/// The picture as a content part. BMP is taken here too, as the Python tool does.
pub(crate) fn image_part(path: &std::path::Path, max_bytes: u64) -> anyhow::Result<Value> {
    use base64::Engine;
    let bmp = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("bmp"));
    if !bmp {
        return crate::runtime::load_image_part(path, max_bytes);
    }
    let meta = std::fs::metadata(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    if meta.len() > max_bytes {
        anyhow::bail!("{} is {} bytes; the limit is {max_bytes}", path.display(), meta.len());
    }
    let data = base64::engine::general_purpose::STANDARD.encode(std::fs::read(path)?);
    Ok(json!({"type": "image_url", "image_url": {"url": format!("data:image/bmp;base64,{data}")}}))
}

#[async_trait]
impl Tool for AgentVisionTool {
    fn name(&self) -> &str {
        NAME
    }
    fn toolset(&self) -> &str {
        "vision"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        parameters()
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if raw_path.is_empty() {
            return tool_error("path is required; give the image file to look at");
        }
        let prompt = args.get("prompt").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let prompt = if prompt.is_empty() { DEFAULT_PROMPT } else { prompt };
        let length = prompt.chars().count();
        if length > MAX_PROMPT_CHARS {
            return tool_error(format!("prompt is {length} characters; keep it under {MAX_PROMPT_CHARS}"));
        }
        let Some(agent) = self.agent.upgrade() else {
            return tool_error(
                "vision_analyze needs a running session to pick a model; it cannot be called outside a turn",
            );
        };
        let Some((model, provider)) = crate::reviewer::auxiliary_model(&agent, "vision") else {
            return tool_error(
                "the auxiliary vision route could not be built; set auxiliary.vision to a model that can see \
                 (e.g. `auxiliary: {vision: {provider: openai, model: gpt-4o}}`)",
            );
        };
        let path = expand(&raw_path, &ctx.cwd);
        if let Err(reason) = clite_tools::gate::check_file_read(&path, ctx) {
            return tool_error(format!("Refused to read {}: {reason}.", path.display()));
        }
        let max_bytes = ctx.config.get_u64("attachments.max_bytes").filter(|m| *m > 0).unwrap_or(5_000_000);
        let part = match image_part(&path, max_bytes) {
            Ok(part) => part,
            Err(e) => return tool_error(format!("{e:#}")),
        };
        let mut message = Message::user(prompt);
        message.parts = Some(vec![json!({"type": "text", "text": prompt}), part]);
        let request = ChatRequest {
            model: model.clone(),
            messages: vec![message],
            tools: Vec::new(),
            params: RequestParams { timeout_secs: VISION_TIMEOUT.as_secs_f64(), ..Default::default() },
        };
        let noop = |_c: StreamChunk| {};
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("the image").to_string();
        let answer = tokio::select! {
            result = tokio::time::timeout(VISION_TIMEOUT, provider.complete(&request, &noop, &ctx.cancel)) => result,
            _ = ctx.cancel.cancelled() => return tool_error("interrupted"),
        };
        let answer = match answer {
            Ok(Ok(response)) => response.content.unwrap_or_default(),
            Ok(Err(e)) => return tool_error(format!("could not analyse {name}: {e}")),
            Err(_) => return tool_error(format!("could not analyse {name}: the helper model timed out")),
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return tool_error("the helper model returned no text for this image; try a simpler question");
        }
        tool_result(json!({"path": path.display().to_string(), "model": model, "analysis": answer}))
    }
}
