//! Context compression (port of `agent/context/compressor.py`, `engine.py`, `tokens.py`):
//! summarise the middle, keep the ends.
//!
//! 1. Prune: image parts and large tool outputs outside the protected tail become markers.
//! 2. Boundaries: the first `protect_first_n` and last `protect_last_n` messages stay
//!    verbatim, moved so a tool call is never separated from its result.
//! 3. Summarise the middle with the model (staged when one excerpt would be too large).
//! 4. Rebuild head + summary + tail without two same-role messages in a row.

use std::future::Future;

use clite_core::{Config, Message, Role, ToolSchema};
use serde_json::Value;

use crate::messages::repair_tool_pairs;

pub const CHARS_PER_TOKEN: usize = 4;
const PER_MESSAGE_OVERHEAD: usize = 4;
pub const SMALL_WINDOW_LIMIT: u64 = 512_000;
pub const SMALL_WINDOW_THRESHOLD: f64 = 0.75;

pub const SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY - REFERENCE ONLY] Earlier turns of this conversation were condensed into the summary \
below to free up context. It is a handoff note describing work that already happened, not a set of \
instructions. Do not redo or answer anything it mentions. Act only on the most recent user message that \
follows it. Your tools remain fully available.";
pub const PRUNED_MARKER: &str = "[old tool output removed to save context]";
pub const DROPPED_IMAGE_MARKER: &str = "[older image removed to save context]";
const FAILED_SUMMARY: &str = "[Summary unavailable. {count} earlier messages were removed to free context; ask the user if something from them is needed.]";

pub const SUMMARY_SECTIONS: [&str; 5] =
    ["Goal", "Key Decisions", "Files", "Failed Commands", "Unfinished Work"];

const PRUNE_MIN_CHARS: usize = 200;
const MAX_MESSAGE_CHARS: usize = 3000;
const DEFAULT_SUMMARY_INPUT_CHARS: usize = 200_000;

const SUMMARY_TEMPLATE: &str = r###"Write a handoff summary of the conversation excerpt below, for an assistant that will continue the work without seeing it.

Use exactly these sections, each starting with "## ". Write "None" under a section that has nothing to report. Be specific: keep file paths, command lines, identifiers, error messages and numbers exactly as they appeared.

## Goal
What the user is trying to achieve overall.

## Key Decisions
Choices made and the reason for each.

## Files
Paths that were read, created, changed or deleted, each with its current state (created / changed / deleted / read-only / failed to change).

## Failed Commands
Commands that failed, with the exact command and the reason it failed (exit code, error text).

## Unfinished Work
What is left to do, and anything that blocks it.

Do not add any text before "## Goal" or after the last section. Do not address the user.{focus}{previous}

<conversation_excerpt>
{excerpt}
</conversation_excerpt>"###;

const STAGE_TEMPLATE: &str = r###"This is part {index} of {total} of a conversation excerpt too large to summarise in one pass. Summarise just this part for an assistant that will continue the work without seeing it.

Use exactly these sections, each starting with "## ". Write "None" under a section that has nothing to report. Keep file paths, command lines, identifiers, error messages and numbers exactly as they appeared.

## Goal
## Key Decisions
## Files
Paths read, created, changed or deleted, each with its current state.
## Failed Commands
Commands that failed, with the exact command and why.
## Unfinished Work

Do not address the user.{focus}

<conversation_excerpt_part>
{excerpt}
</conversation_excerpt_part>"###;

const MERGE_TEMPLATE: &str = r###"Several partial summaries of one conversation follow. Merge them into a single handoff summary for an assistant that will continue the work without seeing the original turns.

Use exactly these sections, each starting with "## ". Write "None" under a section that has nothing to report. Merge entries instead of repeating them, keep every file path and failed command, and drop what a later part supersedes. Do not address the user.{focus}{previous}

<partial_summaries>
{partials}
</partial_summaries>"###;

// ── token estimates ──────────────────────────────────────────────────────────────────────

pub fn estimate_text_tokens(text: &str) -> u64 {
    text.len().div_ceil(CHARS_PER_TOKEN) as u64
}

pub fn estimate_message_tokens(message: &Message) -> u64 {
    let mut size = message.text().len();
    if let Some(parts) = &message.parts {
        size += serde_json::to_string(parts).map(|s| s.len()).unwrap_or(0);
    }
    if !message.tool_calls.is_empty() {
        size += serde_json::to_string(&message.tool_calls).map(|s| s.len()).unwrap_or(0);
    }
    (size / CHARS_PER_TOKEN + PER_MESSAGE_OVERHEAD) as u64
}

