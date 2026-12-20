//! The plain prompt (when there is no terminal for the TUI) and `chat -q` (one turn, answer on
//! stdout, everything else on stderr). Port of `clite/cli/repl.py`.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

use async_trait::async_trait;
use clite_agent::{Runtime, SlashAction, TurnReport};
use clite_core::approval::{ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice};
use clite_core::{AgentEvent, EventSink, StatusKind, SubagentEvent};
use serde_json::{Value, json};

// ── approvals on stdin ───────────────────────────────────────────────────────────────────

/// Asks on stderr and reads the answer from stdin when stdin is a terminal; denies otherwise
/// (nobody can answer a pipe).
pub struct StdinApprover {
    interactive: bool,
}

impl StdinApprover {
    pub fn new() -> Self {
        StdinApprover { interactive: std::io::stdin().is_terminal() }
    }
}

fn read_answer(prompt: String) -> Option<String> {
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

pub fn parse_choice(answer: &str, allowed: &[ApprovalChoice]) -> ApprovalChoice {
    let wanted = match answer.trim().to_lowercase().as_str() {
        "o" | "once" | "y" | "yes" => ApprovalChoice::Once,
        "s" | "session" => ApprovalChoice::Session,
        "a" | "always" => ApprovalChoice::Always,
        _ => ApprovalChoice::Deny,
    };
    if allowed.is_empty() || allowed.contains(&wanted) { wanted } else { ApprovalChoice::Deny }
}

#[async_trait]
impl Approver for StdinApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        if !self.interactive {
            return ApprovalChoice::Deny;
        }
        let choices = if request.choices.is_empty() {
            vec![ApprovalChoice::Once, ApprovalChoice::Deny]
        } else {
            request.choices.clone()
        };
        let menu: Vec<String> = choices
            .iter()
            .map(|c| {
                let s = c.as_str();
                format!("[{}]{}", &s[..1], &s[1..])
            })
            .collect();
        let prompt = format!(
            "\n  {} wants to run something that needs your approval: {}\n    {}\n  {} > ",
            request.tool_name,
            request.description,
            request.command,
            menu.join("  ")
        );
        let answer = tokio::task::spawn_blocking(move || read_answer(prompt)).await.ok().flatten();
        answer.map(|a| parse_choice(&a, &choices)).unwrap_or(ApprovalChoice::Deny)
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        if !self.interactive {
            return None;
        }
        let prompt = clarify_prompt(&question, &choices);
        let answer = tokio::task::spawn_blocking(move || read_answer(prompt)).await.ok().flatten()?;
        match clarify_reply(&answer, &choices) {
            ClarifyReply::Answer(a) => Some(a),
            ClarifyReply::Skip => None,
            ClarifyReply::Other => {
                let ask = || read_answer("  Your answer > ".to_string());
                let answer = tokio::task::spawn_blocking(ask).await.ok().flatten()?;
                let answer = answer.trim().to_string();
                (!answer.is_empty()).then_some(answer)
            }
        }
    }
}

