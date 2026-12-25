//! Numbers keyframes and marks, and lays frames out on sheets. The ink itself
//! is already in the recording's pixels and is never drawn here.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/render.rs` and
//! `render/mark_badges.rs` (MIT; see `LICENSE`).

use super::canvas::{Canvas, Color, resized, text_width};
use super::layout::plan_rows;
use crate::capture::model::{Frame, InkColor};

/// Claude and GPT both scale larger images down to about this before looking,
/// which would blur the numbers.
pub const MODEL_MAX_EDGE: u32 = 1_568;

const SHEET_MAX_PIXELS: f32 = 1_560_000.0;
const SHEET_PAD: u32 = 6;
const SHEET_GAP: u32 = 6;
const SHEET_BACKGROUND: Color = [28, 29, 34, 255];
/// The smallest badge models still read on a sheet shown at half size.
const SHEET_BADGE_SCALE: f32 = 0.9;

const BADGE_RING: Color = [16, 17, 20, 230];
const BADGE_FILL: Color = [250, 250, 252, 255];
const BADGE_INK: Color = [16, 17, 20, 255];

/// A mark's number and where it may go, best first. Each place is a point on
/// the ink and a point to back away from, so a badge touches its own ink and
/// covers little of it.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkBadge {
    pub number: usize,
    pub places: Vec<([f32; 2], [f32; 2])>,
    /// `[x0, y0, x1, y1]` of what the mark encloses, which no other badge
    /// should cover.
    pub encloses: Option<[f32; 4]>,
    pub color: InkColor,
}

/// What to number on one frame. Points are fractions of the frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Badges {
    /// The frame's own number.
    pub index: usize,
    pub marks: Vec<MarkBadge>,
    /// Something in the top left corner must stay visible.
    pub corner_busy: bool,
}

/// Whether a badge in the top left corner would cover `point`.
pub fn in_corner([x, y]: [f32; 2]) -> bool {
    x < 0.12 && y < 0.14
}

/// Numbers a frame saved at its own size.
pub fn stamp_frame(frame: &mut Canvas, badges: &Badges) {
    let (w, h) = (frame.width as f32, frame.height as f32);
    let rect = [0.0, 0.0, w, h];
    stamp_marks(frame, rect, badges, (w.max(h) / 1_400.0).max(1.0));
    stamp_index(frame, rect, badges, (h / 720.0).min(w / 420.0).max(0.7));
}

/// The frame's number, dark on a white rounded square: a container keeps a
/// model from reading it as a number on the recorded screen.
fn stamp_index(canvas: &mut Canvas, [x, y, w, _]: [f32; 4], badges: &Badges, k: f32) {
    let label = badges.index.to_string();
    let size = 16.0 * k;
    let height = size * 1.5;
    let width = (text_width(&label, size) + size * 0.62).max(height);
    let inset = 5.0 * k;
    let ring = (1.4 * k).max(1.0);
    let radius = size * 0.3;
    let left = if badges.corner_busy {
        (x + w - width - inset).max(x + inset)
    } else {
        x + inset
    };
    let top = y + inset;
    canvas.rounded(
        [
            left - ring,
            top - ring,
            width + 2.0 * ring,
            height + 2.0 * ring,
        ],
        radius + ring,
        BADGE_RING,
    );
    canvas.rounded([left, top, width, height], radius, BADGE_FILL);
    canvas.text(
        &label,
        [left + width * 0.5, top + height * 0.5],
        size,
        BADGE_INK,
    );
}

fn ink_rgb(color: InkColor) -> Color {
    match color {
        InkColor::Red => [255, 59, 48, 255],
        InkColor::Yellow => [255, 204, 0, 255],
        InkColor::Green => [52, 199, 89, 255],
        InkColor::Blue => [0, 122, 255, 255],
        InkColor::White => [255, 255, 255, 255],
    }
}

