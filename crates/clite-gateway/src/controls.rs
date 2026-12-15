//! Inline buttons the runner sends (port of `controls.py`): the approval prompt and the copy
//! buttons under an answer. What a press may do is decided in the runner.

use crate::event::{Button, Keyboard};

pub const APPROVAL_PREFIX: &str = "ap";
pub const MODEL_PICKER_PREFIX: &str = "mp";
pub const REASONING_PICKER_PREFIX: &str = "rp";

/// Every prefix a platform routes back to the runner.
pub const CALLBACK_PREFIXES: &[&str] = &["ap:", "mp:", "rp:"];

pub const APPROVAL_BUTTONS: [(&str, &str); 4] = [
    ("Approve once", "once"),
    ("Approve for session", "session"),
    ("Always approve", "always"),
    ("Deny", "deny"),
];

/// The Bot API caps a copy button's payload at 256 characters and the keyboard at four rows.
pub const COPY_BUTTON_MAX_CHARS: usize = 256;
pub const COPY_BUTTON_MAX_BUTTONS: usize = 4;

/// The approval prompt's buttons, two to a row, each bound to the prompt `key`.
pub fn approval_keyboard(key: &str, offered: &[&str]) -> Keyboard {
    let buttons: Vec<Button> = APPROVAL_BUTTONS
        .iter()
        .filter(|(_, choice)| offered.is_empty() || offered.contains(choice))
        .map(|(label, choice)| Button::callback(*label, format!("{APPROVAL_PREFIX}:{key}:{choice}")))
        .collect();
    buttons.chunks(2).map(|row| row.to_vec()).collect()
}

/// Whether `data` is a press the runner handles.
pub fn is_runner_callback(data: &str) -> bool {
    CALLBACK_PREFIXES.iter().any(|p| data.starts_with(p))
}

/// The bodies of the fenced code blocks in `text`.
pub fn fenced_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut fence: Option<&str> = None;
    let mut body = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        match fence {
            None => {
                for marker in ["```", "~~~"] {
                    if trimmed.starts_with(marker) {
                        fence = Some(marker);
                        body.clear();
                        break;
                    }
                }
            }
            Some(marker) => {
                if trimmed.trim_end() == marker {
                    blocks.push(body.join("\n"));
                    fence = None;
                } else {
                    body.push(line);
                }
            }
        }
    }
    blocks
}

/// Copy buttons for an answer: one per fenced block (a long one split into consecutive
/// chunks), at most four. Empty when the answer has no code.
pub fn copy_keyboard(answer: &str) -> Keyboard {
    let mut rows = Vec::new();
    let blocks = fenced_blocks(answer);
    let many = blocks.len() > 1;
    'outer: for (index, block) in blocks.iter().enumerate() {
        let chars: Vec<char> = block.chars().collect();
        if chars.iter().all(|c| c.is_whitespace()) {
            continue;
        }
        let pieces: Vec<String> =
            chars.chunks(COPY_BUTTON_MAX_CHARS).map(|c| c.iter().collect::<String>()).collect();
        let split = pieces.len() > 1;
        for (part, piece) in pieces.iter().enumerate() {
            if rows.len() >= COPY_BUTTON_MAX_BUTTONS {
                break 'outer;
            }
            let mut label = if many { format!("Copy code {}", index + 1) } else { "Copy code".to_string() };
            if split {
                label.push_str(&format!(" ({}/{})", part + 1, pieces.len()));
            }
            rows.push(vec![Button::copy(label, piece.clone())]);
        }
    }
    rows
}
