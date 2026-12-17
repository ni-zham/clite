//! Shrinking a captured frame and encoding it as PNG.

use image::{ImageBuffer, ImageFormat, Rgba, imageops::FilterType};

use crate::{ComputerError, Frame, Result, Size};

/// `frame` resized to `size` (when it differs) as PNG bytes.
pub(crate) fn encode_png(frame: Frame, size: Size) -> Result<Vec<u8>> {
    let Frame { width, height, rgba } = frame;
    let expected = width as usize * height as usize * 4;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(ComputerError::Capture(format!(
            "the frame is {width}x{height} but holds {} bytes",
            rgba.len()
        )));
    }
    let mut buffer: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, rgba)
        .ok_or_else(|| ComputerError::Capture("the frame could not be read".into()))?;
    if (width, height) != (size.width, size.height) {
        buffer = image::imageops::resize(&buffer, size.width, size.height, FilterType::Triangle);
    }
    let mut out = std::io::Cursor::new(Vec::new());
    buffer
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| ComputerError::Capture(format!("PNG encoding failed: {e}")))?;
    Ok(out.into_inner())
}
