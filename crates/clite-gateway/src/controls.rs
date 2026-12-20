//! Inline buttons the runner sends (port of `controls.py`): the approval prompt, the copy
//! buttons under an answer, and the `/model` and `/reasoning` pickers. This module only draws
//! them; what a press may do is decided in the runner and in [`crate::pickers`]. The
//! autonomous loop's operator buttons (approvals, escalated questions, proposals, "never
//! suggest this again") are drawn in `clite_cron::operator` and `clite_cron::feedback`; their
//! prefixes are listed here so every platform routes their presses back to the runner.

use clite_agent::slash::REASONING_EFFORTS;
use clite_core::ClarifyChoice;

use crate::event::{Button, Keyboard, SessionSource};

pub const APPROVAL_PREFIX: &str = "ap";
pub const CLARIFY_PREFIX: &str = "cq";
pub const MODEL_PICKER_PREFIX: &str = "mp";
pub const REASONING_PICKER_PREFIX: &str = "rp";

/// The prefixes of the gateway's own buttons.
pub const CALLBACK_PREFIXES: &[&str] = &["ap:", "cq:", "mp:", "rp:"];
/// The autonomous loop's operator buttons (`op:`, `oq:`, `pp:`, `fb:`).
pub use clite_cron::operator::OPERATOR_PREFIXES;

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

/// The button that lets the user type an answer of their own.
pub const CLARIFY_OTHER_LABEL: &str = "Type my own answer";
/// The payload word of that button.
pub const CLARIFY_OTHER: &str = "other";

/// A clarify question's buttons, one choice to a row so long answers stay readable, then the
/// "type my own answer" button. Each press carries the choice's number, bound to `key`.
pub fn clarify_keyboard(key: &str, choices: &[ClarifyChoice], label_bytes: Option<usize>) -> Keyboard {
    let mut rows: Keyboard = choices
        .iter()
        .enumerate()
        .map(|(i, c)| {
            vec![Button::callback(
                button_label(&c.label, false, label_bytes),
                format!("{CLARIFY_PREFIX}:{key}:{}", i + 1),
            )]
        })
        .collect();
    rows.push(vec![Button::callback(
        button_label(CLARIFY_OTHER_LABEL, false, label_bytes),
        format!("{CLARIFY_PREFIX}:{key}:{CLARIFY_OTHER}"),
    )]);
    rows
}

/// The text a clarify question goes out with: the question, and the choices with what each
/// means when the model said. With `buttons` the choices are pressed, otherwise numbered.
pub fn clarify_text(question: &str, choices: &[ClarifyChoice], buttons: bool) -> String {
    let mut text = question.trim().to_string();
    if choices.is_empty() {
        return text;
    }
    let described = choices.iter().any(|c| !c.description.is_empty());
    if buttons && !described {
        text.push_str("\n\nPick an answer below, or type your own.");
        return text;
    }
    text.push('\n');
    for (i, c) in choices.iter().enumerate() {
        text.push_str(&format!("\n{}. {}", i + 1, c.label));
        if !c.description.is_empty() {
            text.push_str(&format!(": {}", c.description));
        }
    }
    if buttons {
        text.push_str("\n\nPick an answer below, or type your own.");
    } else {
        text.push_str("\n\nReply with a number, or type your own answer.");
    }
    text
}

/// What a clarify button's payload picks: `Some(Some(label))` a choice, `Some(None)` the
/// "type my own answer" button, None a payload that names nothing.
pub fn clarify_pick(word: &str, choices: &[ClarifyChoice]) -> Option<Option<String>> {
    if word == CLARIFY_OTHER {
        return Some(None);
    }
    let n: usize = word.parse().ok()?;
    choices.get(n.checked_sub(1)?).map(|c| Some(c.label.clone()))
}