/// The plain prompt's clarify question: the choices numbered, with "type your own answer" last.
pub fn clarify_prompt(question: &str, choices: &[ClarifyChoice]) -> String {
    let mut prompt = format!("\n  The agent asks: {question}\n");
    for (i, c) in choices.iter().enumerate() {
        prompt.push_str(&format!("    {}. {}\n", i + 1, c.label));
        if !c.description.is_empty() {
            prompt.push_str(&format!("       {}\n", c.description));
        }
    }
    if choices.is_empty() {
        prompt.push_str("  > ");
    } else {
        prompt.push_str(&format!("    {}. Type your own answer\n", choices.len() + 1));
        prompt.push_str("  Pick a number, or type your answer > ");
    }
    prompt
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClarifyReply {
    Answer(String),
    /// The "type your own answer" number: ask for the words.
    Other,
    Skip,
}

/// What a reply to [`clarify_prompt`] means.
pub fn clarify_reply(reply: &str, choices: &[ClarifyChoice]) -> ClarifyReply {
    let t = reply.trim();
    if t.is_empty() {
        return ClarifyReply::Skip;
    }
    if !choices.is_empty() && t.parse::<usize>().ok() == Some(choices.len() + 1) {
        return ClarifyReply::Other;
    }
    match ClarifyChoice::pick(choices, t) {
        Some(c) => ClarifyReply::Answer(c.label.clone()),
        None => ClarifyReply::Answer(t.to_string()),
    }
}

// ── progress display ─────────────────────────────────────────────────────────────────────

/// What the event printer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Display {
    /// Stream answer text to stdout as it arrives (the prompt) or not (`-q` prints it at the end).
    pub stream_answer: bool,
    /// off | new | all | verbose
    pub tools: ToolLevel,
    pub statuses: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolLevel {
    Off,
    On,
    Verbose,
}

impl ToolLevel {
    pub fn parse(level: &str) -> Self {
        match level {
            "off" => ToolLevel::Off,
            "verbose" => ToolLevel::Verbose,
            _ => ToolLevel::On,
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        format!("{}…", one_line.chars().take(max - 1).collect::<String>())
    }
}

/// `terminal: ls -la` style one-line preview of a tool's arguments.
pub fn args_preview(args: &Value) -> String {
    match args {
        Value::Object(map) => {
            let parts: Vec<String> = map
                .values()
                .filter_map(|v| match v {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(_) | Value::Null => None,
                    other => Some(other.to_string()),
                })
                .collect();
            clip(&parts.join(" "), 90)
        }
        Value::Null => String::new(),
        other => clip(&other.to_string(), 90),
    }
}

fn status_label(kind: &StatusKind) -> &'static str {
    match kind {
        StatusKind::Compressing => "compressing",
        StatusKind::Compressed => "compressed",
        StatusKind::Retry => "retry",
        StatusKind::Fallback => "fallback",
        StatusKind::Warning => "warning",
        StatusKind::Title => "title",
        StatusKind::Review => "review",
        StatusKind::Goal => "goal",
        StatusKind::Reading => "reading",
    }
}

/// One rendered line on stderr for an event (None: nothing to show).
pub fn progress_line(event: &AgentEvent, display: &Display) -> Option<String> {
    match event {
        AgentEvent::ToolStart { name, args, .. } if display.tools != ToolLevel::Off => {
            Some(format!("  ┊ {name} {}", args_preview(args)).trim_end().to_string())
        }
        AgentEvent::ToolComplete { name, result, seconds, .. } if display.tools != ToolLevel::Off => {
            let failed = serde_json::from_str::<Value>(result)
                .ok()
                .is_some_and(|v| v.get("error").is_some_and(|e| !e.is_null()));
            let mut line = format!("  ┊ {name} {} in {seconds:.1}s", if failed { "failed" } else { "done" });
            if display.tools == ToolLevel::Verbose {
                line.push_str(&format!(": {}", clip(result, 160)));
            }
            Some(line)
        }
        AgentEvent::Status { kind: StatusKind::Title, .. } => None,
        AgentEvent::Status { kind, text } if display.statuses => {
            Some(format!("  · {}: {text}", status_label(kind)))
        }
        AgentEvent::Subagent { event, payload } if display.tools != ToolLevel::Off => {
            let goal = payload["goal"].as_str().unwrap_or("");
            match event {
                SubagentEvent::Start => Some(format!("  ┊ subagent started: {}", clip(goal, 80))),
                SubagentEvent::Tool => Some(format!(
                    "  ┊   {} {}",
                    payload["tool"].as_str().unwrap_or(""),
                    payload["args"].as_str().unwrap_or("")
                )),
                SubagentEvent::Complete => {
                    Some(format!("  ┊ subagent {}", payload["status"].as_str().unwrap_or("finished")))
                }
                // The plain REPL prints steps, not the subagent's streaming text.
                SubagentEvent::Text => None,
            }
        }
        _ => None,
    }
}

/// Print events until the sink closes or `stop` fires (then drain what is queued). Returns
/// whether any answer text was streamed.
async fn print_events(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    display: Display,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> bool {
    let mut streamed = false;
    let mut at_line_start = true;
    let mut stopping = false;
    loop {
        let event = if stopping {
            match rx.try_recv() {
                Ok(e) => e,
                Err(_) => break,
            }
        } else {
            tokio::select! {
                e = rx.recv() => match e {
                    Some(e) => e,
                    None => break,
                },
                _ = &mut stop => {
                    stopping = true;
                    continue;
                }
            }
        };
        if let AgentEvent::Delta { text } = &event {
            if display.stream_answer && !text.is_empty() {
                print!("{text}");
                let _ = std::io::stdout().flush();
                streamed = true;
                at_line_start = text.ends_with('\n');
            }
            continue;
        }
        if let AgentEvent::ToolStart { .. } = &event
            && display.stream_answer
            && !at_line_start
        {
            println!();
            at_line_start = true;
        }
        if let Some(line) = progress_line(&event, &display) {
            eprintln!("{line}");
        }
    }
    if streamed && !at_line_start {
        println!();
    }
    streamed
}

/// Run one turn with progress on stderr. Ctrl-C interrupts the turn.
async fn run_turn(rt: &Arc<Runtime>, text: String, display: Display) -> anyhow::Result<(TurnReport, bool)> {
    let (sink, rx) = EventSink::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let printer = tokio::spawn(print_events(rx, display, stop_rx));
    let turn = rt.run_turn_report(text, sink);
    tokio::pin!(turn);
    let report = loop {
        tokio::select! {
            r = &mut turn => break r,
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n  · interrupting…");
                rt.interrupt();
            }
        }
    };
    let _ = stop_tx.send(());
    let streamed = printer.await.unwrap_or(false);
    Ok((report?, streamed))
}

// ── chat -q ──────────────────────────────────────────────────────────────────────────────

pub struct OneShot {
    pub json: bool,
    pub quiet: bool,
    pub images: Vec<String>,
}

/// `chat -q`: the answer on stdout, tool calls and notices on stderr. Exit 0 when the turn
/// completed, 1 otherwise.
pub async fn run_single_query(rt: Arc<Runtime>, query: &str, opts: OneShot) -> anyhow::Result<i32> {
    if query.trim_start().starts_with('/') {
        let result = rt.slash(query.trim()).await;
        if result.is_error {
            eprintln!("{}", result.text);
            return Ok(1);
        }
        if let Some(SlashAction::Submit(text)) = &result.action {
            return Box::pin(run_single_query(rt.clone(), text, opts)).await;
        }
        println!("{}", result.text);
        return Ok(0);
    }
    for image in &opts.images {
        rt.queue_image(image)?;
    }
    let quiet = opts.quiet || opts.json;
    let display = Display {
        stream_answer: false,
        tools: if quiet { ToolLevel::Off } else { ToolLevel::On },
        statuses: !quiet,
    };
    let (report, _) = run_turn(&rt, query.to_string(), display).await?;
    if opts.json {
        let doc = json!({
            "final_response": report.final_text,
            "completed": report.completed,
            "interrupted": report.interrupted,
            "error": report.error,
            "exit_reason": report.exit_reason,
            "session_id": rt.session_id(),
            "title": rt.title(),
            "model": rt.model(),
            "provider": rt.provider(),
            "iterations": report.iterations,
            "api_calls": report.api_calls,
            "usage": report.usage,
        });
        println!("{doc}");
    } else {
        if !report.final_text.is_empty() {
            println!("{}", report.final_text);
        }
        if let Some(error) = &report.error
            && !report.final_text.contains(error.as_str())
        {
            eprintln!("Error: {error}");
        } else if report.interrupted {
            eprintln!("  · interrupted");
        }
    }
    Ok(if report.completed { 0 } else { 1 })
}

// ── the plain prompt ─────────────────────────────────────────────────────────────────────

fn read_line_blocking(prompt: &'static str, show_prompt: bool) -> Option<String> {
    if show_prompt {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
    }
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
    }
}

