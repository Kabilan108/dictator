// Comparison grids ported from Hex `crates/capture/src/{keyframes,autocrop}.rs`,
// revision cf8a0e942 (MIT; see `LICENSE`).
//! The low-resolution frames analysis looks at, reduced to what it compares.

use crate::capture::model::{Frame, Target};

/// How often to sample the recording.
pub const CANDIDATE_INTERVAL_MS: u64 = 200;
/// The long edge to scale samples down to, in pixels. Never scale up: smaller
/// recordings are sampled at their own size.
pub const CANDIDATE_EDGE: u32 = 1_280;
/// Past this many samples (six minutes), every other one is dropped.
const MAX_CANDIDATES: usize = 1_800;

pub(super) const THUMB_WIDTH: usize = 64;
pub(super) const THUMB_HEIGHT: usize = 36;
const GRID: usize = 128;
/// Cells across the screen that count as changed or not, each sampled at
/// `CHANGE_SAMPLES`² points.
pub(super) const CHANGE_COLUMNS: usize = 64;
pub(super) const CHANGE_SAMPLES: usize = 4;
/// The side of a content cell, in logical units.
pub(super) const CONTENT_CELL: f32 = 3.0;

/// Brightness over a grid of cells.
#[derive(Clone, Debug, Default)]
pub(super) struct Grid {
    pub columns: usize,
    pub rows: usize,
    pub cells: Vec<u8>,
}

/// One sampled frame.
#[derive(Clone, Debug)]
pub(super) struct Screen {
    pub t: u64,
    /// Point samples: a scroll or a new view changes many of them.
    pub thumbnail: Vec<u8>,
    /// Means, so a thin line that appears changes its cell.
    pub grid: Grid,
    /// Empty for frames too small to tell regions apart.
    pub samples: Vec<u8>,
    /// A bit per content cell: whether there is an edge in it.
    busy: Vec<u64>,
}

impl Screen {
    pub fn is_busy(&self, cell: usize) -> bool {
        self.busy
            .get(cell / 64)
            .is_some_and(|bits| bits >> (cell % 64) & 1 == 1)
    }
}

/// Samples of a recording. Push frames as they are decoded and drop them: only
/// about 100 KB is kept of each.
#[derive(Clone, Debug)]
pub struct Candidates {
    pub(super) change_rows: usize,
    pub(super) content: (usize, usize),
    pub(super) screens: Vec<Screen>,
    interval_ms: u64,
}

impl Candidates {
    pub fn new(target: &Target) -> Self {
        let [width, height] = super::area_size(target);
        let rows = (CHANGE_COLUMNS as f32 * height / width).round() as usize;
        let cells = |side: f32| ((side / CONTENT_CELL).round() as usize).clamp(1, 4_096);
        Self {
            change_rows: rows.clamp(1, 4 * CHANGE_COLUMNS),
            content: (cells(width), cells(height)),
            screens: Vec::new(),
            interval_ms: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.screens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.screens.is_empty()
    }

    /// Adds a frame. Frames without pixels, out of order, or closer to the last
    /// one than a long recording leaves room for are ignored.
    pub fn push(&mut self, frame: &Frame) {
        if let Some(last) = self.screens.last()
            && frame.t < last.t + self.interval_ms.max(1)
        {
            return;
        }
        let Some(luma) = Luma::of(frame) else {
            return;
        };
        self.screens.push(Screen {
            t: frame.t,
            thumbnail: luma.thumbnail(),
            grid: luma.grid(),
            samples: luma.samples(self.change_rows),
            busy: luma.busy(self.content),
        });
        if self.screens.len() > MAX_CANDIDATES {
            let mut index = 0;
            self.screens.retain(|_| {
                index += 1;
                index % 2 == 1
            });
            let span = frame.t - self.screens[0].t;
            // Just under the new spacing, so jitter doesn't cost a sample.
            self.interval_ms = span / self.screens.len() as u64 * 9 / 10;
        }
    }
}

impl<'a> Extend<&'a Frame> for Candidates {
    fn extend<I: IntoIterator<Item = &'a Frame>>(&mut self, frames: I) {
        for frame in frames {
            self.push(frame);
        }
    }
}

struct Luma {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Luma {
    /// `None` for a frame without pixels. Rows a short buffer lacks are black.
    fn of(frame: &Frame) -> Option<Self> {
        let (width, height) = (frame.width as usize, frame.height as usize);
        if width == 0 || height == 0 {
            return None;
        }
        let mut pixels: Vec<u8> = frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .take(width * height)
            // Rec. 709 luma in 1/256ths.
            .map(|p| {
                ((54 * u32::from(p[0]) + 183 * u32::from(p[1]) + 19 * u32::from(p[2])) >> 8) as u8
            })
            .collect();
        pixels.resize(width * height, 0);
        Some(Self {
            width,
            height,
            pixels,
        })
    }

    fn at(&self, x: usize, y: usize) -> u8 {
        self.pixels[y.min(self.height - 1) * self.width + x.min(self.width - 1)]
    }

    /// Hex tuned its thresholds on frames 480 pixels wide, so a sample averages
    /// about a 480th of the width.
    fn thumbnail(&self) -> Vec<u8> {
        let side = (self.width / 480).max(1);
        let mut out = Vec::with_capacity(THUMB_WIDTH * THUMB_HEIGHT);
        for y in 0..THUMB_HEIGHT {
            let sy = (2 * y + 1) * self.height / (2 * THUMB_HEIGHT);
            for x in 0..THUMB_WIDTH {
                let sx = (2 * x + 1) * self.width / (2 * THUMB_WIDTH);
                let sum: usize = (0..side * side)
                    .map(|i| {
                        let x = (sx + i % side).saturating_sub(side / 2);
                        let y = (sy + i / side).saturating_sub(side / 2);
                        usize::from(self.at(x, y))
                    })
                    .sum();
                out.push((sum / (side * side)) as u8);
            }
        }
        out
    }