/// A circled number beside each mark, ringed in the mark's colour, so the
/// text's ① and ② can be found on the image.
fn stamp_marks(canvas: &mut Canvas, [x, y, w, h]: [f32; 4], badges: &Badges, k: f32) {
    let radius = (11.0 * k).min(w.min(h) * 0.2);
    let outer = radius + 4.0 * k;
    let step = outer * 2.0 + 1.0;
    let pixel = |[nx, ny]: [f32; 2]| [x + nx * w, y + ny * h];
    let reach = outer + 3.0 * k;
    let mut centers: Vec<[f32; 2]> = Vec::new();
    for (index, badge) in badges.marks.iter().enumerate() {
        let spots = badge.places.iter().map(|&(anchor, toward)| {
            let (anchor, toward) = (pixel(anchor), pixel(toward));
            let (dx, dy) = (anchor[0] - toward[0], anchor[1] - toward[1]);
            let away = dx.hypot(dy).max(1e-3);
            [
                (anchor[0] + dx / away * reach).clamp(x + outer, (x + w - outer).max(x + outer)),
                (anchor[1] + dy / away * reach).clamp(y + outer, (y + h - outer).max(y + outer)),
            ]
        });
        let covers = |[cx, cy]: [f32; 2]| {
            let on_badges = centers
                .iter()
                .filter(|c| (c[0] - cx).hypot(c[1] - cy) < step)
                .count();
            let on_content = badges
                .marks
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .filter_map(|(_, other)| other.encloses)
                .filter(|[x0, y0, x1, y1]| {
                    let ([x0, y0], [x1, y1]) = (pixel([*x0, *y0]), pixel([*x1, *y1]));
                    (cx - cx.clamp(x0, x1)).hypot(cy - cy.clamp(y0, y1)) < outer
                })
                .count();
            2 * on_badges + on_content
        };
        // The first of the least covering; `min_by_key` keeps the earliest.
        let Some(center) = spots.min_by_key(|&spot| covers(spot)) else {
            continue;
        };
        centers.push(center);
        canvas.circle(center, outer, BADGE_INK);
        canvas.circle(center, radius + 2.8 * k, ink_rgb(badge.color));
        canvas.circle(center, radius, BADGE_FILL);
        let label = badge.number.to_string();
        let size = radius * 1.4;
        let size = size * (radius * 1.6 / text_width(&label, size)).min(1.0);
        canvas.text(&label, center, size, BADGE_INK);
    }
}

/// `[x, y, width, height]` of each frame on a contact sheet, and its size.
#[derive(Debug, PartialEq)]
struct SheetPlan {
    width: u32,
    height: u32,
    cells: Vec<[u32; 4]>,
}

fn plan_sheet(sizes: &[(u32, u32)]) -> SheetPlan {
    let aspects: Vec<f32> = sizes
        .iter()
        .map(|&(w, h)| (w.max(1) as f32 / h.max(1) as f32).clamp(0.25, 4.5))
        .collect();
    let rows = plan_rows(&aspects);
    let row_aspects: Vec<f32> = rows
        .iter()
        .map(|row| aspects[row.clone()].iter().sum())
        .collect();
    let pad = 2.0 * SHEET_PAD as f32;
    let row_gaps = (SHEET_GAP * rows.len().saturating_sub(1) as u32) as f32;
    let size_at = |inner: f32| {
        let height: f32 = rows
            .iter()
            .zip(&row_aspects)
            .map(|(row, aspect)| (inner - (row.len() - 1) as f32 * SHEET_GAP as f32) / aspect)
            .sum();
        (inner + pad, height + row_gaps + pad)
    };

    // Small frames keep their size rather than being blown up to fill a sheet.
    let native = rows
        .iter()
        .map(|row| sizes[row.clone()].iter().map(|s| s.0).sum::<u32>())
        .max()
        .unwrap_or(0) as f32;
    let least = if sizes.len() == 1 { 640.0 } else { 960.0 };
    let max_edge = MODEL_MAX_EDGE as f32;
    let mut inner = (max_edge - pad).min(native.max(least));
    let (width, height) = size_at(inner);
    let scale = (max_edge / width.max(height))
        .min((SHEET_MAX_PIXELS / (width * height)).sqrt())
        .min(1.0);
    inner = (width * scale - pad).max(64.0).floor();

    let mut cells = Vec::with_capacity(sizes.len());
    let mut y = SHEET_PAD;
    for (row, aspect) in rows.iter().zip(&row_aspects) {
        let available = (inner - (row.len() - 1) as f32 * SHEET_GAP as f32).max(1.0);
        let height = ((available / aspect).floor() as u32).max(1);
        let mut before = 0.0;
        for (column, index) in row.clone().enumerate() {
            let left = (available * before / aspect).round() as u32;
            before += aspects[index];
            let right = (available * before / aspect).round() as u32;
            cells.push([
                SHEET_PAD + left + column as u32 * SHEET_GAP,
                y,
                (right - left).max(1),
                height,
            ]);
        }
        y += height + SHEET_GAP;
    }
    SheetPlan {
        width: inner as u32 + 2 * SHEET_PAD,
        height: y - SHEET_GAP + SHEET_PAD,
        cells,
    }
}

/// Every keyframe in time order, each with its number. Tiles are drawn as they
/// come, so none has to be kept.
pub struct Sheet {
    canvas: Canvas,
    cells: Vec<[u32; 4]>,
}