/// The interactive loop without the TUI: one line in, one turn out. Slash commands work as in
/// the TUI. Returns the exit code.
pub async fn run_repl(rt: Arc<Runtime>, images: Vec<String>) -> anyhow::Result<i32> {
    let interactive = std::io::stdin().is_terminal();
    for image in &images {
        rt.queue_image(image)?;
    }
    if interactive {
        let title = rt.title();
        eprintln!(
            "{} {}  ·  {} via {}  ·  session {}{}",
            clite_core::DISPLAY_NAME,
            clite_core::VERSION,
            rt.model(),
            rt.provider(),
            rt.session_id(),
            if title.is_empty() { String::new() } else { format!(" ({title})") }
        );
        eprintln!("Type a message, /help for commands, /quit to leave.\n");
    }
    let display =
        Display { stream_answer: true, tools: ToolLevel::parse(&rt.tool_progress()), statuses: true };
    let mut pending: Option<String> = None;
    loop {
        let line = match pending.take() {
            Some(text) => text,
            None => match tokio::task::spawn_blocking(move || read_line_blocking("› ", interactive)).await?
            {
                Some(line) => line,
                None => break,
            },
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if text.starts_with('/') && !text.starts_with("//") {
            let result = rt.slash(text).await;
            match &result.action {
                Some(SlashAction::Quit) => break,
                Some(SlashAction::Submit(next)) | Some(SlashAction::Queue(next)) => {
                    pending = Some(next.clone());
                    continue;
                }
                Some(SlashAction::Clipboard(copied)) => {
                    println!("{copied}");
                    continue;
                }
                Some(SlashAction::Clear) => {
                    if interactive {
                        print!("\x1b[2J\x1b[H");
                    }
                    continue;
                }
                _ => {}
            }
            if !result.text.is_empty() {
                if result.is_error {
                    eprintln!("{}", result.text);
                } else {
                    println!("{}", result.text);
                }
            }
            continue;
        }
        let input = text.strip_prefix('/').filter(|_| text.starts_with("//")).unwrap_or(text).to_string();
        let display = Display { tools: ToolLevel::parse(&rt.tool_progress()), ..display };
        match run_turn(&rt, input, display).await {
            Ok((report, streamed)) => {
                if !report.final_text.is_empty() && !streamed {
                    println!("{}", report.final_text);
                }
                if let Some(error) = &report.error {
                    eprintln!("Error: {error}");
                } else if report.interrupted {
                    eprintln!("  · interrupted");
                }
            }
            Err(e) => eprintln!("Error: {e}"),
        }
        if interactive {
            println!();
        }
    }
    if !rt.history().is_empty() {
        let id = rt.session_id();
        eprintln!("Session {id} saved. Resume it with: clite-rust --resume {id}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clarify_lists_choices_with_a_type_your_own_line() {
        let choices =
            vec![ClarifyChoice::with_description("main", "the stable branch"), ClarifyChoice::new("dev")];
        let p = clarify_prompt("Which branch?", &choices);
        assert!(p.contains("1. main\n       the stable branch\n"), "{p}");
        assert!(p.contains("3. Type your own answer"), "{p}");
        assert!(!clarify_prompt("Name?", &[]).contains("Type your own"));
        assert_eq!(clarify_reply("2", &choices), ClarifyReply::Answer("dev".into()));
        assert_eq!(clarify_reply("Main", &choices), ClarifyReply::Answer("main".into()));
        assert_eq!(clarify_reply("3", &choices), ClarifyReply::Other);
        assert_eq!(clarify_reply("staging please", &choices), ClarifyReply::Answer("staging please".into()));
        assert_eq!(clarify_reply("  ", &choices), ClarifyReply::Skip);
        assert_eq!(clarify_reply("1", &[]), ClarifyReply::Answer("1".into()));
    }

    #[test]
    fn choices_parse_and_respect_the_offer() {
        let all = ApprovalChoice::ALL.to_vec();
        assert_eq!(parse_choice("o", &all), ApprovalChoice::Once);
        assert_eq!(parse_choice("Session", &all), ApprovalChoice::Session);
        assert_eq!(parse_choice("a", &all), ApprovalChoice::Always);
        assert_eq!(parse_choice("", &all), ApprovalChoice::Deny);
        let narrow = vec![ApprovalChoice::Once, ApprovalChoice::Deny];
        assert_eq!(parse_choice("always", &narrow), ApprovalChoice::Deny);
    }

    #[test]
    fn progress_lines() {
        let display = Display { stream_answer: false, tools: ToolLevel::On, statuses: true };
        let start = AgentEvent::ToolStart {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({"command": "ls -la"}),
        };
        assert_eq!(progress_line(&start, &display).unwrap(), "  ┊ terminal ls -la");
        let done = AgentEvent::ToolComplete {
            call_id: "1".into(),
            name: "terminal".into(),
            args: json!({}),
            result: r#"{"error":"boom"}"#.into(),
            seconds: 0.25,
        };
        assert_eq!(progress_line(&done, &display).unwrap(), "  ┊ terminal failed in 0.2s");
        let off = Display { tools: ToolLevel::Off, ..display };
        assert!(progress_line(&start, &off).is_none());
        let retry =
            AgentEvent::Status { kind: StatusKind::Retry, text: "HTTP 503 - retrying in 2s (1/3)".into() };
        assert_eq!(progress_line(&retry, &display).unwrap(), "  · retry: HTTP 503 - retrying in 2s (1/3)");
    }
}