    fn grid(&self) -> Grid {
        let (columns, rows) = (self.width.min(GRID), self.height.min(GRID));
        // Large frames are sampled at up to four pixels per cell side.
        let step = (self.width.max(self.height) / (GRID * 4)).max(1);
        let cell_x: Vec<usize> = (0..self.width)
            .step_by(step)
            .map(|x| x * columns / self.width)
            .collect();
        let mut sums = vec![0_u32; columns * rows];
        let mut counts = vec![0_u32; columns * rows];
        for (y, line) in self
            .pixels
            .chunks_exact(self.width)
            .enumerate()
            .step_by(step)
        {
            let row = y * rows / self.height * columns;
            for (&p, &x) in line.iter().step_by(step).zip(&cell_x) {
                sums[row + x] += u32::from(p);
                counts[row + x] += 1;
            }
        }
        let cells = sums
            .iter()
            .zip(&counts)
            .map(|(&sum, &n)| (sum / n.max(1)) as u8)
            .collect();
        Grid {
            columns,
            rows,
            cells,
        }
    }

    fn samples(&self, rows: usize) -> Vec<u8> {
        if self.width < CHANGE_COLUMNS || self.height < 8 {
            return Vec::new();
        }
        let (columns, rows) = (CHANGE_COLUMNS * CHANGE_SAMPLES, rows * CHANGE_SAMPLES);
        let centre = |i: usize, n: usize, size: usize| (2 * i + 1) * size / (2 * n);
        let xs: Vec<usize> = (0..columns)
            .map(|x| centre(x, columns, self.width))
            .collect();
        (0..rows)
            .flat_map(|y| {
                let line = centre(y, rows, self.height) * self.width;
                xs.iter().map(move |x| self.pixels[line + x])
            })
            .collect()
    }

    /// A bit per cell: whether brightness jumps between neighbouring pixels in it.
    fn busy(&self, (columns, rows): (usize, usize)) -> Vec<u64> {
        const EDGE: u8 = 28;
        let mut busy = vec![0_u64; (columns * rows).div_ceil(64)];
        // A cell narrower than a pixel reads the pixel it is in.
        let span = |i: usize, n: usize, size: usize| {
            let from = i * size / n;
            from..((i + 1) * size / n).max(from + 1)
        };
        let xs: Vec<_> = (0..columns).map(|c| span(c, columns, self.width)).collect();
        let line = |y: usize| &self.pixels[y.min(self.height - 1) * self.width..][..self.width];
        let mut edges = vec![false; self.width];
        let mut seen = 0..0;
        for row in 0..rows {
            let ys = span(row, rows, self.height);
            if ys != seen {
                edges.fill(false);
                for y in ys.clone() {
                    let (here, below) = (line(y), line(y + 1));
                    for (edge, (a, b)) in edges.iter_mut().zip(here.iter().zip(below)) {
                        *edge |= a.abs_diff(*b) >= EDGE;
                    }
                    for (edge, (a, b)) in edges.iter_mut().zip(here.iter().zip(&here[1..])) {
                        *edge |= a.abs_diff(*b) >= EDGE;
                    }
                }
                seen = ys;
            }
            for (column, xs) in xs.iter().enumerate() {
                if edges[xs.clone()].contains(&true) {
                    let cell = row * columns + column;
                    busy[cell / 64] |= 1 << (cell % 64);
                }
            }
        }
        busy
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::capture::model::Rect;

    fn frame(t: u64, width: u32, height: u32, bytes: usize) -> Frame {
        Frame {
            t,
            width,
            height,
            rgba: Arc::new((0..bytes).map(|i| (i * 37 % 251) as u8).collect()),
        }
    }

    fn target(width: f64, height: f64) -> Target {
        Target {
            frame: Rect {
                width,
                height,
                ..Rect::default()
            },
            ..Target::default()
        }
    }

    #[test]
    fn any_frame_size_is_read_without_panicking() {
        for (width, height) in [(1920.0, 1080.0), (1.0, 1.0), (1537.0, 865.0), (0.0, 0.0)] {
            let mut candidates = Candidates::new(&target(width, height));
            let mut t = 0;
            for (w, h) in [(640, 360), (641, 359), (2560, 1440), (1, 1), (2, 3), (0, 0)] {
                let exact = w as usize * h as usize * 4;
                for bytes in [exact, exact + 28 * h as usize, exact / 2 + 1] {
                    t += 200;
                    candidates.push(&frame(t, w, h, bytes));
                }
            }
            assert_eq!(candidates.len(), 15);
        }
    }

    #[test]
    fn a_long_recording_is_thinned_evenly() {
        let mut candidates = Candidates::new(&target(640.0, 360.0));
        let tiny = frame(0, 2, 2, 16);
        for i in 0..18_000 {
            candidates.push(&Frame {
                t: i * 200,
                ..tiny.clone()
            });
        }
        assert!((900..=1_800).contains(&candidates.len()));
        let times: Vec<u64> = candidates.screens.iter().map(|s| s.t).collect();
        let gaps = times.windows(2).map(|t| t[1] - t[0]);
        let (min, max) = (gaps.clone().min(), gaps.max());
        assert!(max <= min.map(|gap| gap * 2), "{min:?} {max:?}");
        assert!(times.last() >= Some(&3_595_000));
    }
}
