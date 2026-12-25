//! Pixels: PNG files, scaling, and the shapes and text the badges use.
//!
//! The shapes are ported from Hex cf8a0e942 `crates/capture/src/render.rs`
//! (MIT; see `LICENSE`).

use std::sync::{Arc, LazyLock};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use anyhow::{Context, Result, bail, ensure};

use crate::capture::analysis::scale::resize;
use crate::capture::model::Frame;

pub type Color = [u8; 4];

/// Larger than any screen, small enough that a hostile PNG cannot exhaust
/// memory.
const MAX_PIXELS: u64 = 64_000_000;

static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    FontRef::try_from_slice(include_bytes!("../../../assets/fonts/Geist-Medium.ttf"))
        .expect("the bundled font parses")
});

/// A frame being drawn on.
#[derive(Clone)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl From<Frame> for Canvas {
    fn from(frame: Frame) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            rgba: Arc::try_unwrap(frame.rgba).unwrap_or_else(|shared| (*shared).clone()),
        }
    }
}

impl Canvas {
    pub fn solid(width: u32, height: u32, color: Color) -> Self {
        Self {
            width,
            height,
            rgba: color.repeat(width as usize * height as usize),
        }
    }

    pub fn into_frame(self, t: u64) -> Frame {
        Frame {
            t,
            width: self.width,
            height: self.height,
            rgba: Arc::new(self.rgba),
        }
    }

    pub fn paste(&mut self, image: &Frame, x: u32, y: u32) {
        let width = image.width.min(self.width.saturating_sub(x)) as usize * 4;
        for row in 0..image.height.min(self.height.saturating_sub(y)) {
            let from = row as usize * image.width as usize * 4;
            let to = ((y + row) as usize * self.width as usize + x as usize) * 4;
            self.rgba[to..to + width].copy_from_slice(&image.rgba[from..from + width]);
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: Color, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let alpha = (f32::from(color[3]) / 255.0 * coverage).clamp(0.0, 1.0);
        let at = (y as usize * self.width as usize + x as usize) * 4;
        for (dst, src) in self.rgba[at..at + 3].iter_mut().zip(color) {
            *dst = (f32::from(src) * alpha + f32::from(*dst) * (1.0 - alpha)).round() as u8;
        }
    }

    pub fn rounded(&mut self, [x, y, w, h]: [f32; 4], radius: f32, color: Color) {
        let radius = radius.clamp(0.0, w.min(h).max(0.0) * 0.5);
        let across =
            (x.floor() as i32 - 1).max(0)..((x + w).ceil() as i32 + 1).clamp(0, self.width as i32);
        let solid = (x + radius).ceil() as i32 + 1..(x + w - radius).floor() as i32 - 1;
        let solid = solid.start.max(across.start)..solid.end.min(across.end);
        for py in (y.floor() as i32 - 1).max(0)..((y + h).ceil() as i32 + 1).min(self.height as i32)
        {
            // Large opaque shapes are nearly all inside; only edges need
            // coverage.
            let inside = color[3] == 255
                && !solid.is_empty()
                && py > y.ceil() as i32
                && py + 1 < (y + h).floor() as i32;
            if inside {
                let row = py as usize * self.width as usize;
                let from = (row + solid.start as usize) * 4;
                let to = (row + solid.end as usize) * 4;
                self.rgba[from..from + 4].copy_from_slice(&color);
                let mut done = from + 4;
                while done < to {
                    let copy = (done - from).min(to - done);
                    self.rgba.copy_within(from..from + copy, done);
                    done += copy;
                }
            }
            for px in across.clone() {
                if inside && solid.contains(&px) {
                    continue;
                }
                let dx = (px as f32 + 0.5 - x - w * 0.5).abs() - w * 0.5 + radius;
                let dy = (py as f32 + 0.5 - y - h * 0.5).abs() - h * 0.5 + radius;
                let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
                self.blend(px, py, color, (0.5 - distance).clamp(0.0, 1.0));
            }
        }
    }

    pub fn circle(&mut self, [x, y]: [f32; 2], radius: f32, color: Color) {
        self.rounded(
            [x - radius, y - radius, radius * 2.0, radius * 2.0],
            radius,
            color,
        );
    }

    /// Draws `text` centred on `center`, by the height of its capitals.
    pub fn text(&mut self, text: &str, center: [f32; 2], size: f32, color: Color) {
        let font = FONT.as_scaled(PxScale::from(size));
        let mut x = center[0] - text_width(text, size) * 0.5;
        let baseline = center[1] + cap_height(size) * 0.5;
        let mut previous = None;
        for ch in text.chars() {
            let id = font.glyph_id(ch);
            if let Some(previous) = previous {
                x += font.kern(previous, id);
            }
            let glyph = id.with_scale_and_position(size, point(x, baseline));
            if let Some(outline) = FONT.outline_glyph(glyph) {
                let min = outline.px_bounds().min;
                outline.draw(|gx, gy, coverage| {
                    self.blend(
                        min.x as i32 + gx as i32,
                        min.y as i32 + gy as i32,
                        color,
                        coverage,
                    );
                });
            }
            x += font.h_advance(id);
            previous = Some(id);
        }
    }
}

pub fn text_width(text: &str, size: f32) -> f32 {
    let font = FONT.as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut previous = None;
    for ch in text.chars() {
        let id = font.glyph_id(ch);
        if let Some(previous) = previous {
            width += font.kern(previous, id);
        }
        width += font.h_advance(id);
        previous = Some(id);
    }
    width
}

fn cap_height(size: f32) -> f32 {
    let glyph = FONT.glyph_id('0').with_scale(size);
    FONT.outline_glyph(glyph)
        .map_or(size * 0.7, |outline| -outline.px_bounds().min.y)
}

pub fn encode_png(frame: &Frame) -> Result<Vec<u8>> {
    ensure!(
        frame.width > 0 && frame.height > 0,
        "an empty image cannot be saved"
    );
    ensure!(
        frame.rgba.len() as u64 == u64::from(frame.width) * u64::from(frame.height) * 4,
        "the image's pixels do not match its size"
    );
    // Screens are opaque, and a quarter less data encodes that much faster.
    let rgb: Vec<u8> = frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let mut bytes = Vec::with_capacity(rgb.len() / 6);
    let mut encoder = png::Encoder::new(&mut bytes, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Balanced);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&rgb)?;
    writer.finish()?;
    Ok(bytes)
}

