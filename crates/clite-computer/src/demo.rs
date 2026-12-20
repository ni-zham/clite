//! Watching the user do something once, so it can become a skill.
//!
//! No platform lets a program read another program's clicks and keystrokes without hooks that
//! amount to a keylogger, and clite-rust does not install one. What it can see is what anyone
//! looking over the user's shoulder sees: which window is in front, where the pointer is, and
//! the screen. A [`Recorder`] is fed a [`Sample`] of those every second or so and decides which
//! moments are worth keeping:
//!
//! * the start;
//! * another window comes to the front, or the window's title changes (a new page, a new
//!   document): [`Why::Window`];
//! * the screen changed and has settled since (a dialog opened, a form was submitted):
//!   [`Why::Screen`], kept once it stopped changing, so the picture shows the result;
//! * the pointer moved somewhere new and rested there (likely a click that changed little):
//!   [`Why::Pointer`].
//!
//! While a password field or a password prompt has the focus ([`crate::Focus::password_reason`])
//! nothing is captured at all: the moment is kept as [`Why::Password`] without a picture, and
//! the screen is not looked at again until the focus leaves it.
//!
//! The kept moments, with their pictures, are what the model reads to write the skill
//! (`computer` tool, actions `watch_start` and `watch_stop`).

use serde::Serialize;

use crate::{Display, Focus, Frame, Point};

/// The screen is compared at this size, in grey: enough to see a dialog open, too small to
/// care about a blinking cursor.
pub const SIGNATURE_WIDTH: u32 = 32;
pub const SIGNATURE_HEIGHT: u32 = 18;

/// A small grey copy of the screen.
pub type Signature = Vec<u8>;

/// The screen shrunk to [`SIGNATURE_WIDTH`] x [`SIGNATURE_HEIGHT`] grey cells (block averages).
pub fn signature(frame: &Frame) -> Signature {
    let (w, h) = (frame.width.max(1) as usize, frame.height.max(1) as usize);
    let (sw, sh) = (SIGNATURE_WIDTH as usize, SIGNATURE_HEIGHT as usize);
    let mut sums = vec![0u64; sw * sh];
    let mut counts = vec![0u64; sw * sh];
    // Every 4th pixel each way is plenty for an average and keeps a 4K screen cheap.
    for y in (0..h).step_by(4) {
        let cy = y * sh / h;
        for x in (0..w).step_by(4) {
            let i = (y * w + x) * 4;
            let Some(px) = frame.rgba.get(i..i + 3) else { continue };
            let grey = (u64::from(px[0]) * 299 + u64::from(px[1]) * 587 + u64::from(px[2]) * 114) / 1000;
            let cell = cy * sw + x * sw / w;
            sums[cell] += grey;
            counts[cell] += 1;
        }
    }
    sums.iter().zip(&counts).map(|(s, c)| if *c == 0 { 0 } else { (s / c) as u8 }).collect()
}

/// How different two signatures are, 0 (same) to 1 (black and white swapped).
pub fn difference(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let total: u64 = a.iter().zip(b).map(|(x, y)| u64::from(x.abs_diff(*y))).sum();
    total as f64 / (a.len() as f64 * 255.0)
}

/// What one look saw.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Seconds since the recording started.
    pub at: f64,
    pub focus: Focus,
    pub cursor: Point,
    /// `None` when the screen was not looked at (a password field had the focus).
    pub signature: Option<Signature>,
}

impl Sample {
    /// Look once: the focus first, and the screen only when no password field has it.
    /// Answers the frame too, so the caller can keep a picture of it.
    pub fn take(display: &dyn Display, at: f64) -> crate::Result<(Sample, Option<Frame>)> {
        let focus = display.focus().unwrap_or_default();
        let cursor = display.cursor_position().unwrap_or_default();
        if focus.password_reason().is_some() {
            return Ok((Sample { at, focus, cursor, signature: None }, None));
        }
        let frame = display.capture()?;
        Ok((Sample { at, focus, cursor, signature: Some(signature(&frame)) }, Some(frame)))
    }

    fn private(&self) -> bool {
        self.focus.password_reason().is_some()
    }
}

/// Why a moment was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    Start,
    Window,
    Screen,
    Pointer,
    Password,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Start => "start",
            Why::Window => "window",
            Why::Screen => "screen",
            Why::Pointer => "pointer",
            Why::Password => "password",
        }
    }
}

