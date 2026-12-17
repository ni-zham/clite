//! How a tool call reads in the transcript: the one argument that says what it is doing, a
//! one-line summary of what it produced, and the diffs a file change shipped. Ported from
//! `clite/runtime/presentation.py` so every surface sums a call up the same way.

use serde_json::Value;

use unicode_width::UnicodeWidthChar;

/// `s` cut to `max` columns, ending in "…" when cut.
pub fn truncate(s: &str, max: usize) -> String {
    let width = |c: char| c.width().unwrap_or(0);
    if s.chars().map(width).sum::<usize>() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let room = max - 1;
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = width(c);
        if used + w > room {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// The argument that says what a call is doing, by tool name.
fn preview_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "terminal" | "shell" | "bash" => "command",
        "read_file" | "write_file" | "patch" | "edit_file" | "list_dir" => "path",
        "search_files" | "grep" | "glob" => "pattern",
        "web_fetch" | "browser_navigate" => "url",
        "web_search" => "query",
        "skill_view" | "skill_manage" => "name",
        "delegate_task" => "goal",
        "session_search" => "query",
        "clarify" => "question",
        "memory" => "content",
        "process" | "cronjob" => "action",
        _ => return None,
    })
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One line describing a tool call: its main argument, cut to `width`.
pub fn tool_preview(name: &str, args: &Value, width: usize) -> String {
    let obj = args.as_object();
    let mut value: Option<String> =
        preview_key(name).and_then(|k| obj.and_then(|o| o.get(k))).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
    if value.is_none()
        && name == "delegate_task"
        && let Some(Value::Array(tasks)) = obj.and_then(|o| o.get("tasks"))
        && !tasks.is_empty()
    {
        let goals: Vec<String> =
            tasks.iter().filter_map(|t| t.get("goal").and_then(Value::as_str).map(str::to_string)).collect();
        value = Some(format!("{} tasks: {}", tasks.len(), goals.join("; ")));
    }
    if value.is_none() {
        value = obj
            .and_then(|o| o.values().find_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string)));
    }
    if value.is_none()
        && let Some(s) = args.as_str()
    {
        value = Some(s.to_string());
    }
    truncate(&one_line(&value.unwrap_or_default()), width)
}

/// True when a tool result is an error payload (`{"error": ...}`) or reads as one.
pub fn result_failed(result: &str) -> bool {
    match serde_json::from_str::<Value>(result) {
        Ok(Value::Object(o)) => {
            o.get("error").is_some_and(|e| !e.is_null() && e != &Value::Bool(false) && e != "")
        }
        _ => {
            let t = result.trim_start();
            t.starts_with("Error:") || t.starts_with("error:")
        }
    }
}

/// `(path, diff)` pairs from a file-changing tool's result (`{"files": [{path, diff}]}`, or a
/// top-level `diff`).
pub fn tool_diffs(result: &str) -> Vec<(String, String)> {
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(result) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(Value::Array(files)) = o.get("files") {
        for f in files {
            if let (Some(diff), path) =
                (f.get("diff").and_then(Value::as_str), f.get("path").and_then(Value::as_str))
                && !diff.trim().is_empty()
            {
                out.push((path.unwrap_or("").to_string(), diff.to_string()));
            }
        }
    }
    if out.is_empty()
        && let Some(diff) = o.get("diff").and_then(Value::as_str)
        && !diff.trim().is_empty()
    {
        let path = o.get("path").and_then(Value::as_str).unwrap_or("");
        out.push((path.to_string(), diff.to_string()));
    }
    out
}

