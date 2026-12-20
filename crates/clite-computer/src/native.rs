//! The real backend: `xcap` captures the primary monitor, `enigo` moves the pointer and types.
//!
//! On Linux, X11 input goes through x11rb (feature `x11`) and Wayland input through the
//! virtual pointer and keyboard protocols (feature `wayland`, wlroots compositors); capture on
//! Wayland goes through the desktop portal and may show the user a permission dialog.
//!
//! The focused field's kind comes from the platform's accessibility interface
//! ([`crate::a11y`]: AT-SPI, UI Automation, AX). Where that cannot tell, [`Focus::secure`] is
//! `None` and password prompts are still recognised by their window (see
//! [`Focus::password_reason`]).

use std::thread::sleep;
use std::time::Duration;

use enigo::{Axis, Coordinate, Direction, Enigo, Keyboard, Mouse, Settings};
use xcap::{Monitor, Window};

use crate::{
    Button, ComputerError, Display, Focus, Frame, Input, Key, NamedKey, Point, Result, ScrollDirection, Size,
};

/// Time between the clicks of a double click and between pressed keys.
const STEP: Duration = Duration::from_millis(40);

pub(crate) struct NativeDisplay {
    name: &'static str,
}

fn unavailable(what: &str, e: impl std::fmt::Display) -> ComputerError {
    ComputerError::Unavailable(format!("{what}: {e}"))
}

/// Run `f` up to three times: an X server may drop a brand-new connection while it is still
/// closing the last one (seen with Xvfb), and xcap opens one per call.
fn retry<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = f();
    for _ in 0..2 {
        if last.is_ok() {
            break;
        }
        sleep(Duration::from_millis(50));
        last = f();
    }
    last
}

fn primary() -> Result<Monitor> {
    retry(primary_once)
}

fn primary_once() -> Result<Monitor> {
    let monitors = Monitor::all().map_err(|e| unavailable("no screen to capture", e))?;
    let primary = monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
    monitors.into_iter().nth(primary).ok_or_else(|| ComputerError::Unavailable("no screen found".into()))
}

fn origin(monitor: &Monitor) -> Point {
    Point::new(monitor.x().unwrap_or(0), monitor.y().unwrap_or(0))
}

fn enigo() -> Result<Enigo> {
    Enigo::new(&Settings::default()).map_err(|e| unavailable("cannot send input", e))
}

fn input_error(e: impl std::fmt::Display) -> ComputerError {
    ComputerError::Input(e.to_string())
}

fn button(b: Button) -> enigo::Button {
    match b {
        Button::Left => enigo::Button::Left,
        Button::Right => enigo::Button::Right,
        Button::Middle => enigo::Button::Middle,
    }
}

fn key(k: Key) -> Result<enigo::Key> {
    use enigo::Key as E;
    Ok(match k {
        Key::Char(c) => E::Unicode(c),
        Key::Named(n) => match n {
            NamedKey::Control => E::Control,
            NamedKey::Shift => E::Shift,
            NamedKey::Alt => E::Alt,
            NamedKey::Meta => E::Meta,
            NamedKey::Enter => E::Return,
            NamedKey::Tab => E::Tab,
            NamedKey::Escape => E::Escape,
            NamedKey::Backspace => E::Backspace,
            NamedKey::Delete => E::Delete,
            #[cfg(not(target_os = "macos"))]
            NamedKey::Insert => E::Insert,
            #[cfg(target_os = "macos")]
            NamedKey::Insert => return Err(ComputerError::Invalid("macOS has no Insert key".into())),
            NamedKey::Home => E::Home,
            NamedKey::End => E::End,
            NamedKey::PageUp => E::PageUp,
            NamedKey::PageDown => E::PageDown,
            NamedKey::Up => E::UpArrow,
            NamedKey::Down => E::DownArrow,
            NamedKey::Left => E::LeftArrow,
            NamedKey::Right => E::RightArrow,
            NamedKey::Space => E::Space,
            NamedKey::CapsLock => E::CapsLock,
            NamedKey::F(n) => match n {
                1 => E::F1,
                2 => E::F2,
                3 => E::F3,
                4 => E::F4,
                5 => E::F5,
                6 => E::F6,
                7 => E::F7,
                8 => E::F8,
                9 => E::F9,
                10 => E::F10,
                11 => E::F11,
                12 => E::F12,
                other => return Err(ComputerError::Invalid(format!("no key F{other}"))),
            },
        },
    })
}

