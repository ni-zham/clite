//! Keyboard and mouse input.
//!
//! The TUI reads the terminal's bytes itself and parses them here instead of using
//! crossterm's event reader, because crossterm drops sequences it does not know: foot (and
//! xterm with modifyOtherKeys) sends Shift+Enter as `CSI 27;2;13~`, which crossterm's parser
//! rejects, so the key never arrived. This parser knows the legacy xterm encodings, xterm's
//! modifyOtherKeys (`CSI 27;mod;code~`), the kitty keyboard protocol (`CSI code;mod u`),
//! bracketed paste and SGR mouse reports. It is pure: bytes in, events out, so every encoding
//! is covered by a unit test.

/// Modifier keys held with a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// Super / Cmd (kitty protocol only).
    pub sup: bool,
}

impl Mods {
    pub const NONE: Mods = Mods { shift: false, alt: false, ctrl: false, sup: false };
    pub const SHIFT: Mods = Mods { shift: true, alt: false, ctrl: false, sup: false };
    pub const ALT: Mods = Mods { shift: false, alt: true, ctrl: false, sup: false };
    pub const CTRL: Mods = Mods { shift: false, alt: false, ctrl: true, sup: false };

    /// From the xterm/kitty modifier parameter (1 + bitmask).
    pub fn from_param(p: u32) -> Self {
        let m = p.saturating_sub(1);
        Mods { shift: m & 1 != 0, alt: m & 2 != 0, ctrl: m & 4 != 0, sup: m & 8 != 0 }
    }
    pub fn is_empty(&self) -> bool {
        !(self.shift || self.alt || self.ctrl || self.sup)
    }
    pub fn only_shift(&self) -> bool {
        self.shift && !self.alt && !self.ctrl && !self.sup
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Insert,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    pub code: KeyCode,
    pub mods: Mods,
}

impl Key {
    pub const fn new(code: KeyCode, mods: Mods) -> Self {
        Key { code, mods }
    }
    pub const fn plain(code: KeyCode) -> Self {
        Key { code, mods: Mods::NONE }
    }
    pub fn ch(c: char) -> Self {
        Key::plain(KeyCode::Char(c))
    }
    pub fn ctrl(c: char) -> Self {
        Key::new(KeyCode::Char(c), Mods::CTRL)
    }
    pub fn alt(c: char) -> Self {
        Key::new(KeyCode::Char(c), Mods::ALT)
    }
    /// True for Ctrl+`c` (and nothing else held but maybe Shift).
    pub fn is_ctrl(&self, c: char) -> bool {
        self.mods.ctrl
            && !self.mods.alt
            && matches!(self.code, KeyCode::Char(x) if x.eq_ignore_ascii_case(&c))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    ScrollUp,
    ScrollDown,
    /// The left button went down.
    Press,
    /// The pointer moved with the left button held.
    Drag,
    Release,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mouse {
    pub kind: MouseKind,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(Key),
    Paste(String),
    Mouse(Mouse),
    FocusGained,
    FocusLost,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Incremental parser over the terminal's input bytes.
#[derive(Debug, Default)]
pub struct Parser {
    buf: Vec<u8>,
    paste: Option<Vec<u8>>,
}

enum Step {
    /// An event (or nothing) and how many bytes it used.
    Done(Option<InputEvent>, usize),
    /// The bytes so far could still grow into a sequence.
    Incomplete,
}

impl Parser {
    pub fn new() -> Self {
        Parser::default()
    }

    /// Feed bytes; returns every complete event. An incomplete escape sequence is held until
    /// more bytes come or [`Parser::flush`] is called (the caller's escape timeout).
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<InputEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        self.drain(&mut out, false);
        out
    }

    /// True when bytes are held back waiting for the rest of a sequence.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty() && self.paste.is_none()
    }

    /// The escape timeout ran out: what is held is a key after all (a lone Esc, or Alt+…).
    pub fn flush(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        if self.paste.is_some() {
            return out;
        }
        self.drain(&mut out, true);
        out
    }

    fn drain(&mut self, out: &mut Vec<InputEvent>, force: bool) {
        loop {
            if let Some(paste) = &mut self.paste {
                if let Some(at) = find(&self.buf, PASTE_END) {
                    paste.extend_from_slice(&self.buf[..at]);
                    self.buf.drain(..at + PASTE_END.len());
                    let bytes = self.paste.take().unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
                    out.push(InputEvent::Paste(text));
                    continue;
                }
                // Keep a tail that may be the start of the end marker.
                let keep = held_prefix(&self.buf, PASTE_END);
                let cut = self.buf.len() - keep;
                paste.extend_from_slice(&self.buf[..cut]);
                self.buf.drain(..cut);
                return;
            }
            if self.buf.is_empty() {
                return;
            }
            if self.buf.starts_with(PASTE_START) {
                self.buf.drain(..PASTE_START.len());
                self.paste = Some(Vec::new());
                continue;
            }
            match parse_one(&self.buf, force) {
                Step::Done(ev, used) => {
                    self.buf.drain(..used.max(1).min(self.buf.len()));
                    if let Some(ev) = ev {
                        out.push(ev);
                    }
                }
                Step::Incomplete => {
                    if force {
                        // A sequence that never finished: drop its first byte as Esc.
                        self.buf.drain(..1);
                        out.push(InputEvent::Key(Key::plain(KeyCode::Esc)));
                        continue;
                    }
                    return;
                }
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn held_prefix(buf: &[u8], marker: &[u8]) -> usize {
    let max = buf.len().min(marker.len() - 1);
    (1..=max).rev().find(|&i| buf.ends_with(&marker[..i])).unwrap_or(0)
}

fn key(code: KeyCode, mods: Mods) -> Step {
    Step::Done(Some(InputEvent::Key(Key::new(shift_tab(code, mods), mods))), 0)
}

/// Shift+Tab is Back-Tab however the terminal spells it: `CSI Z`, or Tab with Shift in the
/// kitty protocol (`CSI 9;2u`) and xterm's modifyOtherKeys (`CSI 27;2;9~`).
fn shift_tab(code: KeyCode, mods: Mods) -> KeyCode {
    if code == KeyCode::Tab && mods.shift { KeyCode::BackTab } else { code }
}

fn with_len(step: Step, len: usize) -> Step {
    match step {
        Step::Done(ev, _) => Step::Done(ev, len),
        s => s,
    }
}

fn parse_one(buf: &[u8], force: bool) -> Step {
    let b = buf[0];
    match b {
        0x1b => parse_escape(buf, force),
        b'\r' => with_len(key(KeyCode::Enter, Mods::NONE), 1),
        // Ctrl+J: a raw newline. Shift/Ctrl+Enter on many legacy terminals.
        b'\n' => with_len(key(KeyCode::Char('j'), Mods::CTRL), 1),
        b'\t' => with_len(key(KeyCode::Tab, Mods::NONE), 1),
        0x7f => with_len(key(KeyCode::Backspace, Mods::NONE), 1),
        0x08 => with_len(key(KeyCode::Backspace, Mods::CTRL), 1),
        0x00 => with_len(key(KeyCode::Char(' '), Mods::CTRL), 1),
        0x01..=0x1a => with_len(key(KeyCode::Char((b - 1 + b'a') as char), Mods::CTRL), 1),
        0x1c..=0x1f => with_len(key(KeyCode::Char((b - 0x1c + b'4') as char), Mods::CTRL), 1),
        _ => parse_utf8(buf, force),
    }
}

fn parse_utf8(buf: &[u8], force: bool) -> Step {
    let need = match buf[0] {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return Step::Done(None, 1),
    };
    if buf.len() < need {
        return if force { Step::Done(None, buf.len()) } else { Step::Incomplete };
    }
    match std::str::from_utf8(&buf[..need]) {
        Ok(s) => {
            // Shift is implied by the character itself; it is not reported as a modifier.
            let c = s.chars().next().unwrap_or('\u{fffd}');
            with_len(key(KeyCode::Char(c), Mods::NONE), need)
        }
        Err(_) => Step::Done(None, 1),
    }
}

fn parse_escape(buf: &[u8], force: bool) -> Step {
    if buf.len() == 1 {
        return if force { with_len(key(KeyCode::Esc, Mods::NONE), 1) } else { Step::Incomplete };
    }
    match buf[1] {
        b'[' => parse_csi(buf, force),
        b'O' => {
            if buf.len() < 3 {
                return if force {
                    with_len(key(KeyCode::Char('O'), Mods::ALT), 2)
                } else {
                    Step::Incomplete
                };
            }
            let code = match buf[2] {
                b'A' => KeyCode::Up,
                b'B' => KeyCode::Down,
                b'C' => KeyCode::Right,
                b'D' => KeyCode::Left,
                b'H' => KeyCode::Home,
                b'F' => KeyCode::End,
                b'P' => KeyCode::F(1),
                b'Q' => KeyCode::F(2),
                b'R' => KeyCode::F(3),
                b'S' => KeyCode::F(4),
                b'M' => KeyCode::Enter,
                _ => return Step::Done(None, 3),
            };
            with_len(key(code, Mods::NONE), 3)
        }
        0x1b => with_len(key(KeyCode::Esc, Mods::NONE), 1),
        b']' | b'P' | b'_' | b'^' => parse_string_sequence(buf, force),
        _ => {
            // Alt + a key: ESC then that key's bytes.
            match parse_one(&buf[1..], force) {
                Step::Done(Some(InputEvent::Key(mut k)), used) => {
                    k.mods.alt = true;
                    Step::Done(Some(InputEvent::Key(k)), used + 1)
                }
                Step::Done(other, used) => Step::Done(other, used + 1),
                Step::Incomplete => Step::Incomplete,
            }
        }
    }
}

/// OSC / DCS / APC / PM: replies from the terminal (colour queries and the like); skipped.
fn parse_string_sequence(buf: &[u8], force: bool) -> Step {
    let mut i = 2;
    while i < buf.len() {
        if buf[i] == 0x07 {
            return Step::Done(None, i + 1);
        }
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'\\' {
            return Step::Done(None, i + 2);
        }
        i += 1;
    }
    if force { Step::Done(None, buf.len()) } else { Step::Incomplete }
}

fn parse_csi(buf: &[u8], force: bool) -> Step {
    // ESC [ params intermediates final
    let mut i = 2;
    while i < buf.len() && (0x30..=0x3f).contains(&buf[i]) {
        i += 1;
    }
    while i < buf.len() && (0x20..=0x2f).contains(&buf[i]) {
        i += 1;
    }
    if i >= buf.len() {
        if force {
            // ESC [ alone is Alt+[.
            if buf.len() == 2 {
                return with_len(key(KeyCode::Char('['), Mods::ALT), 2);
            }
            return Step::Done(None, buf.len());
        }
        return Step::Incomplete;
    }
    let final_byte = buf[i];
    if !(0x40..=0x7e).contains(&final_byte) {
        return Step::Done(None, i + 1);
    }
    let len = i + 1;
    let params = std::str::from_utf8(&buf[2..i]).unwrap_or("");
    with_len(csi_event(params, final_byte), len)
}

/// Parse `a;b:c;d` into groups of numbers (sub-parameters split on ':').
fn params_of(s: &str) -> Vec<Vec<u32>> {
    s.split(';').map(|g| g.split(':').map(|n| n.parse::<u32>().unwrap_or(0)).collect()).collect()
}

fn csi_event(params: &str, fin: u8) -> Step {
    // SGR mouse: CSI < b ; x ; y M|m
    if let Some(rest) = params.strip_prefix('<') {
        if fin == b'M' || fin == b'm' {
            let p = params_of(rest);
            let b = p.first().and_then(|g| g.first()).copied().unwrap_or(0);
            let x = p.get(1).and_then(|g| g.first()).copied().unwrap_or(1).saturating_sub(1) as u16;
            let y = p.get(2).and_then(|g| g.first()).copied().unwrap_or(1).saturating_sub(1) as u16;
            let left = b & 3 == 0;
            let kind = if b & 64 != 0 {
                if b & 1 == 0 { MouseKind::ScrollUp } else { MouseKind::ScrollDown }
            } else if b & 32 != 0 {
                if left { MouseKind::Drag } else { MouseKind::Other }
            } else if fin == b'm' {
                MouseKind::Release
            } else if left {
                MouseKind::Press
            } else {
                MouseKind::Other
            };
            return Step::Done(Some(InputEvent::Mouse(Mouse { kind, x, y })), 0);
        }
        return Step::Done(None, 0);
    }
    // Private replies (CSI ? … u from the kitty flags query, CSI ? … c device attributes).
    if params.starts_with('?') || params.starts_with('>') || params.starts_with('=') {
        return Step::Done(None, 0);
    }
    let p = params_of(params);
    let first = p.first().and_then(|g| g.first()).copied().unwrap_or(0);
    let mod_param = p.get(1).and_then(|g| g.first()).copied().unwrap_or(1);
    // kitty: the event type rides on the modifier as a sub-parameter; 3 = release.
    let event_type = p.get(1).and_then(|g| g.get(1)).copied().unwrap_or(1);
    if event_type == 3 {
        return Step::Done(None, 0);
    }
    let mods = Mods::from_param(mod_param.max(1));
    match fin {
        b'A' => key(KeyCode::Up, mods),
        b'B' => key(KeyCode::Down, mods),
        b'C' => key(KeyCode::Right, mods),
        b'D' => key(KeyCode::Left, mods),
        b'H' => key(KeyCode::Home, mods),
        b'F' => key(KeyCode::End, mods),
        b'Z' => key(KeyCode::BackTab, mods),
        b'P' => key(KeyCode::F(1), mods),
        b'Q' => key(KeyCode::F(2), mods),
        b'S' => key(KeyCode::F(4), mods),
        b'I' => Step::Done(Some(InputEvent::FocusGained), 0),
        b'O' => Step::Done(Some(InputEvent::FocusLost), 0),
        b'u' => {
            // kitty keyboard protocol: CSI code[:shifted[:base]] ; mods[:event] [; text] u
            match code_key(first) {
                Some(code) => key(code, mods),
                None => Step::Done(None, 0),
            }
        }
        b'~' => {
            if first == 27 {
                // xterm modifyOtherKeys: CSI 27 ; mods ; code ~ (foot's Shift+Enter is 27;2;13~).
                let code = p.get(2).and_then(|g| g.first()).copied().unwrap_or(0);
                return match code_key(code) {
                    Some(c) => key(c, mods),
                    None => Step::Done(None, 0),
                };
            }
            let code = match first {
                1 | 7 => KeyCode::Home,
                2 => KeyCode::Insert,
                3 => KeyCode::Delete,
                4 | 8 => KeyCode::End,
                5 => KeyCode::PageUp,
                6 => KeyCode::PageDown,
                11..=15 => KeyCode::F((first - 10) as u8),
                17..=21 => KeyCode::F((first - 11) as u8),
                23..=26 => KeyCode::F((first - 12) as u8),
                200 | 201 => return Step::Done(None, 0),
                _ => return Step::Done(None, 0),
            };
            key(code, mods)
        }
        _ => Step::Done(None, 0),
    }
}

/// A key named by its code point (kitty `CSI u`, modifyOtherKeys).
fn code_key(code: u32) -> Option<KeyCode> {
    Some(match code {
        13 | 57414 => KeyCode::Enter,
        9 => KeyCode::Tab,
        27 => KeyCode::Esc,
        127 | 8 => KeyCode::Backspace,
        57399..=57408 => KeyCode::Char(char::from_digit(code - 57399, 10)?),
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        // Lone modifier keys and other functional keys carry no input.
        57344..=63743 => return None,
        c => KeyCode::Char(char::from_u32(c)?),
    })
}

/// Convert a crossterm event (the non-unix input path) into ours.
pub fn from_crossterm(ev: crossterm::event::Event) -> Option<InputEvent> {
    use crossterm::event::{Event, KeyCode as K, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
    match ev {
        Event::Key(k) => {
            if k.kind == KeyEventKind::Release {
                return None;
            }
            let mods = Mods {
                shift: k.modifiers.contains(KeyModifiers::SHIFT),
                alt: k.modifiers.contains(KeyModifiers::ALT),
                ctrl: k.modifiers.contains(KeyModifiers::CONTROL),
                sup: k.modifiers.contains(KeyModifiers::SUPER),
            };
            let code = match k.code {
                K::Char(c) => KeyCode::Char(c),
                K::Enter => KeyCode::Enter,
                K::Tab if k.modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
                K::Tab => KeyCode::Tab,
                K::BackTab => KeyCode::BackTab,
                K::Backspace => KeyCode::Backspace,
                K::Delete => KeyCode::Delete,
                K::Insert => KeyCode::Insert,
                K::Esc => KeyCode::Esc,
                K::Up => KeyCode::Up,
                K::Down => KeyCode::Down,
                K::Left => KeyCode::Left,
                K::Right => KeyCode::Right,
                K::Home => KeyCode::Home,
                K::End => KeyCode::End,
                K::PageUp => KeyCode::PageUp,
                K::PageDown => KeyCode::PageDown,
                K::F(n) => KeyCode::F(n),
                _ => return None,
            };
            let mods = if matches!(code, KeyCode::Char(_)) { Mods { shift: false, ..mods } } else { mods };
            Some(InputEvent::Key(Key::new(code, mods)))
        }
        Event::Paste(s) => Some(InputEvent::Paste(s.replace("\r\n", "\n").replace('\r', "\n"))),
        Event::Mouse(m) => {
            let kind = match m.kind {
                MouseEventKind::ScrollUp => MouseKind::ScrollUp,
                MouseEventKind::ScrollDown => MouseKind::ScrollDown,
                MouseEventKind::Down(MouseButton::Left) => MouseKind::Press,
                MouseEventKind::Drag(MouseButton::Left) => MouseKind::Drag,
                MouseEventKind::Up(_) => MouseKind::Release,
                _ => MouseKind::Other,
            };
            Some(InputEvent::Mouse(Mouse { kind, x: m.column, y: m.row }))
        }
        Event::FocusGained => Some(InputEvent::FocusGained),
        Event::FocusLost => Some(InputEvent::FocusLost),
        Event::Resize(..) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<InputEvent> {
        let mut p = Parser::new();
        let mut out = p.feed(bytes);
        out.extend(p.flush());
        out
    }

    fn k(code: KeyCode, mods: Mods) -> InputEvent {
        InputEvent::Key(Key::new(code, mods))
    }

    #[test]
    fn plain_text_and_controls() {
        assert_eq!(keys(b"a"), vec![k(KeyCode::Char('a'), Mods::NONE)]);
        assert_eq!(keys(b"\r"), vec![k(KeyCode::Enter, Mods::NONE)]);
        assert_eq!(keys(b"\x03"), vec![k(KeyCode::Char('c'), Mods::CTRL)]);
        assert_eq!(keys(b"\x7f"), vec![k(KeyCode::Backspace, Mods::NONE)]);
        assert_eq!(keys(b"\n"), vec![k(KeyCode::Char('j'), Mods::CTRL)]);
        assert_eq!(keys("é".as_bytes()), vec![k(KeyCode::Char('é'), Mods::NONE)]);
    }

    #[test]
    fn foot_shift_enter_modify_other_keys() {
        // foot / xterm modifyOtherKeys: CSI 27 ; 2 ; 13 ~
        assert_eq!(keys(b"\x1b[27;2;13~"), vec![k(KeyCode::Enter, Mods::SHIFT)]);
        // Ctrl+Enter the same way.
        assert_eq!(keys(b"\x1b[27;5;13~"), vec![k(KeyCode::Enter, Mods::CTRL)]);
    }

    #[test]
    fn kitty_protocol_keys() {
        assert_eq!(keys(b"\x1b[13;2u"), vec![k(KeyCode::Enter, Mods::SHIFT)]);
        assert_eq!(keys(b"\x1b[13;5u"), vec![k(KeyCode::Enter, Mods::CTRL)]);
        assert_eq!(keys(b"\x1b[99;5u"), vec![k(KeyCode::Char('c'), Mods::CTRL)]);
        assert_eq!(keys(b"\x1b[27u"), vec![k(KeyCode::Esc, Mods::NONE)]);
        // Key release events are ignored.
        assert_eq!(keys(b"\x1b[97;1:3u"), vec![]);
    }

    #[test]
    fn alt_enter_and_alt_letters() {
        assert_eq!(keys(b"\x1b\r"), vec![k(KeyCode::Enter, Mods::ALT)]);
        assert_eq!(keys(b"\x1bb"), vec![k(KeyCode::Char('b'), Mods::ALT)]);
        assert_eq!(keys(b"\x1b\x7f"), vec![k(KeyCode::Backspace, Mods::ALT)]);
    }

    #[test]
    fn lone_escape_waits_for_the_timeout() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b").is_empty());
        assert!(p.pending());
        assert_eq!(p.flush(), vec![k(KeyCode::Esc, Mods::NONE)]);
        assert!(!p.pending());
    }

    #[test]
    fn sequences_split_across_reads() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b[27;2").is_empty());
        assert_eq!(p.feed(b";13~"), vec![k(KeyCode::Enter, Mods::SHIFT)]);
    }

    #[test]
    fn arrows_and_navigation() {
        assert_eq!(keys(b"\x1b[A"), vec![k(KeyCode::Up, Mods::NONE)]);
        assert_eq!(keys(b"\x1bOB"), vec![k(KeyCode::Down, Mods::NONE)]);
        assert_eq!(keys(b"\x1b[1;5D"), vec![k(KeyCode::Left, Mods::CTRL)]);
        assert_eq!(keys(b"\x1b[1;2A"), vec![k(KeyCode::Up, Mods::SHIFT)]);
        assert_eq!(keys(b"\x1b[5~"), vec![k(KeyCode::PageUp, Mods::NONE)]);
        assert_eq!(keys(b"\x1b[3~"), vec![k(KeyCode::Delete, Mods::NONE)]);
        assert_eq!(keys(b"\x1b[H"), vec![k(KeyCode::Home, Mods::NONE)]);
        assert_eq!(keys(b"\x1b[4~"), vec![k(KeyCode::End, Mods::NONE)]);
        assert_eq!(keys(b"\x1b[Z"), vec![k(KeyCode::BackTab, Mods::NONE)]);
        // Shift+Tab from terminals that report Tab with a modifier.
        assert_eq!(keys(b"\x1b[9;2u"), vec![k(KeyCode::BackTab, Mods::SHIFT)]);
        assert_eq!(keys(b"\x1b[27;2;9~"), vec![k(KeyCode::BackTab, Mods::SHIFT)]);
        assert_eq!(keys(b"\x1b[9;1u"), vec![k(KeyCode::Tab, Mods::NONE)]);
    }

    #[test]
    fn bracketed_paste_is_one_event() {
        let ev = keys(b"\x1b[200~line one\r\nline two\x1b[201~x");
        assert_eq!(
            ev,
            vec![InputEvent::Paste("line one\nline two".into()), k(KeyCode::Char('x'), Mods::NONE)]
        );
    }

    #[test]
    fn paste_end_marker_split() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b[200~abc\x1b[20").is_empty());
        assert_eq!(p.feed(b"1~"), vec![InputEvent::Paste("abc".into())]);
    }

    #[test]
    fn sgr_mouse_drag_selects_with_the_left_button_only() {
        let ev = |s: &str| Parser::new().feed(s.as_bytes());
        let kind = |s: &str| match ev(s).as_slice() {
            [InputEvent::Mouse(m)] => m.kind,
            other => panic!("{other:?}"),
        };
        assert_eq!(kind("\x1b[<0;5;2M"), MouseKind::Press);
        assert_eq!(kind("\x1b[<32;6;2M"), MouseKind::Drag);
        assert_eq!(kind("\x1b[<0;6;2m"), MouseKind::Release);
        assert_eq!(kind("\x1b[<2;6;2M"), MouseKind::Other);
        assert_eq!(kind("\x1b[<34;6;2M"), MouseKind::Other);
    }

    #[test]
    fn sgr_mouse_wheel() {
        assert_eq!(
            keys(b"\x1b[<64;10;5M"),
            vec![InputEvent::Mouse(Mouse { kind: MouseKind::ScrollUp, x: 9, y: 4 })]
        );
        assert_eq!(
            keys(b"\x1b[<65;1;1M"),
            vec![InputEvent::Mouse(Mouse { kind: MouseKind::ScrollDown, x: 0, y: 0 })]
        );
    }

    #[test]
    fn terminal_replies_are_ignored() {
        assert_eq!(keys(b"\x1b[?1u"), vec![]);
        assert_eq!(keys(b"\x1b]11;rgb:0000/0000/0000\x07a"), vec![k(KeyCode::Char('a'), Mods::NONE)]);
    }
}
