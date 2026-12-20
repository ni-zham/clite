//! Seeing and driving the screen of the machine clite-rust runs on (the `computer` tool).
//!
//! A [`Display`] captures the primary screen, reports the cursor and performs one [`Input`] at
//! a time. Coordinates are screen pixels of the primary monitor, origin top left: the space
//! the input backend moves the pointer in ([`Display::screen_size`]).
//!
//! The model never sees the screen at full size: [`screenshot`] shrinks it to fit a limit and
//! [`Scale`] maps the picture's coordinates back to the screen, so the model can click at the
//! pixel it saw.
//!
//! Backends:
//! - [`MockDisplay`]: in memory, records every input. Always built; the tests use it.
//! - the native backend (feature `native`, or one of `x11`, `wayland`, `windows`, `macos`):
//!   capture through `xcap`, input through `enigo`. Never built by default, so the workspace
//!   builds without display libraries and no test can move a real mouse.

pub mod a11y;
pub mod demo;
pub mod keys;
pub mod mock;
#[cfg(feature = "native")]
mod native;
mod picture;

use std::sync::Arc;

use serde::Serialize;

pub use keys::{Key, KeyCombo, NamedKey, parse_combo};
pub use mock::MockDisplay;

/// A point in screen (or picture) pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Point { x, y }
    }
}

/// A width and height in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Size { width, height }
    }
}

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(text: &str) -> Option<Button> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "left" | "l" | "primary" => Some(Button::Left),
            "right" | "r" | "secondary" => Some(Button::Right),
            "middle" | "m" | "wheel" => Some(Button::Middle),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        }
    }
}

/// Which way to scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

impl ScrollDirection {
    pub fn parse(text: &str) -> Option<ScrollDirection> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "down" => Some(ScrollDirection::Down),
            "up" => Some(ScrollDirection::Up),
            "left" => Some(ScrollDirection::Left),
            "right" => Some(ScrollDirection::Right),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            ScrollDirection::Up => "up",
            ScrollDirection::Down => "down",
            ScrollDirection::Left => "left",
            ScrollDirection::Right => "right",
        }
    }
}

/// One input event, in screen pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    MoveTo(Point),
    ButtonDown(Button),
    ButtonUp(Button),
    /// `count` clicks in a row (2 = a double click) where the pointer is.
    Click {
        button: Button,
        count: u32,
    },
    /// Type text as if from the keyboard.
    Text(String),
    /// Press the keys in order, release them in reverse (`ctrl+shift+t`).
    Keys(KeyCombo),
    /// Scroll `amount` notches where the pointer is.
    Scroll {
        direction: ScrollDirection,
        amount: u32,
    },
}

impl Input {
    /// A short description for logs and approval cards (typed text is not repeated).
    pub fn describe(&self) -> String {
        match self {
            Input::MoveTo(p) => format!("move the pointer to ({}, {})", p.x, p.y),
            Input::ButtonDown(b) => format!("press the {} button", b.as_str()),
            Input::ButtonUp(b) => format!("release the {} button", b.as_str()),
            Input::Click { button, count: 1 } => format!("{} click", button.as_str()),
            Input::Click { button, count } => format!("{} click x{count}", button.as_str()),
            Input::Text(text) => format!("type {} characters", text.chars().count()),
            Input::Keys(combo) => format!("press {combo}"),
            Input::Scroll { direction, amount } => format!("scroll {} by {amount}", direction.as_str()),
        }
    }
}

/// The inputs of a left-button drag from `from` to `to`.
pub fn drag_inputs(from: Point, to: Point) -> Vec<Input> {
    let middle = Point::new((from.x + to.x) / 2, (from.y + to.y) / 2);
    vec![
        Input::MoveTo(from),
        Input::ButtonDown(Button::Left),
        Input::MoveTo(middle),
        Input::MoveTo(to),
        Input::ButtonUp(Button::Left),
    ]
}

/// A captured screen: RGBA rows, top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// What has the keyboard focus, as far as the platform tells.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Focus {
    /// The focused window's application name ("" when unknown).
    pub app: String,
    /// The focused window's title ("" when unknown).
    pub title: String,
    /// Whether the focused field is a password field: `Some` only where the platform's
    /// accessibility interface says so (see [`a11y`]), `None` when it cannot tell.
    pub secure: Option<bool>,
}

/// Words in a window's title or application name that mark a password prompt.
const PASSWORD_WINDOW_WORDS: &[&str] = &[
    "password",
    "passphrase",
    "passwort",
    "contraseña",
    "mot de passe",
    "kata sandi",
    "pinentry",
    "polkit",
    "authentication required",
    "authenticate",
    "keyring",
    "askpass",
    "gcr-prompter",
    "credential",
];

impl Focus {
    /// Why typing here would go into a password field, if it would: the platform said so, or
    /// the focused window is a password prompt by its title or application.
    pub fn password_reason(&self) -> Option<String> {
        if self.secure == Some(true) {
            return Some("the focused field is a password field".to_string());
        }
        let app = self.app.to_lowercase();
        let title = self.title.to_lowercase();
        PASSWORD_WINDOW_WORDS.iter().find(|w| app.contains(*w) || title.contains(*w)).map(|word| {
            format!(
                "the focused window looks like a password prompt ({:?} mentions {word:?})",
                if title.contains(word) { &self.title } else { &self.app }
            )
        })
    }
}

