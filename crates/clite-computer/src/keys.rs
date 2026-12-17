//! Key names for the `key` action: `Enter`, `ctrl+c`, `ctrl+shift+t`, `alt+F4`, `super`.
//!
//! Names follow what people and xdotool write (`Return`, `BackSpace`, `Page_Down`, `cmd`),
//! case-insensitively. A single character is that character's key.

use std::fmt;

/// A key with a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    Control,
    Shift,
    Alt,
    /// Super / Windows / Command.
    Meta,
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    Space,
    CapsLock,
    /// F1 to F12.
    F(u8),
}

impl NamedKey {
    pub fn is_modifier(self) -> bool {
        matches!(self, NamedKey::Control | NamedKey::Shift | NamedKey::Alt | NamedKey::Meta)
    }

    fn parse(name: &str) -> Option<NamedKey> {
        let lower = name.to_ascii_lowercase().replace(['_', '-'], "");
        let key = match lower.as_str() {
            "ctrl" | "control" | "controll" | "controlr" | "ctl" => NamedKey::Control,
            "shift" | "shiftl" | "shiftr" => NamedKey::Shift,
            "alt" | "altl" | "altr" | "option" | "opt" => NamedKey::Alt,
            "super" | "superl" | "superr" | "meta" | "win" | "windows" | "cmd" | "command" => NamedKey::Meta,
            "enter" | "return" | "kpenter" => NamedKey::Enter,
            "tab" => NamedKey::Tab,
            "esc" | "escape" => NamedKey::Escape,
            "backspace" | "bksp" => NamedKey::Backspace,
            "delete" | "del" => NamedKey::Delete,
            "insert" | "ins" => NamedKey::Insert,
            "home" => NamedKey::Home,
            "end" => NamedKey::End,
            "pageup" | "pgup" | "prior" => NamedKey::PageUp,
            "pagedown" | "pgdn" | "next" => NamedKey::PageDown,
            "up" | "uparrow" | "arrowup" => NamedKey::Up,
            "down" | "downarrow" | "arrowdown" => NamedKey::Down,
            "left" | "leftarrow" | "arrowleft" => NamedKey::Left,
            "right" | "rightarrow" | "arrowright" => NamedKey::Right,
            "space" | "spacebar" => NamedKey::Space,
            "capslock" | "caps" => NamedKey::CapsLock,
            f if f.len() >= 2 && f.starts_with('f') => {
                let n: u8 = f[1..].parse().ok()?;
                if !(1..=12).contains(&n) {
                    return None;
                }
                NamedKey::F(n)
            }
            _ => return None,
        };
        Some(key)
    }

    fn label(self) -> String {
        match self {
            NamedKey::Control => "ctrl".into(),
            NamedKey::Shift => "shift".into(),
            NamedKey::Alt => "alt".into(),
            NamedKey::Meta => "super".into(),
            NamedKey::Enter => "Enter".into(),
            NamedKey::Tab => "Tab".into(),
            NamedKey::Escape => "Escape".into(),
            NamedKey::Backspace => "Backspace".into(),
            NamedKey::Delete => "Delete".into(),
            NamedKey::Insert => "Insert".into(),
            NamedKey::Home => "Home".into(),
            NamedKey::End => "End".into(),
            NamedKey::PageUp => "PageUp".into(),
            NamedKey::PageDown => "PageDown".into(),
            NamedKey::Up => "Up".into(),
            NamedKey::Down => "Down".into(),
            NamedKey::Left => "Left".into(),
            NamedKey::Right => "Right".into(),
            NamedKey::Space => "Space".into(),
            NamedKey::CapsLock => "CapsLock".into(),
            NamedKey::F(n) => format!("F{n}"),
        }
    }
}

/// One key: named, or the key of one character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Named(NamedKey),
    Char(char),
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Named(k) => f.write_str(&k.label()),
            Key::Char(c) => write!(f, "{c}"),
        }
    }
}

/// Keys pressed together, in press order (modifiers first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo(pub Vec<Key>);

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(Key::to_string).collect();
        f.write_str(&parts.join("+"))
    }
}

impl KeyCombo {
    /// Whether it holds a modifier other than shift (a shortcut rather than text).
    pub fn is_shortcut(&self) -> bool {
        self.0.iter().any(|k| matches!(k, Key::Named(n) if n.is_modifier() && *n != NamedKey::Shift))
    }
}

/// Most keys in one combo.
pub const MAX_KEYS: usize = 5;

/// Read `ctrl+shift+t`, `Return`, `alt+F4`, `ctrl+plus`. Modifiers come first; the combo ends
/// with at most one key that is not a modifier.
pub fn parse_combo(text: &str) -> Result<KeyCombo, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("key is empty; give a key such as Enter or ctrl+c".into());
    }
    // A lone "+" or a trailing "++" means the plus key.
    let mut parts: Vec<String> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('+') {
            if parts.is_empty() || stripped.is_empty() || stripped.starts_with('+') {
                parts.push("+".into());
                rest = stripped.strip_prefix('+').unwrap_or(stripped);
                continue;
            }
            rest = stripped;
            continue;
        }
        let end = rest.find('+').unwrap_or(rest.len());
        parts.push(rest[..end].trim().to_string());
        rest = &rest[end..];
    }
    let mut keys = Vec::new();
    for part in &parts {
        if part.is_empty() {
            return Err(format!("{text:?} has an empty key between the + signs"));
        }
        let key = if let Some(named) = NamedKey::parse(part) {
            Key::Named(named)
        } else if part.eq_ignore_ascii_case("plus") {
            Key::Char('+')
        } else if part.eq_ignore_ascii_case("minus") {
            Key::Char('-')
        } else {
            let mut chars = part.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Key::Char(c),
                _ => return Err(format!("unknown key {part:?} in {text:?}")),
            }
        };
        keys.push(key);
    }
    if keys.len() > MAX_KEYS {
        return Err(format!("{text:?} presses {} keys at once; at most {MAX_KEYS}", keys.len()));
    }
    let plain = keys.iter().filter(|k| !matches!(k, Key::Named(n) if n.is_modifier())).count();
    if plain > 1 {
        return Err(format!(
            "{text:?} presses more than one key that is not a modifier; send them one call at a time"
        ));
    }
    Ok(KeyCombo(keys))
}