impl Sheet {
    /// A sheet for frames of these sizes.
    pub fn new(sizes: &[(u32, u32)]) -> Self {
        let plan = plan_sheet(sizes);
        Self {
            canvas: Canvas::solid(plan.width, plan.height, SHEET_BACKGROUND),
            cells: plan.cells,
        }
    }

    /// The size of the `index`th frame's tile.
    pub fn cell(&self, index: usize) -> (u32, u32) {
        let [_, _, width, height] = self.cells[index];
        (width, height)
    }

    /// Draws the `index`th frame, already scaled to its cell.
    pub fn add(&mut self, index: usize, tile: &Frame, badges: &Badges) {
        let [x, y, w, h] = self.cells[index];
        self.canvas.paste(tile, x, y);
        let rect = [x as f32, y as f32, w as f32, h as f32];
        stamp_marks(&mut self.canvas, rect, badges, 1.0);
        stamp_index(&mut self.canvas, rect, badges, SHEET_BADGE_SCALE);
    }

    pub fn finish(self) -> Frame {
        self.canvas.into_frame(0)
    }
}

/// The size to decode frames at for a zoom sheet of `count` frames shaped
/// `aspect`, with the number of columns.
pub fn zoom_cell(count: usize, aspect: f32) -> (u32, u32, usize) {
    let count = count.max(1);
    let edge = (MODEL_MAX_EDGE - 2 * SHEET_PAD) as f32;
    (1..=count)
        .map(|columns| {
            let rows = count.div_ceil(columns);
            let gaps = |n: usize| ((n - 1) as u32 * SHEET_GAP) as f32;
            let width = ((edge - gaps(columns)) / columns as f32)
                .min((edge - gaps(rows)) / rows as f32 * aspect);
            (width, columns)
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(width, columns)| {
            let width = width.max(1.0);
            (width as u32, ((width / aspect) as u32).max(1), columns)
        })
        .unwrap_or((1, 1, 1))
}

/// Frames of one moment in time order, numbered from 1 with their times.
pub fn zoom_sheet(frames: &[(Frame, String)]) -> Option<Frame> {
    let tallest = frames
        .iter()
        .map(|(f, _)| f.width as f32 / f.height.max(1) as f32)
        .reduce(f32::min)?;
    let (cell_w, cell_h, columns) = zoom_cell(frames.len(), tallest);
    // A small capture is shown at its own size rather than blown up.
    let widest = frames.iter().map(|(f, _)| f.width).max()?;
    let highest = frames.iter().map(|(f, _)| f.height).max()?;
    let (cell_w, cell_h) = (cell_w.min(widest), cell_h.min(highest));
    let rows = frames.len().div_ceil(columns);
    let span = |cell: u32, n: usize| cell * n as u32 + SHEET_GAP * (n as u32 - 1) + 2 * SHEET_PAD;
    let mut sheet = Canvas::solid(span(cell_w, columns), span(cell_h, rows), SHEET_BACKGROUND);
    for (index, (frame, time)) in frames.iter().enumerate() {
        let x = SHEET_PAD + (index % columns) as u32 * (cell_w + SHEET_GAP);
        let y = SHEET_PAD + (index / columns) as u32 * (cell_h + SHEET_GAP);
        let scale = (cell_w as f32 / frame.width as f32).min(cell_h as f32 / frame.height as f32);
        let image = resized(
            frame,
            ((frame.width as f32 * scale).round() as u32).min(cell_w),
            ((frame.height as f32 * scale).round() as u32).min(cell_h),
        );
        sheet.paste(&image, x, y);
        let rect = [x as f32, y as f32, image.width as f32, image.height as f32];
        let badges = Badges {
            index: index + 1,
            ..Badges::default()
        };
        stamp_index(&mut sheet, rect, &badges, SHEET_BADGE_SCALE);
        stamp_time(&mut sheet, rect, time);
    }
    Some(sheet.into_frame(0))
}

fn stamp_time(canvas: &mut Canvas, [x, y, _, h]: [f32; 4], time: &str) {
    const SIZE: f32 = 14.0;
    const HEIGHT: f32 = 21.0;
    const MARGIN: f32 = 5.0;
    let width = text_width(time, SIZE) + 14.0;
    let (left, top) = (x + MARGIN, y + h - HEIGHT - MARGIN);
    canvas.rounded(
        [left - 1.0, top - 1.0, width + 2.0, HEIGHT + 2.0],
        HEIGHT * 0.5 + 1.0,
        [255, 255, 255, 60],
    );
    canvas.rounded([left, top, width, HEIGHT], HEIGHT * 0.5, [18, 18, 20, 225]);
    canvas.text(
        time,
        [left + width * 0.5, top + HEIGHT * 0.5],
        SIZE,
        [255, 255, 255, 255],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::analysis::crop_frame;

    fn inside(plan: &SheetPlan) {
        for (index, a) in plan.cells.iter().enumerate() {
            assert!(
                a[0] + a[2] <= plan.width && a[1] + a[3] <= plan.height,
                "{plan:?}"
            );
            for b in &plan.cells[index + 1..] {
                let apart = a[0] + a[2] <= b[0]
                    || b[0] + b[2] <= a[0]
                    || a[1] + a[3] <= b[1]
                    || b[1] + b[3] <= a[1];
                assert!(apart, "cells overlap: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn sheets_stay_within_what_models_accept() {
        for count in 1..=14 {
            for size in [(2_560, 1_440), (700, 1_400), (3_000, 500), (300, 200)] {
                let plan = plan_sheet(&vec![size; count]);
                assert_eq!(plan.cells.len(), count);
                assert!(plan.width.max(plan.height) <= MODEL_MAX_EDGE, "{plan:?}");
                inside(&plan);
                let aspect = size.0 as f32 / size.1 as f32;
                for cell in &plan.cells {
                    let shown = cell[2] as f32 / cell[3] as f32;
                    assert!(
                        (shown / aspect.clamp(0.25, 4.5) - 1.0).abs() < 0.06,
                        "{size:?} shown as {cell:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn mixed_crops_share_a_sheet() {
        inside(&plan_sheet(&[
            (2_560, 1_440),
            (900, 1_300),
            (1_200, 400),
            (2_560, 1_440),
            (640, 640),
        ]));
    }

    #[test]
    fn zoom_cells_are_as_large_as_the_sheet_allows() {
        assert_eq!(zoom_cell(12, 16.0 / 9.0).2, 3);
        assert_eq!(zoom_cell(1, 16.0 / 9.0).2, 1);
        for count in 1..=48 {
            for aspect in [0.5, 1.0, 1.78, 2.4] {
                let (w, h, columns) = zoom_cell(count, aspect);
                let rows = count.div_ceil(columns) as u32;
                let columns = columns as u32;
                assert!(w * columns + SHEET_GAP * (columns - 1) + 12 <= MODEL_MAX_EDGE);
                assert!(h * rows + SHEET_GAP * (rows - 1) + 12 <= MODEL_MAX_EDGE);
            }
        }
    }

    #[test]
    fn close_marks_keep_separate_numbers() {
        let mut canvas = Canvas::solid(400, 300, [90, 90, 90, 255]);
        let badge = |number, x: f32, y: f32| MarkBadge {
            number,
            places: [[0.1, 0.0], [-0.1, 0.0], [0.0, 0.1]]
                .iter()
                .map(|[dx, dy]| ([x, y], [x + dx, y + dy]))
                .collect(),
            encloses: None,
            color: InkColor::Red,
        };
        let badges = Badges {
            index: 1,
            marks: vec![
                badge(1, 0.5, 0.5),
                badge(2, 0.5, 0.51),
                badge(3, 0.99, 0.99),
            ],
            corner_busy: false,
        };
        stamp_marks(&mut canvas, [0.0, 0.0, 400.0, 300.0], &badges, 1.0);
        let white = canvas
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[2] > 220)
            .count() as f32;
        let one = std::f32::consts::PI * 11.0 * 11.0;
        assert!(white > one * 2.2, "{white} white pixels for three badges");
    }

    #[test]
    fn a_number_does_not_cover_what_another_mark_encloses() {
        let mut canvas = Canvas::solid(400, 300, [90, 90, 90, 255]);
        let enclosed = [0.4, 0.4, 0.6, 0.6];
        let badges = Badges {
            index: 1,
            marks: vec![
                MarkBadge {
                    number: 1,
                    places: vec![([0.4, 0.4], [0.5, 0.5])],
                    encloses: Some(enclosed),
                    color: InkColor::Red,
                },
                MarkBadge {
                    number: 2,
                    places: vec![([0.5, 0.42], [0.5, 0.1]), ([0.5, 0.2], [0.4, 0.2])],
                    encloses: None,
                    color: InkColor::Blue,
                },
            ],
            corner_busy: false,
        };
        stamp_marks(&mut canvas, [0.0, 0.0, 400.0, 300.0], &badges, 1.0);
        let inside = crop_frame(&canvas.into_frame(0), enclosed);
        let covered = inside
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] != 90)
            .count();
        assert!(covered < 40, "{covered} pixels covered");
    }
}
