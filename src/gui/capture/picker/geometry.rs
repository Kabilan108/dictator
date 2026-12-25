//! Rectangles in one output's physical pixels. A choice is made on this grid
//! and turned into logical units last, so what is recorded is whole pixels at
//! any scale.

use crate::capture::model::Rect;

/// The shortest side of a region or of the visible part of a window, in
/// physical pixels. A shorter drag grows to it.
pub(super) const MIN_SIDE: i32 = 64;
/// How close to a held region's edge, in logical units, a press takes the
/// edge rather than the region.
const EDGE_REACH: f64 = 8.0;

/// Physical pixels from the output's top left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Px {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) w: i32,
    pub(super) h: i32,
}

impl Px {
    pub(super) fn area(self) -> i64 {
        i64::from(self.w) * i64::from(self.h)
    }
}

/// The part of a held region a press takes hold of. With no edge, the whole
/// region moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Grab {
    pub(super) left: bool,
    pub(super) right: bool,
    pub(super) top: bool,
    pub(super) bottom: bool,
}

/// An output's pixels and where they are in niri's global logical space.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Grid {
    frame: Rect,
    scale: f64,
    size: [i32; 2],
}

impl Grid {
    /// `reported` is the output's mode when known. Logical sizes are rounded
    /// to whole units, so at a fractional scale `frame` alone can be a pixel
    /// or two off.
    pub(super) fn new(frame: Rect, scale: f64, reported: Option<(u32, u32)>) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let axis = |logical: f64, reported: Option<u32>| {
            let estimate = logical * scale;
            let reported = reported.map(f64::from);
            reported
                .filter(|pixels| (pixels - estimate).abs() <= scale + 1.0)
                .unwrap_or_else(|| estimate.round())
                .max(1.0) as i32
        };
        Self {
            frame,
            scale,
            size: [
                axis(frame.width, reported.map(|size| size.0)),
                axis(frame.height, reported.map(|size| size.1)),
            ],
        }
    }

    pub(super) fn scale(&self) -> f64 {
        self.scale
    }

    pub(super) fn full(&self) -> Px {
        Px {
            x: 0,
            y: 0,
            w: self.size[0],
            h: self.size[1],
        }
    }

    /// The grid line nearest a point in the output's logical units.
    pub(super) fn snap(&self, point: [f64; 2]) -> [i32; 2] {
        [0, 1].map(|axis| {
            let line = (point[axis] * self.scale).round();
            line.clamp(0.0, f64::from(self.size[axis])) as i32
        })
    }

    pub(super) fn contains(&self, px: Px, point: [f64; 2]) -> bool {
        let [x, y] = point.map(|v| v * self.scale);
        x >= f64::from(px.x)
            && x < f64::from(px.x + px.w)
            && y >= f64::from(px.y)
            && y < f64::from(px.y + px.h)
    }

    /// The region dragged from `anchor` to `to`, grown to the minimum in the
    /// direction of the drag and shifted back only at the output's edge.
    pub(super) fn region(&self, anchor: [i32; 2], to: [i32; 2]) -> Px {
        let axis = |a: i32, b: i32, limit: i32| {
            let length = (b - a).abs().max(MIN_SIDE).min(limit);
            let start = if b < a { a - length } else { a };
            (start.clamp(0, limit - length), length)
        };
        let (x, w) = axis(anchor[0], to[0], self.size[0]);
        let (y, h) = axis(anchor[1], to[1], self.size[1]);
        Px { x, y, w, h }
    }

    /// The part of a global logical rectangle on this output, if there is
    /// enough of it to record.
    pub(super) fn clip(&self, rect: Rect) -> Option<Px> {
        if ![rect.x, rect.y, rect.width, rect.height]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        let near = [rect.x - self.frame.x, rect.y - self.frame.y];
        let [x0, y0] = self.snap(near);
        let [x1, y1] = self.snap([near[0] + rect.width, near[1] + rect.height]);
        let px = Px {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        };
        (px.w >= MIN_SIDE && px.h >= MIN_SIDE).then_some(px)
    }

    /// `px` in global logical units.
    pub(super) fn frame(&self, px: Px) -> Rect {
        if px == self.full() {
            return self.frame;
        }
        let logical = |v: i32| f64::from(v) / self.scale;
        Rect {
            x: self.frame.x + logical(px.x),
            y: self.frame.y + logical(px.y),
            width: logical(px.w),
            height: logical(px.h),
        }
    }

    /// `px` as `[x, y, w, h]` in the output's own logical units, to draw.
    pub(super) fn local(&self, px: Px) -> [f32; 4] {
        [px.x, px.y, px.w, px.h].map(|v| (f64::from(v) / self.scale) as f32)
    }

    /// What a press at `point` takes hold of, `None` outside the region.
    pub(super) fn grab(&self, px: Px, point: [f64; 2]) -> Option<Grab> {
        let reach = EDGE_REACH * self.scale;
        let axis = |v: f64, start: i32, length: i32| {
            let (near, far) = (v - f64::from(start), f64::from(start + length) - v);
            if near < -reach || far < -reach {
                return None;
            }
            // Leaves a middle to move a small region by.
            let inner = reach.min(f64::from(length) / 4.0);
            Some((near <= inner, far <= inner))
        };
        let (left, right) = axis(point[0] * self.scale, px.x, px.w)?;
        let (top, bottom) = axis(point[1] * self.scale, px.y, px.h)?;
        Some(Grab {
            left,
            right,
            top,
            bottom,
        })
    }

    /// `px` moved or resized by `delta` pixels, kept on the output and no
    /// smaller than the minimum.
    pub(super) fn adjust(&self, px: Px, grab: Grab, delta: [i32; 2]) -> Px {
        let axis = |start: i32, length: i32, limit: i32, near: bool, far: bool, by: i32| {
            let end = start + length;
            let min = MIN_SIDE.min(limit);
            match (near, far) {
                (true, _) => {
                    let start = (start + by).clamp(0, (end - min).max(0));
                    (start, end - start)
                }
                (false, true) => {
                    let end = (end + by).clamp((start + min).min(limit), limit);
                    (start, end - start)
                }
                (false, false) => ((start + by).clamp(0, limit - length), length),
            }
        };
        let whole = grab == Grab::default();
        let [dx, dy] = delta;
        let moves_x = whole || grab.left || grab.right;
        let moves_y = whole || grab.top || grab.bottom;
        let (x, w) = axis(
            px.x,
            px.w,
            self.size[0],
            grab.left,
            grab.right,
            if moves_x { dx } else { 0 },
        );
        let (y, h) = axis(
            px.y,
            px.h,
            self.size[1],
            grab.top,
            grab.bottom,
            if moves_y { dy } else { 0 },
        );
        Px { x, y, w, h }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn px(x: i32, y: i32, w: i32, h: i32) -> Px {
        Px { x, y, w, h }
    }

    const SCALES: [f64; 7] = [1.0, 1.25, 4.0 / 3.0, 1.5, 1.75, 2.0, 2.4];

    #[test]
    fn a_region_is_whole_pixels_at_every_scale_and_origin() {
        for scale in SCALES {
            for origin in [[0.0, 0.0], [-1707.0, -1440.0], [2560.0, -313.0]] {
                let grid = Grid::new(rect(origin[0], origin[1], 1600.0, 900.0), scale, None);
                for step in 0..400 {
                    let t = f64::from(step);
                    let a = grid.snap([3.1 + t * 2.37, 7.7 + t * 1.13]);
                    let b = grid.snap([1500.9 - t * 1.91, 880.3 - t * 1.77]);
                    let chosen = grid.region(a, b);
                    let frame = grid.frame(chosen);
                    let back = [
                        (frame.x - origin[0]) * scale,
                        (frame.y - origin[1]) * scale,
                        frame.width * scale,
                        frame.height * scale,
                    ];
                    let want = [chosen.x, chosen.y, chosen.w, chosen.h].map(f64::from);
                    for (got, want) in back.iter().zip(want) {
                        assert!((got - want).abs() < 1e-6, "{got} is not {want} at {scale}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_region_stays_on_its_output() {
        for scale in SCALES {
            let grid = Grid::new(rect(-800.0, 40.0, 1280.0, 720.0), scale, None);
            let full = grid.full();
            let points = [
                [-500.0, -500.0],
                [0.0, 0.0],
                [3.0, 719.0],
                [640.0, 360.0],
                [1280.0, 720.0],
                [9000.0, 5.0],
            ];
            for from in points {
                for to in points {
                    let r = grid.region(grid.snap(from), grid.snap(to));
                    assert!(r.x >= 0 && r.y >= 0, "{r:?}");
                    assert!(r.x + r.w <= full.w && r.y + r.h <= full.h, "{r:?}");
                    assert!(r.w >= MIN_SIDE && r.h >= MIN_SIDE, "{r:?}");
                }
            }
        }
    }

    #[test]
    fn a_short_drag_grows_away_from_where_it_began() {
        let grid = Grid::new(rect(0.0, 0.0, 1000.0, 1000.0), 1.0, None);
        assert_eq!(
            grid.region([500, 500], [510, 505]),
            px(500, 500, MIN_SIDE, MIN_SIDE)
        );
        assert_eq!(
            grid.region([500, 500], [490, 495]),
            px(500 - MIN_SIDE, 500 - MIN_SIDE, MIN_SIDE, MIN_SIDE)
        );
        assert_eq!(
            grid.region([998, 3], [999, 1]),
            px(1000 - MIN_SIDE, 0, MIN_SIDE, MIN_SIDE)
        );
    }

    #[test]
    fn an_output_smaller_than_the_minimum_is_taken_whole() {
        let grid = Grid::new(rect(0.0, 0.0, 40.0, 30.0), 1.0, None);
        assert_eq!(grid.region([5, 5], [9, 9]), grid.full());
        let moved = grid.adjust(grid.full(), Grab::default(), [10, 10]);
        assert_eq!(moved, grid.full());
        for grab in [
            Grab {
                left: true,
                ..Grab::default()
            },
            Grab {
                right: true,
                ..Grab::default()
            },
        ] {
            assert_eq!(grid.adjust(grid.full(), grab, [-10, 0]), grid.full());
        }
    }

    #[test]
    fn the_reported_mode_corrects_a_rounded_logical_size() {
        let rounded = rect(0.0, 0.0, 1707.0, 960.0);
        assert_eq!(Grid::new(rounded, 1.5, None).full().w, 2561);
        let known = Grid::new(rounded, 1.5, Some((2560, 1440)));
        assert_eq!(known.full(), px(0, 0, 2560, 1440));
        assert_eq!(known.frame(known.full()), rounded);
    }

    #[test]
    fn a_mode_that_does_not_fit_the_output_is_ignored() {
        let portrait = rect(0.0, 0.0, 1440.0, 2560.0);
        let grid = Grid::new(portrait, 1.0, Some((2560, 1440)));
        assert_eq!(grid.full(), px(0, 0, 1440, 2560));
    }

    #[test]
    fn an_unusable_scale_counts_as_one() {
        for scale in [0.0, -2.0, f64::NAN, f64::INFINITY] {
            let grid = Grid::new(rect(0.0, 0.0, 800.0, 600.0), scale, None);
            assert_eq!(grid.full(), px(0, 0, 800, 600));
        }
    }

    #[test]
    fn a_window_is_clipped_to_the_output_and_a_sliver_is_not_offered() {
        let grid = Grid::new(rect(-1000.0, 0.0, 1000.0, 800.0), 2.0, None);
        assert_eq!(
            grid.clip(rect(-900.0, 100.0, 300.0, 200.0)),
            Some(px(200, 200, 600, 400))
        );
        assert_eq!(
            grid.clip(rect(-200.0, 700.0, 500.0, 500.0)),
            Some(px(1600, 1400, 400, 200))
        );
        assert_eq!(grid.clip(rect(-20.0, 0.0, 500.0, 500.0)), None);
        assert_eq!(grid.clip(rect(100.0, 0.0, 500.0, 500.0)), None);
        assert_eq!(grid.clip(rect(f64::NAN, 0.0, 500.0, 500.0)), None);
    }

    #[test]
    fn a_press_takes_an_edge_a_corner_the_middle_or_nothing() {
        let grid = Grid::new(rect(0.0, 0.0, 1000.0, 1000.0), 1.0, None);
        let held = px(200, 200, 400, 300);
        let edges = |point| {
            grid.grab(held, point)
                .map(|g| (g.left, g.right, g.top, g.bottom))
        };
        assert_eq!(edges([400.0, 350.0]), Some((false, false, false, false)));
        assert_eq!(edges([197.0, 350.0]), Some((true, false, false, false)));
        assert_eq!(edges([603.0, 504.0]), Some((false, true, false, true)));
        assert_eq!(edges([180.0, 350.0]), None);
        let small = px(200, 200, MIN_SIDE, MIN_SIDE);
        assert_eq!(grid.grab(small, [232.0, 232.0]), Some(Grab::default()));
    }

    #[test]
    fn adjusting_keeps_the_minimum_and_the_output() {
        let grid = Grid::new(rect(0.0, 0.0, 1000.0, 1000.0), 1.0, None);
        let held = px(200, 200, 400, 300);
        let whole = Grab::default();
        let left = Grab {
            left: true,
            ..whole
        };
        let corner = Grab {
            right: true,
            bottom: true,
            ..whole
        };
        assert_eq!(grid.adjust(held, whole, [-900, 9000]), px(0, 700, 400, 300));
        assert_eq!(grid.adjust(held, left, [-50, 40]), px(150, 200, 450, 300));
        assert_eq!(
            grid.adjust(held, left, [900, 0]),
            px(600 - MIN_SIDE, 200, MIN_SIDE, 300)
        );
        assert_eq!(
            grid.adjust(held, corner, [9000, -9000]),
            px(200, 200, 800, MIN_SIDE)
        );
    }
}