pub fn decode_png(bytes: &[u8]) -> Result<Frame> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("not a readable PNG")?;
    let (width, height) = reader.info().size();
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "the image is too large"
    );
    let mut data = vec![
        0;
        reader
            .output_buffer_size()
            .context("the image is too large")?
    ];
    let info = reader.next_frame(&mut data)?;
    let data = &data[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|&v| [v, v, v, 255]).collect(),
        png::ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Indexed => bail!("the image's palette was not expanded"),
    };
    Ok(Frame {
        t: 0,
        width,
        height,
        rgba: Arc::new(rgba),
    })
}

/// A frame whose longer edge is at most `max_edge`; never enlarged.
pub fn fitted(frame: &Frame, max_edge: u32) -> Frame {
    let edge = frame.width.max(frame.height);
    if edge <= max_edge {
        return frame.clone();
    }
    let scale = f64::from(max_edge) / f64::from(edge);
    let size = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
    resized(frame, size(frame.width), size(frame.height))
}

/// Scales in halves first. [`resize`] reads four pixels for each it writes,
/// so going from a 4K screen to a tile in one step would skip most of the
/// screen and break up its text; at half size those four are an exact mean.
pub fn resized(frame: &Frame, width: u32, height: u32) -> Frame {
    let mut frame = frame.clone();
    while frame.width >= 2 * width && frame.height >= 2 * height && width > 0 && height > 0 {
        frame = resize(&frame, frame.width / 2, frame.height / 2);
    }
    if (frame.width, frame.height) == (width, height) {
        return frame;
    }
    resize(&frame, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_files_round_trip() {
        let mut canvas = Canvas::solid(37, 21, [0, 0, 0, 255]);
        for (index, pixel) in canvas.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[0] = index as u8;
            pixel[1] = (index / 7) as u8;
        }
        let frame = canvas.into_frame(5);
        let read = decode_png(&encode_png(&frame).unwrap()).unwrap();
        assert_eq!((read.width, read.height), (37, 21));
        assert_eq!(read.rgba, frame.rgba);
        assert!(decode_png(b"nope").is_err());
    }

    #[test]
    fn shrinking_averages_instead_of_skipping_pixels() {
        let mut stripes = Canvas::solid(400, 40, [0, 0, 0, 255]);
        for pixel in stripes.rgba.as_chunks_mut::<8>().0 {
            pixel[..3].fill(255);
        }
        let small = fitted(&stripes.into_frame(0), 50);
        assert_eq!((small.width, small.height), (50, 5));
        for pixel in small.rgba.as_chunks::<4>().0 {
            assert!((120..=135).contains(&pixel[0]), "{pixel:?}");
        }
        assert_eq!(fitted(&small, 1_000).width, 50, "never enlarged");
    }

    #[test]
    fn text_lands_centred_and_inside_its_width() {
        let mut canvas = Canvas::solid(200, 60, [255, 255, 255, 255]);
        canvas.text("12:08", [100.0, 30.0], 32.0, [0, 0, 0, 255]);
        let dark: Vec<(u32, u32)> = (0..60)
            .flat_map(|y| (0..200).map(move |x| (x, y)))
            .filter(|(x, y)| canvas.rgba[((y * 200 + x) * 4) as usize] < 128)
            .collect();
        let range =
            |values: Vec<u32>| (*values.iter().min().unwrap(), *values.iter().max().unwrap());
        let (left, right) = range(dark.iter().map(|p| p.0).collect());
        let (top, bottom) = range(dark.iter().map(|p| p.1).collect());
        assert!((left + right).abs_diff(200) <= 6, "{left}..{right}");
        assert!((top + bottom).abs_diff(60) <= 3, "{top}..{bottom}");
        assert!((right - left) as f32 <= text_width("12:08", 32.0));
    }
}