impl NativeDisplay {
    pub(crate) fn open() -> Result<Self> {
        let name = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
            "wayland"
        } else {
            "x11"
        };
        let unset = |name: &str| std::env::var_os(name).is_none_or(|v| v.is_empty());
        if cfg!(all(unix, not(target_os = "macos"))) && unset("DISPLAY") && unset("WAYLAND_DISPLAY") {
            return Err(ComputerError::Unavailable(
                "no graphical session: neither DISPLAY nor WAYLAND_DISPLAY is set".into(),
            ));
        }
        Ok(NativeDisplay { name })
    }
}

impl Display for NativeDisplay {
    fn name(&self) -> &str {
        self.name
    }

    fn screen_size(&self) -> Result<Size> {
        let monitor = primary()?;
        let width = monitor.width().map_err(|e| unavailable("cannot read the screen size", e))?;
        let height = monitor.height().map_err(|e| unavailable("cannot read the screen size", e))?;
        Ok(Size::new(width, height))
    }

    fn capture(&self) -> Result<Frame> {
        let monitor = primary()?;
        let image = retry(|| monitor.capture_image().map_err(|e| ComputerError::Capture(e.to_string())))?;
        let (width, height) = image.dimensions();
        Ok(Frame { width, height, rgba: image.into_raw() })
    }

    fn cursor_position(&self) -> Result<Point> {
        let (x, y) = enigo()?.location().map_err(input_error)?;
        let o = origin(&primary()?);
        Ok(Point::new(x - o.x, y - o.y))
    }

    fn input(&self, input: &Input) -> Result<()> {
        let mut e = enigo()?;
        match input {
            Input::MoveTo(p) => {
                let o = origin(&primary()?);
                e.move_mouse(p.x + o.x, p.y + o.y, Coordinate::Abs).map_err(input_error)?;
            }
            Input::ButtonDown(b) => e.button(button(*b), Direction::Press).map_err(input_error)?,
            Input::ButtonUp(b) => e.button(button(*b), Direction::Release).map_err(input_error)?,
            Input::Click { button: b, count } => {
                for i in 0..*count {
                    if i > 0 {
                        sleep(STEP);
                    }
                    e.button(button(*b), Direction::Click).map_err(input_error)?;
                }
            }
            Input::Text(text) => e.text(text).map_err(input_error)?,
            Input::Keys(combo) => {
                let keys = combo.0.iter().map(|k| key(*k)).collect::<Result<Vec<_>>>()?;
                let mut pressed = Vec::new();
                let mut outcome = Ok(());
                for k in &keys {
                    if let Err(err) = e.key(*k, Direction::Press) {
                        outcome = Err(input_error(err));
                        break;
                    }
                    pressed.push(*k);
                    sleep(STEP);
                }
                // Release what was pressed even after a failure, or a modifier stays down.
                for k in pressed.iter().rev() {
                    let _ = e.key(*k, Direction::Release);
                }
                outcome?;
            }
            Input::Scroll { direction, amount } => {
                let amount = (*amount).min(i32::MAX as u32) as i32;
                let (length, axis) = match direction {
                    ScrollDirection::Up => (-amount, Axis::Vertical),
                    ScrollDirection::Down => (amount, Axis::Vertical),
                    ScrollDirection::Left => (-amount, Axis::Horizontal),
                    ScrollDirection::Right => (amount, Axis::Horizontal),
                };
                e.scroll(length, axis).map_err(input_error)?;
            }
        }
        Ok(())
    }

    fn focus(&self) -> Result<Focus> {
        let secure = crate::a11y::focused_password_field();
        let Ok(windows) = Window::all() else { return Ok(Focus { secure, ..Focus::default() }) };
        let focused = windows.into_iter().find(|w| w.is_focused().unwrap_or(false));
        Ok(focused
            .map(|w| {
                let mut title = w.title().unwrap_or_default();
                #[cfg(target_os = "linux")]
                if title.is_empty()
                    && let Ok(id) = w.id()
                {
                    title = x11_wm_name(id).unwrap_or_default();
                }
                Focus { app: w.app_name().unwrap_or_default(), title, secure }
            })
            .unwrap_or(Focus { secure, ..Focus::default() }))
    }
}

/// The title an X11 window set only the old way (`WM_NAME`; xcap reads `_NET_WM_NAME`, which
/// xterm, xmessage, many Java and Wine programs leave out). `None` off X11 or when unset.
#[cfg(target_os = "linux")]
fn x11_wm_name(window: u32) -> Option<String> {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
    std::env::var_os("DISPLAY")?;
    let (conn, _) = x11rb::connect(None).ok()?;
    let reply =
        conn.get_property(false, window, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024).ok()?.reply().ok()?;
    // STRING is Latin-1; anything else is read as UTF-8.
    let text = match String::from_utf8(reply.value.clone()) {
        Ok(text) => text,
        Err(_) => reply.value.iter().map(|b| char::from(*b)).collect(),
    };
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}