/// Why a display call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ComputerError {
    /// No backend here (not compiled in, no display server, no permission).
    #[error("{0}")]
    Unavailable(String),
    #[error("screen capture failed: {0}")]
    Capture(String),
    #[error("input failed: {0}")]
    Input(String),
    /// A coordinate or argument the call cannot use.
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, ComputerError>;

/// A screen that can be seen and driven. Calls block; run them off the async runtime.
pub trait Display: Send + Sync {
    /// The backend's name ("mock", "x11", ...).
    fn name(&self) -> &str;
    /// The primary screen in input coordinates.
    fn screen_size(&self) -> Result<Size>;
    /// The primary screen's pixels (may be larger than [`Display::screen_size`] on HiDPI).
    fn capture(&self) -> Result<Frame>;
    /// Where the pointer is, in screen pixels.
    fn cursor_position(&self) -> Result<Point>;
    /// Perform one input.
    fn input(&self, input: &Input) -> Result<()>;
    /// What has the keyboard focus. Backends that cannot tell return the default.
    fn focus(&self) -> Result<Focus> {
        Ok(Focus::default())
    }
}

/// How the picture the model sees relates to the screen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Scale {
    pub screen: Size,
    pub image: Size,
}

impl Scale {
    /// The largest picture that keeps the screen's shape and fits `max` (never enlarged). A
    /// zero in `max` means no limit on that side.
    pub fn fit(screen: Size, max: Size) -> Scale {
        let mut factor: f64 = 1.0;
        if max.width > 0 && screen.width > max.width {
            factor = factor.min(max.width as f64 / screen.width as f64);
        }
        if max.height > 0 && screen.height > max.height {
            factor = factor.min(max.height as f64 / screen.height as f64);
        }
        let image = Size::new(
            ((screen.width as f64 * factor).round() as u32).max(1),
            ((screen.height as f64 * factor).round() as u32).max(1),
        );
        Scale { screen, image }
    }

    /// Whether the picture is smaller than the screen.
    pub fn scaled(&self) -> bool {
        self.image != self.screen
    }

    /// A picture coordinate on the screen. Refuses a point outside the picture.
    pub fn to_screen(&self, p: Point) -> Result<Point> {
        if p.x < 0 || p.y < 0 || p.x as u32 >= self.image.width || p.y as u32 >= self.image.height {
            return Err(ComputerError::Invalid(format!(
                "({}, {}) is outside the screen, which is {}x{} in screenshot pixels",
                p.x, p.y, self.image.width, self.image.height
            )));
        }
        let map = |v: i32, from: u32, to: u32| -> i32 {
            if from == to {
                return v;
            }
            let mapped = ((v as f64 + 0.5) * to as f64 / from as f64).floor() as i64;
            mapped.clamp(0, to as i64 - 1) as i32
        };
        Ok(Point::new(
            map(p.x, self.image.width, self.screen.width),
            map(p.y, self.image.height, self.screen.height),
        ))
    }

    /// A screen coordinate in the picture (clamped to its edges).
    pub fn to_image(&self, p: Point) -> Point {
        let map = |v: i32, from: u32, to: u32| -> i32 {
            if from == to || from == 0 {
                return v;
            }
            let mapped = (v as f64 * to as f64 / from as f64).floor() as i64;
            mapped.clamp(0, to.saturating_sub(1) as i64) as i32
        };
        Point::new(
            map(p.x, self.screen.width, self.image.width),
            map(p.y, self.screen.height, self.image.height),
        )
    }
}

/// A screenshot ready for the model.
#[derive(Debug, Clone)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub scale: Scale,
}

/// Capture the screen and shrink it to fit `max` (see [`Scale::fit`]).
pub fn screenshot(display: &dyn Display, max: Size) -> Result<Screenshot> {
    let screen = display.screen_size()?;
    let scale = Scale::fit(screen, max);
    let frame = display.capture()?;
    let png = picture::encode_png(frame, scale.image)?;
    Ok(Screenshot { png, scale })
}

/// A frame already captured, as a PNG shrunk to fit `max` (a demonstration keeps the frames it
/// looked at instead of capturing again).
pub fn picture_of(frame: Frame, max: Size) -> Result<Vec<u8>> {
    let scale = Scale::fit(Size::new(frame.width, frame.height), max);
    picture::encode_png(frame, scale.image)
}

/// Whether a native backend was compiled into this build.
pub const fn native_compiled() -> bool {
    cfg!(feature = "native")
}

/// The native backend for this machine.
pub fn native() -> Result<Arc<dyn Display>> {
    #[cfg(feature = "native")]
    {
        Ok(Arc::new(native::NativeDisplay::open()?))
    }
    #[cfg(not(feature = "native"))]
    {
        Err(ComputerError::Unavailable(
            "this build has no screen backend: rebuild clite-rust with the `computer` feature \
             (cargo build --features computer)"
                .to_string(),
        ))
    }
}

#[cfg(test)]
mod tests;
