//! Pixels: PNG files, crops, scaling, and the shapes and text the badges use.
//!
//! The shapes are ported from Hex cf8a0e942 `crates/capture/src/render.rs`
//! (MIT; see `LICENSE`).

use std::sync::{Arc, LazyLock};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use anyhow::{Context, Result, bail, ensure};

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

    pub fn png(&self) -> Result<Vec<u8>> {
        ensure!(
            self.width > 0 && self.height > 0,
            "an empty image cannot be saved"
        );
        ensure!(
            self.rgba.len() as u64 == u64::from(self.width) * u64::from(self.height) * 4,
            "the image's pixels do not match its size"
        );
        // Screens are opaque, and a quarter less data encodes that much faster.
        let rgb: Vec<u8> = self
            .rgba
            .chunks_exact(4)
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        let mut bytes = Vec::with_capacity(rgb.len() / 6);
        let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgb)?;
        writer.finish()?;
        Ok(bytes)
    }

    pub fn from_png(bytes: &[u8]) -> Result<Self> {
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
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            png::ColorType::Grayscale => data.iter().flat_map(|&v| [v, v, v, 255]).collect(),
            png::ColorType::GrayscaleAlpha => data
                .chunks_exact(2)
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            png::ColorType::Indexed => bail!("the image's palette was not expanded"),
        };
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// The part of the image inside `[x0, y0, x1, y1]`, in fractions.
    pub fn cropped(&self, crop: [f32; 4]) -> Self {
        let [x, y, width, height] = pixel_rect(crop, self.width, self.height);
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in y..y + height {
            let start = (row as usize * self.width as usize + x as usize) * 4;
            rgba.extend_from_slice(&self.rgba[start..start + width as usize * 4]);
        }
        Self {
            width,
            height,
            rgba,
        }
    }

    /// A copy whose longer edge is at most `max_edge`; never enlarged.
    pub fn fitted(&self, max_edge: u32) -> Self {
        let edge = self.width.max(self.height);
        if edge <= max_edge {
            return self.clone();
        }
        let scale = f64::from(max_edge) / f64::from(edge);
        let size = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
        self.resized(size(self.width), size(self.height))
    }

    /// Triangle-filtered, so small text on a 4K screen stays readable on a
    /// sheet instead of breaking up.
    pub fn resized(&self, width: u32, height: u32) -> Self {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return self.clone();
        }
        let columns = taps(self.width, width);
        let rows = taps(self.height, height);
        let stride = width as usize * 4;
        let mut narrowed = vec![0.0_f32; stride * self.height as usize];
        for (source, out) in self
            .rgba
            .chunks_exact(self.width as usize * 4)
            .zip(narrowed.chunks_exact_mut(stride))
        {
            for ((first, weights), pixel) in columns.iter().zip(out.chunks_exact_mut(4)) {
                for (weight, from) in weights.iter().zip(source[first * 4..].chunks_exact(4)) {
                    for (sum, value) in pixel.iter_mut().zip(from) {
                        *sum += weight * f32::from(*value);
                    }
                }
            }
        }
        let mut rgba = vec![0_u8; stride * height as usize];
        let mut line = vec![0.0_f32; stride];
        for ((first, weights), out) in rows.iter().zip(rgba.chunks_exact_mut(stride)) {
            line.fill(0.0);
            for (weight, from) in weights
                .iter()
                .zip(narrowed[first * stride..].chunks_exact(stride))
            {
                for (sum, value) in line.iter_mut().zip(from) {
                    *sum += weight * value;
                }
            }
            for (byte, value) in out.iter_mut().zip(&line) {
                *byte = value.round() as u8;
            }
        }
        Self {
            width,
            height,
            rgba,
        }
    }

    pub fn paste(&mut self, image: &Self, x: u32, y: u32) {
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

/// For each output pixel, the first source pixel it draws from and the weight
/// of each one from there.
fn taps(from: u32, to: u32) -> Vec<(usize, Vec<f32>)> {
    let ratio = from as f32 / to as f32;
    let support = ratio.max(1.0);
    (0..to)
        .map(|i| {
            let center = (i as f32 + 0.5) * ratio;
            let first = (center - support).floor().max(0.0) as usize;
            let last = ((center + support).ceil() as usize).min(from as usize);
            let mut weights: Vec<f32> = (first..last)
                .map(|s| (1.0 - ((s as f32 + 0.5 - center) / support).abs()).max(0.0))
                .collect();
            let sum: f32 = weights.iter().sum();
            weights.iter_mut().for_each(|w| *w /= sum);
            (first, weights)
        })
        .collect()
}

/// `[x, y, width, height]` in pixels of `[x0, y0, x1, y1]` in fractions,
/// rounded outwards, kept inside the image and never empty.
pub fn pixel_rect(crop: [f32; 4], width: u32, height: u32) -> [u32; 4] {
    // Without the tolerance 0.6 of 100 px takes a 61st column.
    const E: f32 = 1e-3;
    let span = |from: f32, to: f32, length: u32| {
        let whole = length as f32;
        let start = (from * whole + E).floor().clamp(0.0, whole - 1.0) as u32;
        let end = ((to * whole - E).ceil().clamp(0.0, whole) as u32).max(start + 1);
        (start, end - start)
    };
    let (x, w) = span(crop[0], crop[2], width);
    let (y, h) = span(crop[1], crop[3], height);
    [x, y, w, h]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: u32, height: u32) -> Canvas {
        let mut canvas = Canvas::solid(width, height, [0, 0, 0, 255]);
        for y in 0..height {
            for x in 0..width {
                let at = ((y * width + x) * 4) as usize;
                canvas.rgba[at] = (x * 255 / width) as u8;
                canvas.rgba[at + 1] = (y * 255 / height) as u8;
            }
        }
        canvas
    }

    #[test]
    fn png_files_round_trip() {
        let canvas = gradient(37, 21);
        let read = Canvas::from_png(&canvas.png().unwrap()).unwrap();
        assert_eq!((read.width, read.height), (37, 21));
        assert_eq!(read.rgba, canvas.rgba);
        assert!(Canvas::from_png(b"nope").is_err());
    }

    #[test]
    fn a_crop_takes_the_pixels_it_names() {
        let canvas = gradient(100, 50);
        let crop = canvas.cropped([0.6, 0.5, 0.8, 1.0]);
        assert_eq!((crop.width, crop.height), (20, 25));
        let at = (25 * 100 + 60) * 4;
        assert_eq!(crop.rgba[..4], canvas.rgba[at..at + 4]);
        for crop in [[1.0, 1.0, 1.0, 1.0], [-2.0, 0.2, 3.0, 0.1], [f32::NAN; 4]] {
            let cut = canvas.cropped(crop);
            assert!(cut.width >= 1 && cut.height >= 1, "{crop:?}");
        }
    }

    #[test]
    fn shrinking_averages_instead_of_skipping_pixels() {
        let mut stripes = Canvas::solid(400, 40, [0, 0, 0, 255]);
        for pixel in stripes.rgba.chunks_exact_mut(8) {
            pixel[..3].fill(255);
        }
        let small = stripes.fitted(50);
        assert_eq!((small.width, small.height), (50, 5));
        for pixel in small.rgba.chunks_exact(4) {
            assert!((120..=135).contains(&pixel[0]), "{pixel:?}");
        }
        assert_eq!(small.fitted(1_000).width, 50, "never enlarged");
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