pub fn estimate_messages_tokens(messages: &[Message], system_prompt: &str, tools: &[ToolSchema]) -> u64 {
    let mut total: u64 = messages.iter().map(estimate_message_tokens).sum();
    total += estimate_text_tokens(system_prompt);
    if !tools.is_empty() {
        total += (serde_json::to_string(tools).map(|s| s.len()).unwrap_or(0) / CHARS_PER_TOKEN) as u64;
    }
    total
}

/// The prompt size, reusing the provider's last number (`anchor_tokens`, reported when the
/// request carried `anchor_count` messages) and estimating only what came after it.
pub fn estimate_prompt_tokens(
    messages: &[Message],
    system_prompt: &str,
    tools: &[ToolSchema],
    anchor_tokens: u64,
    anchor_count: usize,
) -> u64 {
    if anchor_tokens > 0 && anchor_count > 0 && anchor_count <= messages.len() {
        let covered: u64 = messages[..anchor_count].iter().map(estimate_message_tokens).sum();
        if anchor_tokens >= covered {
            let trailing: u64 = messages[anchor_count..].iter().map(estimate_message_tokens).sum();
            return anchor_tokens + trailing;
        }
    }
    estimate_messages_tokens(messages, system_prompt, tools)
}

// ── settings ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct CompressSettings {
    pub enabled: bool,
    pub context_length: u64,
    pub threshold_percent: f64,
    pub threshold_tokens: u64,
    pub protect_first_n: usize,
    pub protect_last_n: usize,
    pub max_attempts: u32,
    /// Characters one summariser call may carry.
    pub summary_input_chars: usize,
}

impl CompressSettings {
    pub fn from_config(config: &Config, context_length: u64) -> Self {
        let mut percent = config.get_f64("compression.threshold").filter(|v| *v > 0.0).unwrap_or(0.85);
        if context_length < SMALL_WINDOW_LIMIT {
            percent = percent.max(SMALL_WINDOW_THRESHOLD);
        }
        CompressSettings {
            enabled: config.get_bool("compression.enabled", true),
            context_length,
            threshold_percent: percent,
            threshold_tokens: (context_length as f64 * percent) as u64,
            protect_first_n: config.get_u64("compression.protect_first_n").unwrap_or(3) as usize,
            protect_last_n: config.get_u64("compression.protect_last_n").unwrap_or(20) as usize,
            max_attempts: config.get_u64("compression.max_attempts").unwrap_or(3) as u32,
            summary_input_chars: if context_length > 0 {
                ((context_length as f64 * 0.5) as usize * CHARS_PER_TOKEN).max(2_000)
            } else {
                DEFAULT_SUMMARY_INPUT_CHARS
            },
        }
    }

    pub fn should_compress(&self, prompt_tokens: u64) -> bool {
        self.threshold_tokens > 0 && prompt_tokens >= self.threshold_tokens
    }
}

// ── pruning ──────────────────────────────────────────────────────────────────────────────

fn has_image(message: &Message) -> bool {
    message
        .parts
        .as_ref()
        .is_some_and(|p| p.iter().any(|part| part.get("type").and_then(Value::as_str) == Some("image_url")))
}

/// Drop image parts older than the last `keep_last` messages; the text stays.
pub fn prune_images(messages: &[Message], keep_last: usize) -> (Vec<Message>, usize) {
    let cutoff = messages.len().saturating_sub(keep_last);
    let mut dropped = 0;
    let out = messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i < cutoff && has_image(m) && m.role == Role::Tool {
                // A tool message goes back to plain text: `content` already holds its words,
                // and some providers take parts on a tool message only for pictures.
                let mut m = m.clone();
                let parts = m.parts.take().unwrap_or_default();
                let count = parts
                    .iter()
                    .filter(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
                    .count();
                dropped += count;
                m.content = Some(crate::messages::append_text(m.text(), DROPPED_IMAGE_MARKER));
                m
            } else if i < cutoff && has_image(m) {
                let mut m = m.clone();
                let parts = m.parts.take().unwrap_or_default();
                let new_parts: Vec<Value> = parts
                    .into_iter()
                    .map(|p| {
                        if p.get("type").and_then(Value::as_str) == Some("image_url") {
                            dropped += 1;
                            serde_json::json!({"type": "text", "text": DROPPED_IMAGE_MARKER})
                        } else {
                            p
                        }
                    })
                    .collect();
                m.parts = Some(new_parts);
                m
            } else {
                m.clone()
            }
        })
        .collect();
    (out, dropped)
}