fn first_line(text: &str) -> (String, usize) {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    (lines.first().map(|s| s.to_string()).unwrap_or_default(), lines.len().saturating_sub(1))
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn clip(text: &str, width: usize) -> String {
    truncate(&one_line(text), width)
}

fn diff_counts(diff: &str) -> (usize, usize) {
    let added = diff.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).count();
    let removed = diff.lines().filter(|l| l.starts_with('-') && !l.starts_with("---")).count();
    (added, removed)
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One line saying what a finished tool call produced; empty when there is nothing short to say.
pub fn tool_summary(result: &str, width: usize) -> String {
    let payload = match serde_json::from_str::<Value>(result) {
        Ok(v) => v,
        Err(_) => {
            let (line, more) = first_line(result);
            let more = if more > 0 {
                format!(" … +{}", plural(more as u64, "line", "lines"))
            } else {
                String::new()
            };
            return clip(&line, width) + &more;
        }
    };
    let Value::Object(o) = &payload else { return String::new() };
    if let Some(err) = o.get("error").filter(|e| !e.is_null() && *e != &Value::Bool(false)) {
        let msg = match err {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        return clip(&format!("Error: {}", first_line(&msg).0), width);
    }
    if let Some(output) = o.get("output") {
        let text = match output {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let (line, more) = first_line(&text);
        let code = o.get("exit_code").and_then(Value::as_i64);
        let failed = match code {
            Some(c) if c != 0 => format!("exit {c} · "),
            _ => String::new(),
        };
        if line.is_empty() {
            return format!("{failed}(no output)");
        }
        let more =
            if more > 0 { format!(" … +{}", plural(more as u64, "line", "lines")) } else { String::new() };
        return failed + &clip(&line, width) + &more;
    }
    if o.get("process_id").is_some() && o.get("status").and_then(Value::as_str) == Some("running") {
        return format!("running in the background ({})", o["process_id"].as_str().unwrap_or(""));
    }
    if let Some(content) = o.get("content") {
        let content = content.as_str().unwrap_or("");
        if let Some(total) = o.get("total_lines").and_then(Value::as_u64) {
            let shown = content.lines().count() as u64;
            if o.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
                return format!("Read {shown} of {total} lines");
            }
            return format!("Read {}", plural(shown, "line", "lines"));
        }
        if let Some(url) = o.get("url").and_then(Value::as_str) {
            let size =
                o.get("total_chars").and_then(Value::as_u64).map(|c| format!(" ({} chars)", thousands(c)));
            let title = o.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(url);
            return clip(&format!("Fetched {title}"), width) + &size.unwrap_or_default();
        }
        return String::new();
    }
    if let Some(Value::Array(matches)) = o.get("matches") {
        let count = o.get("count").and_then(Value::as_u64).unwrap_or(matches.len() as u64);
        let files = o.get("files_with_matches").and_then(Value::as_u64);
        let where_ = files.map(|f| format!(" in {}", plural(f, "file", "files"))).unwrap_or_default();
        return format!("Found {}{where_}", plural(count, "match", "matches"));
    }
    if let Some(Value::Array(files)) = o.get("files") {
        if !files.is_empty() && files.iter().all(Value::is_string) {
            let count = o.get("count").and_then(Value::as_u64).unwrap_or(files.len() as u64);
            return format!("Found {}", plural(count, "file", "files"));
        }
        if !files.is_empty() && files.iter().all(Value::is_object) {
            let (mut added, mut removed) = (0, 0);
            for f in files {
                let (a, r) = diff_counts(f.get("diff").and_then(Value::as_str).unwrap_or(""));
                added += a;
                removed += r;
            }
            let what = if files.len() == 1 {
                files[0].get("path").and_then(Value::as_str).unwrap_or("").to_string()
            } else {
                format!("{} files", files.len())
            };
            return clip(&format!("Updated {what}"), width) + &format!(" (+{added} -{removed})");
        }
    }
    if let (Some(bytes), Some(path)) =
        (o.get("bytes_written").and_then(Value::as_u64), o.get("path").and_then(Value::as_str))
    {
        let verb =
            if o.get("created").and_then(Value::as_bool).unwrap_or(false) { "Created" } else { "Wrote" };
        return clip(&format!("{verb} {path}"), width) + &format!(" ({} bytes)", thousands(bytes));
    }
    if o.contains_key("replacements")
        && let Some(path) = o.get("path").and_then(Value::as_str)
    {
        let (a, r) = diff_counts(o.get("diff").and_then(Value::as_str).unwrap_or(""));
        return clip(&format!("Updated {path}"), width) + &format!(" (+{a} -{r})");
    }
    if let (Some(Value::Array(results)), true) = (o.get("results"), o.contains_key("query")) {
        return format!("Found {}", plural(results.len() as u64, "result", "results"));
    }
    if o.get("success").and_then(Value::as_bool) == Some(true)
        && let Some(msg) = o.get("message").and_then(Value::as_str)
    {
        return clip(msg, width);
    }
    String::new()
}

/// One line of a subagent's progress: "subagent 1 on m: tool read_file(path) [iter 2]", and
/// once it ended only how ("completed").
pub fn subagent_line(event: &str, payload: &Value) -> String {
    let get = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let what = if event == "complete" {
        let s = get("status");
        if s.is_empty() { event.to_string() } else { s }
    } else {
        let mut detail = get("tool");
        if detail.is_empty() {
            detail = get("status");
        }
        let args = match payload.get("args") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        if event == "tool" && !args.is_empty() {
            detail = format!("{detail}({})", truncate(&one_line(&args), 60));
        }
        format!("{event} {detail}").trim().to_string()
    };
    let iteration = payload.get("iteration").and_then(Value::as_u64).unwrap_or(0);
    let where_ = if iteration > 0 { format!(" [iter {iteration}]") } else { String::new() };
    let model = get("model");
    let on = if model.is_empty() { String::new() } else { format!(" on {model}") };
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
    format!("subagent {}{on}: {what}{where_}", index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn previews_pick_the_meaningful_argument() {
        assert_eq!(
            tool_preview("terminal", &json!({"command": "ls   -la\n/tmp", "timeout": 5}), 70),
            "ls -la /tmp"
        );
        assert_eq!(tool_preview("read_file", &json!({"path": "src/main.rs"}), 70), "src/main.rs");
        assert_eq!(tool_preview("unknown", &json!({"n": 1, "what": "thing"}), 70), "thing");
        assert_eq!(tool_preview("terminal", &json!({"command": "x".repeat(100)}), 10).chars().count(), 10);
        assert_eq!(
            tool_preview("delegate_task", &json!({"tasks": [{"goal": "a"}, {"goal": "b"}]}), 70),
            "2 tasks: a; b"
        );
    }

    #[test]
    fn failures() {
        assert!(result_failed(r#"{"error": "nope"}"#));
        assert!(!result_failed(r#"{"error": null, "output": "x"}"#));
        assert!(!result_failed("plain text"));
        assert!(result_failed("Error: denied"));
    }

    #[test]
    fn summaries() {
        assert_eq!(tool_summary(r#"{"output": "a\nb\nc", "exit_code": 0}"#, 80), "a … +2 lines");
        assert_eq!(tool_summary(r#"{"output": "", "exit_code": 2}"#, 80), "exit 2 · (no output)");
        assert_eq!(tool_summary(r#"{"content": "1\n2", "total_lines": 2}"#, 80), "Read 2 lines");
        assert_eq!(
            tool_summary(r#"{"content": "1\n2", "total_lines": 9, "truncated": true}"#, 80),
            "Read 2 of 9 lines"
        );
        assert_eq!(tool_summary(r#"{"error": "denied by user\nmore"}"#, 80), "Error: denied by user");
        assert_eq!(
            tool_summary(r#"{"matches": [1,2,3], "files_with_matches": 1}"#, 80),
            "Found 3 matches in 1 file"
        );
        assert_eq!(
            tool_summary(r#"{"files": [{"path": "a.rs", "diff": "--- a\n+++ b\n+x\n-y\n+z"}]}"#, 80),
            "Updated a.rs (+2 -1)"
        );
        assert_eq!(
            tool_summary(r#"{"bytes_written": 1234, "path": "f", "created": true}"#, 80),
            "Created f (1,234 bytes)"
        );
        assert_eq!(tool_summary("just text\nand more", 80), "just text … +1 line");
    }

    #[test]
    fn diffs_are_found() {
        let d = tool_diffs(r#"{"files": [{"path": "a", "diff": "+x"}, {"path": "b", "diff": " "}]}"#);
        assert_eq!(d, vec![("a".to_string(), "+x".to_string())]);
    }

    #[test]
    fn subagent_lines() {
        assert_eq!(
            subagent_line(
                "tool",
                &json!({"index": 0, "tool": "read_file", "args": "x.rs", "iteration": 2, "model": "m"})
            ),
            "subagent 1 on m: tool read_file(x.rs) [iter 2]"
        );
        assert_eq!(
            subagent_line("complete", &json!({"index": 1, "status": "completed"})),
            "subagent 2: completed"
        );
    }
}
