//! A display in memory for tests: it records every input and moves an imaginary pointer.

use std::sync::Mutex;

use crate::{ComputerError, Display, Focus, Frame, Input, Point, Result, Size};

/// A fake screen. Inputs are recorded in [`MockDisplay::inputs`]; a `MoveTo` moves the
/// pointer [`Display::cursor_position`] reports. Nothing reaches a real display.
pub struct MockDisplay {
    size: Size,
    /// The captured frame's size (defaults to the screen size; set larger to mimic HiDPI).
    frame: Size,
    cursor: Mutex<Point>,
    inputs: Mutex<Vec<Input>>,
    focus: Mutex<Focus>,
    failing: Mutex<Option<String>>,
    /// A box drawn over the grid in this grey, when set (a "dialog" for the tests).
    overlay: Mutex<Option<u8>>,
}

impl MockDisplay {
    pub fn new(width: u32, height: u32) -> Self {
        MockDisplay {
            size: Size::new(width, height),
            frame: Size::new(width, height),
            cursor: Mutex::new(Point::default()),
            inputs: Mutex::new(Vec::new()),
            focus: Mutex::new(Focus::default()),
            failing: Mutex::new(None),
            overlay: Mutex::new(None),
        }
    }

    /// Capture frames of `width` x `height` pixels while input stays in screen pixels.
    pub fn with_frame(mut self, width: u32, height: u32) -> Self {
        self.frame = Size::new(width, height);
        self
    }

    /// Every input performed so far.
    pub fn inputs(&self) -> Vec<Input> {
        self.inputs.lock().unwrap().clone()
    }

    pub fn set_focus(&self, focus: Focus) {
        *self.focus.lock().unwrap() = focus;
    }

    pub fn set_cursor(&self, point: Point) {
        *self.cursor.lock().unwrap() = point;
    }

    /// Draw a box of `tone` over the middle of the screen (`None`: take it away), so the
    /// screen visibly changes.
    pub fn set_overlay(&self, tone: Option<u8>) {
        *self.overlay.lock().unwrap() = tone;
    }

    /// Make every later input fail with `message` (None: work again).
    pub fn fail_inputs(&self, message: Option<&str>) {
        *self.failing.lock().unwrap() = message.map(String::from);
    }
}

impl Display for MockDisplay {
    fn name(&self) -> &str {
        "mock"
    }

    fn screen_size(&self) -> Result<Size> {
        Ok(self.size)
    }

    fn capture(&self) -> Result<Frame> {
        let Size { width, height } = self.frame;
        let overlay = *self.overlay.lock().unwrap();
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                // A plain two-tone grid, so a resized picture still has edges.
                let in_box = x > width / 4 && x < width * 3 / 4 && y > height / 4 && y < height * 3 / 4;
                let shade = match overlay {
                    Some(tone) if in_box => tone,
                    _ if (x / 16 + y / 16) % 2 == 0 => 0xe8,
                    _ => 0x30,
                };
                rgba.extend_from_slice(&[shade, shade, shade, 0xff]);
            }
        }
        Ok(Frame { width, height, rgba })
    }

    fn cursor_position(&self) -> Result<Point> {
        Ok(*self.cursor.lock().unwrap())
    }

    fn input(&self, input: &Input) -> Result<()> {
        if let Some(message) = self.failing.lock().unwrap().clone() {
            return Err(ComputerError::Input(message));
        }
        if let Input::MoveTo(p) = input {
            *self.cursor.lock().unwrap() = *p;
        }
        self.inputs.lock().unwrap().push(input.clone());
        Ok(())
    }

    fn focus(&self) -> Result<Focus> {
        Ok(self.focus.lock().unwrap().clone())
    }
}