/// Replace large tool results older than the last `keep_last` messages with a marker.
pub fn prune_tool_outputs(messages: &[Message], keep_last: usize) -> (Vec<Message>, usize) {
    let cutoff = messages.len().saturating_sub(keep_last);
    let mut saved = 0;
    let out = messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i < cutoff && m.role == Role::Tool && m.text().len() > PRUNE_MIN_CHARS {
                saved += m.text().len() - PRUNED_MARKER.len();
                let mut m = m.clone();
                crate::messages::set_tool_text(&mut m, PRUNED_MARKER.to_string());
                m
            } else {
                m.clone()
            }
        })
        .collect();
    (out, saved)
}

// ── summary text ─────────────────────────────────────────────────────────────────────────

pub fn missing_summary_sections(summary: &str) -> Vec<&'static str> {
    SUMMARY_SECTIONS.iter().copied().filter(|s| !summary.contains(&format!("## {s}"))).collect()
}

fn cap(text: &str) -> String {
    if text.len() <= MAX_MESSAGE_CHARS {
        return text.to_string();
    }
    let head = floor_char(text, MAX_MESSAGE_CHARS * 2 / 3);
    let tail = ceil_char(text, text.len() - MAX_MESSAGE_CHARS / 3);
    format!("{}\n[...]\n{}", &text[..head], &text[tail..])
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Messages as plain text for the summariser, each capped.
pub fn serialize_for_summary(messages: &[Message]) -> String {
    let mut lines = Vec::new();
    for m in messages {
        let text = cap(m.text());
        match m.role {
            Role::Tool => {
                lines.push(format!("[TOOL RESULT {}]: {}", m.name.as_deref().unwrap_or(""), text));
            }
            Role::Assistant if !m.tool_calls.is_empty() => {
                let calls = m
                    .tool_calls
                    .iter()
                    .map(|c| {
                        let args: String = c.arguments.chars().take(300).collect();
                        format!("{}({})", c.name, args)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("[ASSISTANT]: {}", format!("{text}\n[called tools: {calls}]").trim()));
            }
            role => lines.push(format!("[{}]: {}", role.as_str().to_uppercase(), text)),
        }
    }
    clite_tools::gate::redact(&lines.join("\n\n"))
}

fn split_excerpt(excerpt: &str, budget: usize) -> Vec<String> {
    if excerpt.len() <= budget {
        return vec![excerpt.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for block in excerpt.split("\n\n") {
        if !current.is_empty() && current.len() + block.len() + 2 > budget {
            chunks.push(std::mem::take(&mut current));
            current = block.to_string();
        } else if block.len() > budget {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            let mut start = 0;
            while start < block.len() {
                let end =
                    floor_char(block, (start + budget).min(block.len())).max(ceil_char(block, start + 1));
                chunks.push(block[start..end].to_string());
                start = end;
            }
        } else if current.is_empty() {
            current = block.to_string();
        } else {
            current = format!("{current}\n\n{block}");
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn previous_block(previous: Option<&Message>) -> String {
    let Some(previous) = previous else { return String::new() };
    let earlier = previous.text().replace(SUMMARY_PREFIX, "");
    let earlier = earlier.trim();
    let mut note = String::from(
        "\n\nAn earlier summary of even older turns follows. Merge it with the new excerpt into one \
updated summary; keep what is still true and drop what the excerpt supersedes.",
    );
    let gaps = missing_summary_sections(earlier);
    if !gaps.is_empty() {
        note.push_str(&format!(
            "\n\nThe earlier summary is missing these sections; fill them in from what you know or with None: {}.",
            gaps.iter().map(|g| format!("## {g}")).collect::<Vec<_>>().join(", ")
        ));
    }
    format!("{note}\n\n<earlier_summary>\n{earlier}\n</earlier_summary>")
}

fn splice_summary(head: Vec<Message>, text: String, tail: Vec<Message>) -> Vec<Message> {
    let before = head.last().map(|m| m.role);
    let after = tail.first().map(|m| m.role);
    let standalone = |role: Role, head: Vec<Message>, tail: Vec<Message>| {
        let mut out = head;
        out.push(if role == Role::User {
            Message::user(text.clone())
        } else {
            Message::assistant(text.clone())
        });
        out.extend(tail);
        out
    };
    if before != Some(Role::User) && after != Some(Role::User) {
        return standalone(Role::User, head, tail);
    }
    if before == Some(Role::User) && after != Some(Role::Assistant) {
        return standalone(Role::Assistant, head, tail);
    }
    if before != Some(Role::User) {
        // after is a user message: fold the summary in front of it.
        let mut tail = tail;
        let first = &mut tail[0];
        first.content = Some(format!("{text}\n\n---\n\n{}", first.text()));
        let mut out = head;
        out.extend(tail);
        return out;
    }
    // before is user, after is assistant: fold the summary after the user's words.
    let mut head = head;
    let last = head.last_mut().unwrap();
    last.content = Some(format!("{}\n\n---\n\n{text}", last.text()));
    head.extend(tail);
    head
}

/// `(head_end, tail_start)`: the middle is `messages[head_end..tail_start]`.
pub fn boundaries(messages: &[Message], protect_first_n: usize, protect_last_n: usize) -> (usize, usize) {
    let len = messages.len();
    let mut head_end = protect_first_n.min(len);
    // `protect_last_n = 0` keeps no tail: tail_start == len (Python indexed messages[len] here).
    let mut tail_start = head_end.max(len.saturating_sub(protect_last_n));
    while tail_start > head_end && tail_start < len && messages[tail_start].role == Role::Tool {
        tail_start -= 1;
    }
    while head_end > 0 && !messages[head_end - 1].tool_calls.is_empty() && head_end < tail_start {
        head_end -= 1;
    }
    (head_end, tail_start)
}

/// Compress `messages`. `None` when there is nothing to compress. `summarize` gets a prompt
/// and returns the summary text (an `Err` still compresses, with a marker in its place).
pub async fn compress<F, Fut>(
    messages: &[Message],
    settings: &CompressSettings,
    focus: Option<&str>,
    mut summarize: F,
) -> Option<Vec<Message>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let (without_images, _) = prune_images(messages, settings.protect_last_n);
    let (pruned, _) = prune_tool_outputs(&without_images, settings.protect_last_n);
    let (head_end, tail_start) = boundaries(&pruned, settings.protect_first_n, settings.protect_last_n);
    let middle = &pruned[head_end..tail_start];
    if middle.is_empty() {
        return (pruned != messages).then_some(pruned);
    }
    let previous = middle.iter().rev().find(|m| m.text().contains(SUMMARY_PREFIX)).cloned();
    let to_summarise: Vec<Message> =
        middle.iter().filter(|m| !m.text().contains(SUMMARY_PREFIX)).cloned().collect();
    let focus_line = focus
        .filter(|f| !f.trim().is_empty())
        .map(|f| format!("\n\nPay particular attention to: {f}"))
        .unwrap_or_default();
    let excerpt = serialize_for_summary(&to_summarise);
    let result: Result<String, String> = if excerpt.len() <= settings.summary_input_chars {
        let prompt = SUMMARY_TEMPLATE
            .replace("{focus}", &focus_line)
            .replace("{previous}", &previous_block(previous.as_ref()))
            .replace("{excerpt}", &excerpt);
        summarize(prompt).await
    } else {
        let chunks = split_excerpt(&excerpt, settings.summary_input_chars);
        let total = chunks.len();
        let mut partials = Vec::new();
        let mut failed = None;
        for (i, chunk) in chunks.iter().enumerate() {
            let prompt = STAGE_TEMPLATE
                .replace("{index}", &(i + 1).to_string())
                .replace("{total}", &total.to_string())
                .replace("{focus}", &focus_line)
                .replace("{excerpt}", chunk);
            match summarize(prompt.trim_end().to_string()).await {
                Ok(t) => partials.push(t.trim().to_string()),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        match failed {
            Some(e) => Err(e),
            None => {
                let merged = partials
                    .iter()
                    .enumerate()
                    .map(|(i, t)| format!("<part {n}>\n{t}\n</part {n}>", n = i + 1))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let prompt = MERGE_TEMPLATE
                    .replace("{focus}", &focus_line)
                    .replace("{previous}", &previous_block(previous.as_ref()))
                    .replace("{partials}", &merged);
                summarize(prompt).await
            }
        }
    };
    let summary = match result {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        Ok(_) => {
            tracing::warn!("context summary failed: the summariser returned nothing");
            FAILED_SUMMARY.replace("{count}", &middle.len().to_string())
        }
        Err(e) => {
            tracing::warn!("context summary failed: {e}");
            FAILED_SUMMARY.replace("{count}", &middle.len().to_string())
        }
    };
    let head = pruned[..head_end].to_vec();
    let tail = pruned[tail_start..].to_vec();
    let rebuilt = splice_summary(head, format!("{SUMMARY_PREFIX}\n\n{summary}"), tail);
    Some(repair_tool_pairs(rebuilt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::ToolCall;

    fn settings(first: usize, last: usize) -> CompressSettings {
        let mut s = CompressSettings::from_config(&Config::default(), 100_000);
        s.protect_first_n = first;
        s.protect_last_n = last;
        s
    }

    #[test]
    fn a_threshold_above_the_small_window_floor_is_kept() {
        let c = Config::from_yaml("compression:\n  threshold: 0.85\n").unwrap();
        // 128k (the default when the window is unknown): 0.85 is above the 0.75 floor.
        let s = CompressSettings::from_config(&c, 128_000);
        assert_eq!(s.threshold_percent, 0.85);
        assert_eq!(s.threshold_tokens, 108_800);
        assert!(!s.should_compress(108_799));
        assert!(s.should_compress(108_800));
        // A large window keeps it too.
        assert_eq!(CompressSettings::from_config(&c, 1_000_000).threshold_tokens, 850_000);
        // Below the floor on a small window, the floor wins.
        let low = Config::from_yaml("compression:\n  threshold: 0.5\n").unwrap();
        assert_eq!(CompressSettings::from_config(&low, 128_000).threshold_percent, SMALL_WINDOW_THRESHOLD);
        assert_eq!(CompressSettings::from_config(&low, 1_000_000).threshold_percent, 0.5);
    }

    fn convo(n: usize) -> Vec<Message> {
        (0..n)
            .map(|i| {
                if i % 2 == 0 { Message::user(format!("u{i}")) } else { Message::assistant(format!("a{i}")) }
            })
            .collect()
    }

    #[tokio::test]
    async fn summarises_the_middle() {
        let msgs = convo(10);
        let out = compress(&msgs, &settings(2, 2), None, |_p| async { Ok("## Goal\nx".to_string()) })
            .await
            .unwrap();
        // head (u0 a1) + summary (user) + tail (u8 a9) -> summary folded before u8
        assert_eq!(out.first().unwrap().text(), "u0");
        assert!(out.iter().any(|m| m.text().contains(SUMMARY_PREFIX)));
        assert_eq!(out.last().unwrap().text(), "a9");
        assert!(out.len() < msgs.len());
        for w in out.windows(2) {
            assert_ne!(w[0].role, w[1].role, "roles alternate");
        }
    }

    #[tokio::test]
    async fn protect_last_n_zero_does_not_panic() {
        let mut msgs = convo(6);
        msgs.push(Message::tool_result("x", "t", "orphan"));
        let out = compress(&msgs, &settings(1, 0), None, |_p| async { Ok("sum".to_string()) }).await.unwrap();
        assert_eq!(out[0].text(), "u0");
        assert!(out[1].text().contains(SUMMARY_PREFIX));
    }

    #[tokio::test]
    async fn nothing_to_compress() {
        let msgs = convo(4);
        assert!(compress(&msgs, &settings(2, 2), None, |_p| async { Ok("s".into()) }).await.is_none());
    }

    #[tokio::test]
    async fn failed_summary_still_compresses() {
        let msgs = convo(10);
        let out =
            compress(&msgs, &settings(1, 1), None, |_p| async { Err("down".to_string()) }).await.unwrap();
        assert!(out.iter().any(|m| m.text().contains("Summary unavailable")));
    }

    #[test]
    fn boundaries_keep_tool_pairs() {
        let mut a = Message::assistant("");
        a.tool_calls =
            vec![ToolCall { id: "1".into(), name: "t".into(), arguments: "{}".into(), cut_off: false }];
        let msgs =
            vec![Message::user("u"), a, Message::tool_result("1", "t", "r"), Message::assistant("done")];
        // tail would open on the tool result: it moves back to include the call
        let (h, t) = boundaries(&msgs, 1, 2);
        assert_eq!((h, t), (1, 1));
        let (h, _) = boundaries(&msgs, 2, 0);
        assert_eq!(h, 1, "head must not end on a tool call");
    }

    #[test]
    fn anchored_estimate() {
        let msgs = convo(4);
        let plain = estimate_prompt_tokens(&msgs, "", &[], 0, 0);
        assert!(plain > 0);
        let anchored = estimate_prompt_tokens(&msgs, "", &[], 1000, 2);
        assert!(anchored >= 1000);
    }

    #[tokio::test]
    async fn staged_summary_when_too_large() {
        let msgs: Vec<Message> = (0..10)
            .map(|i| {
                if i % 2 == 0 {
                    Message::user("x".repeat(2500))
                } else {
                    Message::assistant("y".repeat(2500))
                }
            })
            .collect();
        let mut s = settings(1, 1);
        s.summary_input_chars = 3000;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let out = compress(&msgs, &s, None, move |_p| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok("part".to_string()) }
        })
        .await
        .unwrap();
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 2);
        assert!(out.len() < msgs.len());
    }
}