/// One kept moment of a demonstration.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Moment {
    pub at: f64,
    pub why: Why,
    pub app: String,
    pub title: String,
    pub cursor: Point,
    /// How much of the screen changed since the last kept moment (0..1).
    pub changed: f64,
    /// Whether a picture of the screen goes with it (never for [`Why::Password`]).
    pub picture: bool,
}

/// When a moment is worth keeping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    /// Screen difference (0..1) from the last kept moment that counts as a change.
    pub screen_change: f64,
    /// Difference between two looks below which the screen counts as settled.
    pub settled: f64,
    /// Pixels the pointer must move from where it last rested to count as somewhere new.
    pub pointer_move: i32,
    /// Seconds the pointer must rest.
    pub pointer_rest: f64,
    /// Seconds between two kept moments at least (a window change is always kept).
    pub min_gap: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds { screen_change: 0.03, settled: 0.01, pointer_move: 40, pointer_rest: 1.5, min_gap: 0.8 }
    }
}

/// Decides which samples are moments (see the module docs).
#[derive(Debug, Clone)]
pub struct Recorder {
    pub thresholds: Thresholds,
    /// The focus and screen at the last kept moment.
    kept_focus: Option<Focus>,
    kept_signature: Option<Signature>,
    kept_at: f64,
    /// The previous look's screen, to tell whether it settled.
    previous: Option<Signature>,
    /// Where the pointer last rested (a kept moment's cursor), and since when it is still.
    rest_point: Point,
    still: Option<(Point, f64)>,
    private: bool,
}

impl Default for Recorder {
    fn default() -> Self {
        Recorder::new(Thresholds::default())
    }
}

impl Recorder {
    pub fn new(thresholds: Thresholds) -> Self {
        Recorder {
            thresholds,
            kept_focus: None,
            kept_signature: None,
            kept_at: f64::NEG_INFINITY,
            previous: None,
            rest_point: Point::default(),
            still: None,
            private: false,
        }
    }

    fn keep(&mut self, sample: &Sample, why: Why, changed: f64) -> Moment {
        self.kept_focus = Some(sample.focus.clone());
        if let Some(signature) = &sample.signature {
            self.kept_signature = Some(signature.clone());
        }
        self.kept_at = sample.at;
        self.rest_point = sample.cursor;
        Moment {
            at: sample.at,
            why,
            app: sample.focus.app.clone(),
            title: sample.focus.title.clone(),
            cursor: sample.cursor,
            changed: (changed * 1000.0).round() / 1000.0,
            picture: why != Why::Password && sample.signature.is_some(),
        }
    }

    /// Look at one sample; the moment to keep, if it is one.
    pub fn feed(&mut self, sample: &Sample) -> Option<Moment> {
        let t = self.thresholds;
        // Where the pointer has been still since.
        self.still = match self.still {
            Some((at, since))
                if (at.x - sample.cursor.x).abs() <= 3 && (at.y - sample.cursor.y).abs() <= 3 =>
            {
                Some((at, since))
            }
            _ => Some((sample.cursor, sample.at)),
        };
        let previous = std::mem::replace(&mut self.previous, sample.signature.clone());
        if sample.private() {
            if self.private {
                return None;
            }
            self.private = true;
            return Some(self.keep(sample, Why::Password, 0.0));
        }
        let leaving_private = std::mem::take(&mut self.private);
        let Some(kept_focus) = self.kept_focus.clone() else {
            return Some(self.keep(sample, Why::Start, 0.0));
        };
        let changed = match (&self.kept_signature, &sample.signature) {
            (Some(kept), Some(now)) => difference(kept, now),
            _ => 0.0,
        };
        if leaving_private || kept_focus.app != sample.focus.app || kept_focus.title != sample.focus.title {
            return Some(self.keep(sample, Why::Window, changed));
        }
        if sample.at - self.kept_at < t.min_gap {
            return None;
        }
        let settled = match (&previous, &sample.signature) {
            (Some(before), Some(now)) => difference(before, now) <= t.settled,
            _ => false,
        };
        if changed >= t.screen_change && settled {
            return Some(self.keep(sample, Why::Screen, changed));
        }
        let moved =
            (sample.cursor.x - self.rest_point.x).abs().max((sample.cursor.y - self.rest_point.y).abs());
        let rested = self.still.is_some_and(|(_, since)| sample.at - since >= t.pointer_rest);
        if moved >= t.pointer_move && rested {
            return Some(self.keep(sample, Why::Pointer, changed));
        }
        None
    }
}

