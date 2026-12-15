//! The marks the TUI draws, each named once for what it means. Every one is a single column
//! wide on common terminal fonts (no pictographs that some fonts draw two columns wide).

/// Before the composer's draft and the user's own lines in the transcript.
pub const PROMPT: &str = "❯";
/// Points at the chosen row of a menu, a picker or a card.
pub const POINTER: &str = "❯";
/// Beside the first line of an answer and of each tool call.
pub const MARK: &str = "●";
/// Before what a tool call produced, under the call.
pub const RESULT: &str = "⎿";
/// Stands for lines that are not shown.
pub const MORE: &str = "⋮";
/// The thinking mark, and the welcome box's.
pub const THOUGHT: &str = "✻";
/// The status bar: the model, a turn at work, subagents.
pub const MODEL: &str = "◆";
pub const BUSY: &str = "◐";
pub const AGENTS: &str = "✦";
/// Turns waiting behind the running one.
pub const QUEUED: &str = "⧗";
/// A notice that something needs attention (retry, fallback, warning).
pub const WARN: &str = "▲";
/// A failure.
pub const CROSS: &str = "✗";
/// A success.
pub const CHECK: &str = "✓";
/// Context compression.
pub const COMPRESS: &str = "◇";

/// The spinner's frames, smallest to largest and back, so it pulses.
pub const SPINNER: [&str; 10] = ["·", "✢", "*", "✶", "✻", "✽", "✻", "✶", "*", "✢"];
/// Verbs rotated while waiting so "Thinking…" does not go stale.
pub const SPINNER_VERBS: [&str; 6] =
    ["Thinking", "Pondering", "Contemplating", "Musing", "Deliberating", "Scheming"];