/// Buttons given as JSON (`[[{"text", "callback_data"}]]`, as the autonomous loop writes
/// them) as a keyboard. Rows without a usable button are dropped.
pub fn keyboard_from_json(rows: &serde_json::Value) -> Keyboard {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let buttons: Vec<Button> = row
                .as_array()?
                .iter()
                .filter_map(|b| {
                    let text = b.get("text")?.as_str()?;
                    let data = b.get("callback_data")?.as_str()?;
                    Some(Button::callback(text, data))
                })
                .collect();
            (!buttons.is_empty()).then_some(buttons)
        })
        .collect()
}

/// Whether `data` is a press the runner handles.
pub fn is_runner_callback(data: &str) -> bool {
    CALLBACK_PREFIXES.iter().chain(OPERATOR_PREFIXES).any(|p| data.starts_with(p))
}

/// Whether `data` is one of the autonomous loop's operator buttons.
pub fn is_operator_callback(data: &str) -> bool {
    OPERATOR_PREFIXES.iter().any(|p| data.starts_with(p))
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

// ── the /model and /reasoning pickers ────────────────────────────────────────────────────

/// Choices on one page of the model picker.
pub const PICKER_PAGE_SIZE: usize = 8;
/// The `/reasoning` choice that means "the model's own default".
pub const REASONING_DEFAULT: &str = "default";
const REASONING_ROW: usize = 4;

/// The `/reasoning` picker's choices: the model's default first, then least thinking to most.
pub fn reasoning_choices() -> Vec<&'static str> {
    std::iter::once(REASONING_DEFAULT).chain(REASONING_EFFORTS).collect()
}

/// A `/model` picker owned by one authorized gateway session.
#[derive(Debug, Clone, Default)]
pub struct ModelPicker {
    pub key: String,
    pub session_key: String,
    pub source: SessionSource,
    /// The message the picker was sent as; a press on any other message is refused.
    pub message_id: String,
    pub providers: Vec<String>,
    pub provider: Option<String>,
    /// A grouped provider (a router) adds one step: its models are picked per group first.
    pub groups: Vec<String>,
    pub group: Option<String>,
    pub models: Vec<String>,
    pub page: usize,
}

/// `text` marked with "✓ " when `current`, shortened with an ellipsis to fit `max_bytes` of
/// UTF-8 without splitting a character. `None` means the platform sets no limit.
pub fn button_label(text: &str, current: bool, max_bytes: Option<usize>) -> String {
    let prefix = if current { "✓ " } else { "" };
    let mut label = text.to_string();
    if let Some(max) = max_bytes {
        let budget = max.saturating_sub(prefix.len());
        if label.len() > budget {
            let mut cut = budget.saturating_sub("…".len());
            while cut > 0 && !label.is_char_boundary(cut) {
                cut -= 1;
            }
            label.truncate(cut);
            label.push('…');
        }
    }
    format!("{prefix}{label}")
}

/// The vendor group of a router model id: `th/glm-4.7` -> `th`. An id without a
/// slash has no vendor prefix; the empty string keeps it addressable.
pub fn model_group(model_id: &str) -> &str {
    model_id.split_once('/').map(|(head, _)| head).unwrap_or("")
}

/// The distinct `x/` vendor groups of `models`, alphabetically. Empty for a flat list.
pub fn groups_from_models(models: &[String]) -> Vec<String> {
    let groups: std::collections::BTreeSet<&str> =
        models.iter().filter(|m| m.contains('/')).map(|m| model_group(m)).collect();
    groups.into_iter().map(str::to_string).collect()
}

/// The model ids the picker currently lists: one group's slice, or all of them.
pub fn visible_models(picker: &ModelPicker) -> Vec<String> {
    match (&picker.group, picker.groups.is_empty()) {
        (Some(group), false) => picker.models.iter().filter(|m| model_group(m) == group).cloned().collect(),
        _ => picker.models.clone(),
    }
}