/// Draw a ring where the pointer is, so a picture shows what the user pointed at: magenta on
/// a black edge, seen on light and dark screens. `cursor` is in screen pixels (`screen`); the
/// frame may be larger (HiDPI), so the point is scaled to it.
pub fn mark_pointer(frame: &mut Frame, cursor: Point, screen: crate::Size) {
    let (w, h) = (frame.width as i64, frame.height as i64);
    if w == 0 || h == 0 || screen.width == 0 || screen.height == 0 {
        return;
    }
    let cx = i64::from(cursor.x) * w / i64::from(screen.width);
    let cy = i64::from(cursor.y) * h / i64::from(screen.height);
    // About 1.5% of the frame's width, at least 10 pixels.
    let radius = (w * 15 / 1000).max(10);
    let mut paint = |x: i64, y: i64, rgb: [u8; 3]| {
        if (0..w).contains(&x) && (0..h).contains(&y) {
            let i = ((y * w + x) * 4) as usize;
            if let Some(px) = frame.rgba.get_mut(i..i + 3) {
                px.copy_from_slice(&rgb);
            }
        }
    };
    for dy in -(radius + 3)..=(radius + 3) {
        for dx in -(radius + 3)..=(radius + 3) {
            let d = ((dx * dx + dy * dy) as f64).sqrt();
            let off = (d - radius as f64).abs();
            if off <= 1.5 {
                paint(cx + dx, cy + dy, [0xff, 0x00, 0xcc]);
            } else if off <= 3.0 {
                paint(cx + dx, cy + dy, [0, 0, 0]);
            }
        }
    }
}

