//! The app icon: a teal "C-" on a warm, light rounded square.
//!
//! `assets/icon.svg` is the source for packaging; this module draws the same shapes so the
//! window gets its icon at any size without a PNG decoder, and a test keeps the committed PNGs
//! (`assets/icon-<size>.png`) equal to what it draws. All coordinates are on a 512 grid.

/// Warm light background, the dashboard's own `--bg`.
pub const BACKGROUND: [u8; 3] = [0xf5, 0xf2, 0xec];
/// A slightly darker warm edge, so the square reads on a light panel too.
pub const EDGE: [u8; 3] = [0xd6, 0xce, 0xbf];
/// The one accent colour, the dashboard's `--accent`.
pub const ACCENT: [u8; 3] = [0x0b, 0x6e, 0x69];

/// The sizes committed as PNG files next to the SVG.
pub const PNG_SIZES: [u32; 6] = [16, 32, 64, 128, 256, 512];

const GRID: f64 = 512.0;
/// Outer rounded square and the inner edge of its border.
const OUTER: (f64, f64, f64) = (24.0, 488.0, 104.0);
const INNER: (f64, f64, f64) = (36.0, 476.0, 92.0);
/// The "C": a ring open to the right by 90 degrees.
const RING_CENTER: (f64, f64) = (209.0, 256.0);
const RING_OUTER: f64 = 134.0;
const RING_INNER: f64 = 82.0;
/// The "-": as thick as the ring.
const DASH: (f64, f64, f64, f64) = (357.0, 230.0, 437.0, 282.0);

/// Samples per pixel side; 4 x 4 is plenty for flat shapes.
const SUPERSAMPLE: u32 = 4;

fn inside_rounded_square(x: f64, y: f64, (lo, hi, r): (f64, f64, f64)) -> bool {
    if x < lo || x > hi || y < lo || y > hi {
        return false;
    }
    let cx = x.clamp(lo + r, hi - r);
    let cy = y.clamp(lo + r, hi - r);
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

fn inside_mark(x: f64, y: f64) -> bool {
    let (dx, dy) = (x - RING_CENTER.0, y - RING_CENTER.1);
    let d2 = dx * dx + dy * dy;
    let on_ring = (RING_INNER * RING_INNER..=RING_OUTER * RING_OUTER).contains(&d2) && dx <= dy.abs();
    let on_dash = (DASH.0..=DASH.2).contains(&x) && (DASH.1..=DASH.3).contains(&y);
    on_ring || on_dash
}

/// The colour at a point of the 512 grid, or None outside the icon.
fn colour_at(x: f64, y: f64) -> Option<[u8; 3]> {
    if !inside_rounded_square(x, y, OUTER) {
        None
    } else if inside_mark(x, y) {
        Some(ACCENT)
    } else if inside_rounded_square(x, y, INNER) {
        Some(BACKGROUND)
    } else {
        Some(EDGE)
    }
}

/// The icon as straight (not premultiplied) RGBA rows, `size * size * 4` bytes.
pub fn rgba(size: u32) -> Vec<u8> {
    let size = size.max(1);
    let samples = f64::from(SUPERSAMPLE * SUPERSAMPLE);
    let step = GRID / f64::from(size * SUPERSAMPLE);
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut covered) = (0.0, 0.0, 0.0, 0.0);
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let x = (f64::from(px * SUPERSAMPLE + sx) + 0.5) * step;
                    let y = (f64::from(py * SUPERSAMPLE + sy) + 0.5) * step;
                    if let Some(c) = colour_at(x, y) {
                        r += f64::from(c[0]);
                        g += f64::from(c[1]);
                        b += f64::from(c[2]);
                        covered += 1.0;
                    }
                }
            }
            if covered == 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let channel = |sum: f64| (sum / covered).round() as u8;
                out.extend_from_slice(&[
                    channel(r),
                    channel(g),
                    channel(b),
                    (covered / samples * 255.0).round() as u8,
                ]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn pixel(img: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    #[test]
    fn corners_are_clear_and_the_mark_is_teal() {
        let img = rgba(512);
        assert_eq!(img.len(), 512 * 512 * 4);
        assert_eq!(pixel(&img, 512, 0, 0)[3], 0, "outside the rounded square is transparent");
        assert_eq!(pixel(&img, 512, 30, 30)[3], 0, "the corner is rounded off");
        // The left of the ring, the dash, the background in the C's mouth, the border.
        assert_eq!(pixel(&img, 512, 100, 256), [ACCENT[0], ACCENT[1], ACCENT[2], 255]);
        assert_eq!(pixel(&img, 512, 400, 256), [ACCENT[0], ACCENT[1], ACCENT[2], 255]);
        assert_eq!(pixel(&img, 512, 320, 200), [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255]);
        assert_eq!(pixel(&img, 512, 256, 28), [EDGE[0], EDGE[1], EDGE[2], 255]);
    }

    #[test]
    fn only_palette_colours_are_used() {
        // No gradient: every opaque pixel away from an edge is one of the three colours.
        let img = rgba(64);
        let palette = [BACKGROUND, EDGE, ACCENT];
        let solid = img.chunks(4).filter(|p| p[3] == 255).filter(|p| palette.contains(&[p[0], p[1], p[2]]));
        assert!(solid.count() > 64 * 64 / 2);
    }

    fn assets() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets")
    }

    /// The committed PNGs are what `rgba` draws. Run with `CLITE_WRITE_ICONS=1` to write them
    /// again after changing the shapes (and change `assets/icon.svg` to match).
    #[test]
    fn committed_pngs_match_the_drawing() {
        let write = std::env::var_os("CLITE_WRITE_ICONS").is_some();
        for size in PNG_SIZES {
            let path = assets().join(format!("icon-{size}.png"));
            let drawn = rgba(size);
            if write {
                let file = std::fs::File::create(&path).unwrap();
                let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), size, size);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_compression(png::Compression::High);
                encoder.write_header().unwrap().write_image_data(&drawn).unwrap();
                continue;
            }
            let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
            let mut reader = decoder.read_info().unwrap();
            let mut buf = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut buf).unwrap();
            assert_eq!((info.width, info.height), (size, size), "{}", path.display());
            assert!(buf[..info.buffer_size()] == drawn[..], "{} differs from icon::rgba", path.display());
        }
    }

    #[test]
    fn the_svg_source_uses_the_same_shapes() {
        let svg = std::fs::read_to_string(assets().join("icon.svg")).unwrap();
        for needle in ["#f5f2ec", "#d6cebf", "#0b6e69", "rx=\"98\"", "x=\"357\"", "A 134 134", "A 82 82"] {
            assert!(svg.contains(needle), "icon.svg lacks {needle}");
        }
        for banned in ["Gradient", "filter", "<image"] {
            assert!(!svg.contains(banned), "icon.svg should stay flat: {banned}");
        }
    }
}
