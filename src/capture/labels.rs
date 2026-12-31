//! Where the labels of pressed keys are in the recorded area. The overlay draws
//! them there and the analysis looks past them there.
//!
//! Lengths are in logical units, and those of a label are for a `scale` of 1.

use super::model::{Rect, Target};

/// How many show at once.
pub const MOST: usize = 3;
pub const PLATE_H: f32 = 46.0;
pub const GAP: f32 = 8.0;
/// Between the labels and the recorded area's edges, below and to the left.
pub const MARGIN: f32 = 30.0;
/// The least room beside something else on the screen that a shortcut needs.
const LEAST: f32 = 190.0;
/// The widest a label gets, as a fraction of the recorded area.
const WIDEST: f32 = 0.56;

/// Something else at the bottom of the screen, by its reach to the left and to
/// the right of the middle and its top's height over the edge.
pub struct Neighbour {
    pub reach: [f32; 2],
    pub top: f32,
}

/// The dictation island with its transcript (`gui/osd`), over the toolbar.
const ISLAND: Neighbour = Neighbour {
    reach: [220.0, 220.0],
    top: 216.0,
};

/// The recording's bar, with its tools to the right.
pub const TOOLBAR: Neighbour = Neighbour {
    reach: [130.0, 390.0],
    top: 68.0,
};

/// How large the labels are drawn in a recorded area, and where: rows from the
/// bottom left. They are in the movie, so they stay there for all of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub area: [f32; 2],
    pub scale: f32,
    /// The widest a label gets.
    pub widest: f32,
    /// How far they move up from their usual place.
    pub lift: f32,
}

impl Place {
    /// With nothing else on the screen. The labels stay readable in a large
    /// area and do not fill a small one.
    pub fn plain([width, height]: [f32; 2]) -> Self {
        Self {
            area: [width, height],
            scale: (width.min(height * 1.6) / 1_280.0).clamp(0.7, 1.5),
            widest: width * WIDEST,
            lift: 0.0,
        }
    }

    /// `output` is the whole output that the target is on, in the same global
    /// coordinates. Whoever records should see the keys as well, so they are
    /// beside the toolbar and the island, or over them when there is no room for
    /// a shortcut, whether or not those are there.
    pub fn new(target: &Target, output: Rect) -> Self {
        const CLEAR: f32 = 8.0;
        let frame = target.frame;
        let area = [frame.width, frame.height].map(|side| side.max(1.0) as f32);
        let plain = Self::plain(area);
        let scale = plain.scale;
        let origin = [frame.x - output.x, frame.y - output.y].map(|side| side as f32);
        let screen = [output.width as f32, output.height as f32];
        let margin = MARGIN * scale;
        let left = origin[0] + margin;
        let lowest = origin[1] + area[1] - margin;
        let highest = origin[1] + margin + PLATE_H * scale;
        let (mut low, mut widest) = (lowest, plain.widest);
        let middle = screen[0] / 2.0;
        // The tallest first.
        for Neighbour { reach, top } in [ISLAND, TOOLBAR] {
            let top = screen[1] - top - CLEAR;
            if low <= top || left >= middle + reach[1] + CLEAR {
                continue;
            }
            let beside = middle - reach[0] - CLEAR - left;
            if beside >= LEAST * scale {
                widest = widest.min(beside);
            } else {
                low = top.max(highest).min(low);
            }
        }
        Self {
            widest,
            lift: lowest - low,
            ..plain
        }
    }

    /// What `rows` labels can cover, with their shadow and their way in, as
    /// fractions of the area: `[x0, y0, x1, y1]`.
    pub fn cover(&self, rows: usize) -> [f32; 4] {
        const AROUND: f32 = 10.0;
        let [width, height] = self.area;
        let bottom = height - self.lift - (MARGIN - AROUND) * self.scale;
        let tall = rows.clamp(1, MOST) as f32 * (PLATE_H + GAP) - GAP + AROUND * 2.0;
        let left = (MARGIN - AROUND) * self.scale;
        let right = (MARGIN + AROUND) * self.scale + self.widest;
        [
            left / width,
            (bottom - tall * self.scale) / height,
            right / width,
            bottom / height,
        ]
        .map(|side| side.clamp(0.0, 1.0))
    }
}