/// One moment as a line the model reads: `12.5s  window  Firefox — Shopee Seller Centre`.
pub fn moment_line(moment: &Moment) -> String {
    let place = match (moment.app.is_empty(), moment.title.is_empty()) {
        (true, true) => "(window unknown)".to_string(),
        (false, true) => moment.app.clone(),
        (true, false) => moment.title.clone(),
        (false, false) => format!("{} — {}", moment.app, moment.title),
    };
    let what = match moment.why {
        Why::Start => "started in",
        Why::Window => "switched to",
        Why::Screen => "screen changed in",
        Why::Pointer => "pointer rested in",
        Why::Password => return format!("{:>6.1}s  password field in {place} (not recorded)", moment.at),
    };
    format!("{:>6.1}s  {what} {place}", moment.at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(tone: u8, box_tone: Option<u8>) -> Frame {
        let (width, height) = (320u32, 180u32);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                // A "dialog" in the middle when box_tone is given.
                let shade = match box_tone {
                    Some(b) if (100..220).contains(&x) && (50..130).contains(&y) => b,
                    _ => tone,
                };
                rgba.extend_from_slice(&[shade, shade, shade, 255]);
            }
        }
        Frame { width, height, rgba }
    }

    fn focus(app: &str, title: &str) -> Focus {
        Focus { app: app.into(), title: title.into(), secure: Some(false) }
    }

    fn sample(at: f64, f: &Focus, cursor: (i32, i32), screen: &Frame) -> Sample {
        Sample {
            at,
            focus: f.clone(),
            cursor: Point::new(cursor.0, cursor.1),
            signature: Some(signature(screen)),
        }
    }

    #[test]
    fn signatures_see_a_dialog_but_not_noise() {
        let plain = signature(&frame(200, None));
        assert_eq!(plain.len(), (SIGNATURE_WIDTH * SIGNATURE_HEIGHT) as usize);
        assert_eq!(difference(&plain, &plain), 0.0);
        let dialog = signature(&frame(200, Some(40)));
        assert!(difference(&plain, &dialog) > 0.1);
        assert_eq!(difference(&plain, &[]), 1.0);
    }

    #[test]
    fn a_demonstration_keeps_the_start_windows_settled_changes_and_rests() {
        let mut r = Recorder::default();
        let browser = focus("firefox", "Shopee Seller Centre");
        let plain = frame(200, None);
        let dialog = frame(200, Some(40));
        let mut kept = Vec::new();
        let mut feed = |s: Sample| kept.extend(r.feed(&s));
        feed(sample(0.0, &browser, (10, 10), &plain));
        feed(sample(1.0, &browser, (10, 10), &plain)); // nothing new
        feed(sample(2.0, &browser, (12, 10), &dialog)); // changed, not settled yet
        feed(sample(3.0, &browser, (12, 10), &dialog)); // settled: kept
        feed(sample(4.0, &browser, (400, 300), &dialog)); // pointer moved...
        feed(sample(5.0, &browser, (400, 300), &dialog));
        feed(sample(6.0, &browser, (401, 300), &dialog)); // ...and rested 2s: kept
        feed(sample(6.5, &focus("libreoffice", "stok.ods"), (401, 300), &dialog)); // new window: kept at once
        let whys: Vec<Why> = kept.iter().map(|m| m.why).collect();
        assert_eq!(whys, [Why::Start, Why::Screen, Why::Pointer, Why::Window]);
        assert_eq!(kept[1].at, 3.0);
        assert!(kept[1].changed > 0.1 && kept[1].picture);
        assert!(moment_line(&kept[3]).contains("switched to libreoffice — stok.ods"));
    }

    #[test]
    fn nothing_is_looked_at_while_a_password_field_has_the_focus() {
        struct Screen(std::sync::Mutex<Focus>);
        impl Display for Screen {
            fn name(&self) -> &str {
                "test"
            }
            fn screen_size(&self) -> crate::Result<crate::Size> {
                Ok(crate::Size::new(320, 180))
            }
            fn capture(&self) -> crate::Result<Frame> {
                panic!("the screen must not be captured while a password field has the focus")
            }
            fn cursor_position(&self) -> crate::Result<Point> {
                Ok(Point::default())
            }
            fn input(&self, _: &crate::Input) -> crate::Result<()> {
                Ok(())
            }
            fn focus(&self) -> crate::Result<Focus> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let login = Focus { app: "firefox".into(), title: "Login".into(), secure: Some(true) };
        let screen = Screen(std::sync::Mutex::new(login.clone()));
        let (taken, frame) = Sample::take(&screen, 1.0).unwrap();
        assert!(taken.signature.is_none() && frame.is_none());

        let mut r = Recorder::default();
        let page = focus("firefox", "Login");
        let plain = frame_or(200);
        assert_eq!(r.feed(&sample(0.0, &page, (0, 0), &plain)).unwrap().why, Why::Start);
        let typing = Sample { at: 1.0, focus: login.clone(), cursor: Point::default(), signature: None };
        let moment = r.feed(&typing).unwrap();
        assert_eq!(moment.why, Why::Password);
        assert!(!moment.picture);
        assert!(r.feed(&Sample { at: 2.0, ..typing }).is_none(), "one moment for the whole password");
        let after = r.feed(&sample(3.0, &page, (0, 0), &plain)).unwrap();
        assert_eq!(after.why, Why::Window, "leaving the field is a moment of its own");
    }

    #[test]
    fn the_pointer_is_ringed_where_it_was_even_on_a_hidpi_frame() {
        let mut picture = frame(200, None); // 320x180
        let before = picture.clone();
        // The screen is half the frame's size: (80, 45) on screen is (160, 90) in the frame.
        mark_pointer(&mut picture, Point::new(80, 45), crate::Size::new(160, 90));
        let px = |f: &Frame, x: usize, y: usize| f.rgba[(y * 320 + x) * 4..(y * 320 + x) * 4 + 3].to_vec();
        assert_eq!(px(&picture, 170, 90), [0xff, 0x00, 0xcc], "on the ring");
        assert_eq!(px(&picture, 160, 90), px(&before, 160, 90), "the middle stays visible");
        assert_eq!(px(&picture, 10, 10), px(&before, 10, 10), "far away nothing changes");
        // A pointer off the frame draws nothing outside it and does not panic.
        mark_pointer(&mut picture, Point::new(-50, 5000), crate::Size::new(160, 90));
    }

    fn frame_or(tone: u8) -> Frame {
        frame(tone, None)
    }
}