/// The picker's message text and buttons for its current page. Clamps `picker.page`.
///
/// A grouped provider (a router in front of many vendors) adds one step: the providers step
/// is followed by a group step before the models of one group are listed.
pub fn model_picker_view(
    picker: &mut ModelPicker,
    current_provider: &str,
    current_model: &str,
    label_bytes: Option<usize>,
) -> (String, Keyboard) {
    let selecting_provider = picker.provider.is_none();
    let selecting_group = !selecting_provider && picker.group.is_none() && !picker.groups.is_empty();
    let choices = if selecting_provider {
        picker.providers.clone()
    } else if selecting_group {
        picker.groups.clone()
    } else {
        visible_models(picker)
    };
    let total_pages = choices.len().div_ceil(PICKER_PAGE_SIZE).max(1);
    picker.page = picker.page.min(total_pages - 1);
    let start = picker.page * PICKER_PAGE_SIZE;
    let data = format!("{MODEL_PICKER_PREFIX}:{}", picker.key);

    let mut buttons = Vec::new();
    for (index, choice) in choices.iter().enumerate().skip(start).take(PICKER_PAGE_SIZE) {
        let (current, action) = if selecting_provider {
            (choice == current_provider, "provider")
        } else if selecting_group {
            (false, "group")
        } else {
            (picker.provider.as_deref() == Some(current_provider) && choice == current_model, "select")
        };
        let mut label_text = choice.as_str();
        if let (false, false, Some(group)) =
            (selecting_provider, selecting_group, picker.group.as_deref().filter(|g| !g.is_empty()))
        {
            // Inside a group the prefix would repeat on every button; drop it from the label.
            label_text = label_text.strip_prefix(&format!("{group}/")).unwrap_or(label_text);
        }
        let label = button_label(label_text, current, label_bytes);
        buttons.push(Button::callback(label, format!("{data}:{action}:{index}")));
    }
    let mut rows: Keyboard = buttons.chunks(2).map(|row| row.to_vec()).collect();

    if total_pages > 1 {
        let mut navigation = Vec::new();
        if picker.page > 0 {
            navigation.push(Button::callback("◀ Prev", format!("{data}:page:{}", picker.page - 1)));
        }
        navigation
            .push(Button::callback(format!("{}/{total_pages}", picker.page + 1), format!("{data}:noop")));
        if picker.page + 1 < total_pages {
            navigation.push(Button::callback("Next ▶", format!("{data}:page:{}", picker.page + 1)));
        }
        rows.push(navigation);
    }
    if !selecting_provider {
        rows.push(vec![Button::callback("◀ Back", format!("{data}:back:0"))]);
    }
    rows.push(vec![Button::callback("Cancel", format!("{data}:cancel"))]);

    let position = format!("({}/{total_pages})", picker.page + 1);
    let provider = picker.provider.clone().unwrap_or_default();
    let text = if selecting_provider {
        format!("Model: {current_model}\nChoose a provider {position}.")
    } else if selecting_group {
        format!("Provider: {provider}\nChoose a group {position}.")
    } else {
        let place = match picker.group.as_deref().filter(|g| !g.is_empty()) {
            Some(group) => format!("{provider} / {group}"),
            None => provider,
        };
        format!("Provider: {place}\nChoose a model {position}.")
    };
    (text, rows)
}

/// The `/reasoning` picker: the level now (`""` is the model's default) and a button per
/// choice, the current one marked, four to a row, then Cancel.
pub fn reasoning_picker_view(key: &str, current: &str, label_bytes: Option<usize>) -> (String, Keyboard) {
    let data = format!("{REASONING_PICKER_PREFIX}:{key}");
    let chosen = if current.is_empty() { REASONING_DEFAULT } else { current };
    let buttons: Vec<Button> = reasoning_choices()
        .into_iter()
        .map(|choice| {
            Button::callback(
                button_label(choice, choice == chosen, label_bytes),
                format!("{data}:set:{choice}"),
            )
        })
        .collect();
    let mut rows: Keyboard = buttons.chunks(REASONING_ROW).map(|row| row.to_vec()).collect();
    rows.push(vec![Button::callback("Cancel", format!("{data}:cancel"))]);
    let shown = if current.is_empty() { "model default" } else { current };
    (format!("Reasoning effort: {shown}. Pick one:"), rows)
}
