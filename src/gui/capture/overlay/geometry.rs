//! Where things go: the recorded area on its output, the border around it and
//! the capsule beside or inside it.
//!
//! The overlay's surface covers the output, so its points are the output's
//! logical points from its top left. "Local" points count from the recorded
//! area's top left.

use crate::capture::model::{Rect, Target};

/// How thick the border is, in points.
pub(super) const BORDER: f32 = 2.0;
/// Between the recorded area and a capsule outside it.
const GAP: f32 = 12.0;
/// Between a capsule and the screen's edges.
const MARGIN: f32 = 8.0;
/// Between a capsule tucked inside and the recorded area's corner.
const INSET: f32 = 12.0;

/// The recorded area on its output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Area {
    /// The output's size in points.
    pub(super) screen: [f32; 2],
    /// The recorded area's top left in the overlay's points.
    pub(super) origin: [f32; 2],
    pub(super) size: [f32; 2],
    /// The recorded area's top left in global coordinates.
    global: (f64, f64),
    /// Device pixels per point.
    scale: f32,
}

impl Area {
    /// `output` is the output's rectangle in niri's global logical
    /// coordinates, the space `target.frame` is in.
    pub(super) fn new(target: &Target, output: Rect) -> Self {
        let frame = target.frame;
        let scale = if target.scale.is_finite() && target.scale > 0.0 {
            target.scale as f32
        } else {
            1.0
        };
        Self {
            screen: [output.width as f32, output.height as f32],
            origin: [(frame.x - output.x) as f32, (frame.y - output.y) as f32],
            size: [
                (frame.width as f32).max(1.0),
                (frame.height as f32).max(1.0),
            ],
            global: (frame.x, frame.y),
            scale,
        }
    }

    pub(super) fn local(&self, (x, y): (f64, f64)) -> [f32; 2] {
        [(x - self.global.0) as f32, (y - self.global.1) as f32]
    }

    pub(super) fn to_global(self, [x, y]: [f32; 2]) -> (f64, f64) {
        (self.global.0 + f64::from(x), self.global.1 + f64::from(y))
    }

    pub(super) fn clamp(&self, [x, y]: [f32; 2]) -> [f32; 2] {
        [x.clamp(0.0, self.size[0]), y.clamp(0.0, self.size[1])]
    }

    pub(super) fn contains(&self, [x, y]: [f32; 2]) -> bool {
        (0.0..=self.size[0]).contains(&x) && (0.0..=self.size[1]).contains(&y)
    }

    /// Fractions of the recorded area, for the bundle.
    pub(super) fn fraction(&self, local: [f32; 2]) -> [f32; 2] {
        let [x, y] = self.clamp(local);
        [x / self.size[0], y / self.size[1]]
    }

    /// The largest device pixel boundary at or before `points`.
    pub(super) fn snap_down(&self, points: f32) -> f32 {
        snap_down(points, self.scale)
    }

    fn snap_up(&self, points: f32) -> f32 {
        (points * self.scale - PIXEL_SLACK).ceil() / self.scale
    }

    /// The border's four sides as `[x, y, width, height]` in the overlay's
    /// points: top, bottom, left, right. They start on the first whole device
    /// pixel outside the recorded area, so no part of one is ever recorded.
    pub(super) fn border(&self) -> [[f32; 4]; 4] {
        let left = self.snap_down(self.origin[0]);
        let top = self.snap_down(self.origin[1]);
        let right = self.snap_up(self.origin[0] + self.size[0]);
        let bottom = self.snap_up(self.origin[1] + self.size[1]);
        let thick = (BORDER * self.scale).round().max(1.0) / self.scale;
        let across = right - left + thick * 2.0;
        [
            [left - thick, top - thick, across, thick],
            [left - thick, bottom, across, thick],
            [left - thick, top, thick, bottom - top],
            [right, top, thick, bottom - top],
        ]
    }

    /// How much larger or smaller than usual the key labels are drawn, so
    /// they stay readable in a large recording and do not fill a small one.
    pub(super) fn type_scale(&self) -> f32 {
        (self.size[0].min(self.size[1] * 1.6) / 1280.0).clamp(0.7, 1.5)
    }
}

/// Rounding error a fractional scale leaves in a pixel position.
const PIXEL_SLACK: f32 = 1e-2;

pub(super) fn snap_down(points: f32, scale: f32) -> f32 {
    (points * scale + PIXEL_SLACK).floor() / scale
}

/// Which side of the recorded area the capsule sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dock {
    Below,
    Above,
    Right,
    Left,
    /// No room outside: tucked in the bottom right corner, in the movie.
    Inside,
}

impl Dock {
    /// The first side with room for a capsule of `size`, its widest, so it
    /// never has to change sides during a recording.
    pub(super) fn choose(area: &Area, size: [f32; 2]) -> Self {
        let [x, y] = area.origin;
        let [w, h] = area.size;
        let tall = size[1] + GAP + MARGIN;
        let wide = size[0] + GAP + MARGIN;
        let fits_across = size[0] + MARGIN * 2.0 <= area.screen[0];
        if fits_across && area.screen[1] - (y + h) >= tall {
            Self::Below
        } else if fits_across && y >= tall {
            Self::Above
        } else if area.screen[0] - (x + w) >= wide {
            Self::Right
        } else if x >= wide {
            Self::Left
        } else {
            Self::Inside
        }
    }

    pub(super) fn recorded(self) -> bool {
        self == Self::Inside
    }

    /// The top left of a capsule of `size`. A capsule keeps the same edge or
    /// centre while its size springs: the centre above and below, the near
    /// edge at the sides and the corner inside.
    pub(super) fn place(self, area: &Area, size: [f32; 2]) -> [f32; 2] {
        let [x, y] = area.origin;
        let [w, h] = area.size;
        let along = |wanted: f32, length: f32, screen: f32| {
            wanted.min(screen - MARGIN - length).max(MARGIN)
        };
        let centred = || along(x + (w - size[0]) / 2.0, size[0], area.screen[0]);
        let low = || along(y + h - size[1], size[1], area.screen[1]);
        match self {
            Self::Below => [centred(), y + h + GAP],
            Self::Above => [centred(), y - GAP - size[1]],
            Self::Right => [x + w + GAP, low()],
            Self::Left => [x - GAP - size[0], low()],
            Self::Inside => [x + w - INSET - size[0], y + h - INSET - size[1]],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPSULE: [f32; 2] = [420.0, 40.0];

    fn area(frame: [f64; 4], output: [f64; 4], scale: f64) -> Area {
        let rect = |[x, y, width, height]: [f64; 4]| Rect {
            x,
            y,
            width,
            height,
        };
        let target = Target {
            frame: rect(frame),
            scale,
            ..Target::default()
        };
        Area::new(&target, rect(output))
    }

    #[test]
    fn a_second_monitor_with_a_fractional_scale_maps_to_its_own_points() {
        // To the right of and below another monitor, at 150 %.
        let area = area(
            [2700.0, 300.0, 800.0, 600.0],
            [2560.0, 200.0, 1707.0, 960.0],
            1.5,
        );
        assert_eq!(area.origin, [140.0, 100.0]);
        assert_eq!(area.local((2700.0, 300.0)), [0.0, 0.0]);
        assert_eq!(area.local((3100.0, 600.0)), [400.0, 300.0]);
        assert_eq!(area.fraction([400.0, 300.0]), [0.5, 0.5]);
        assert!(!area.contains(area.local((2600.0, 400.0))));
    }

    #[test]
    fn fractions_never_leave_the_target() {
        let area = area([0.0, 0.0, 200.0, 100.0], [0.0, 0.0, 1920.0, 1080.0], 1.0);
        assert_eq!(area.fraction([-20.0, 150.0]), [0.0, 1.0]);
    }

    /// Every border pixel is outside the recorded pixels, whichever way the
    /// recorder rounds an edge that falls inside one.
    #[test]
    fn the_border_stays_out_of_the_recorded_pixels_at_any_scale() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for step in 0..40 {
                let (x, w) = (100.0 + f64::from(step), 301.0 + f64::from(step % 7));
                let area = area([x, x, w, w], [0.0, 0.0, 1920.0, 1080.0], scale);
                let [top, bottom, left, right] = area.border();
                let s = scale as f32;
                let (first, last) = (x as f32 * s, (x + w) as f32 * s);
                for (outer, inner) in [(top[1], top[1] + top[3]), (left[0], left[0] + left[2])] {
                    let inner = inner * s;
                    assert!((inner - inner.round()).abs() < 0.02, "whole pixels");
                    assert!(inner <= first + 0.02 && first - inner < 1.0);
                    assert!(outer < inner);
                }
                for start in [bottom[1], right[0]] {
                    let start = start * s;
                    assert!((start - start.round()).abs() < 0.02, "whole pixels");
                    assert!(start >= last - 0.02 && start - last < 1.0);
                }
            }
        }
    }

    #[test]
    fn the_capsule_takes_the_first_side_with_room() {
        let screen = [0.0, 0.0, 1920.0, 1080.0];
        for (frame, dock) in [
            ([500.0, 200.0, 800.0, 600.0], Dock::Below),
            ([500.0, 200.0, 800.0, 880.0], Dock::Above),
            ([0.0, 0.0, 1400.0, 1080.0], Dock::Right),
            ([600.0, 0.0, 1320.0, 1080.0], Dock::Left),
            (screen, Dock::Inside),
            ([16.0, 16.0, 1888.0, 1048.0], Dock::Inside),
        ] {
            assert_eq!(Dock::choose(&area(frame, screen, 1.0), CAPSULE), dock);
        }
    }

    #[test]
    fn a_capsule_outside_touches_neither_the_target_nor_the_screens_edge() {
        let screen = [0.0, 0.0, 1920.0, 1080.0];
        for frame in [
            [0.0, 200.0, 60.0, 60.0],
            [1880.0, 200.0, 40.0, 600.0],
            [500.0, 200.0, 800.0, 880.0],
            [0.0, 0.0, 1400.0, 1080.0],
            [600.0, 0.0, 1320.0, 1080.0],
        ] {
            let area = area(frame, screen, 1.0);
            let dock = Dock::choose(&area, CAPSULE);
            let [x, y] = dock.place(&area, CAPSULE);
            assert!(
                x >= MARGIN && x + CAPSULE[0] <= 1920.0 - MARGIN,
                "{frame:?}"
            );
            assert!(
                y >= MARGIN && y + CAPSULE[1] <= 1080.0 - MARGIN,
                "{frame:?}"
            );
            let [l, t] = area.origin;
            let apart = x >= l + area.size[0] + BORDER
                || x + CAPSULE[0] <= l - BORDER
                || y >= t + area.size[1] + BORDER
                || y + CAPSULE[1] <= t - BORDER;
            assert!(apart, "{dock:?} covers {frame:?}");
        }
    }

    #[test]
    fn a_tucked_capsule_grows_out_of_its_corner() {
        let screen = [0.0, 0.0, 1920.0, 1080.0];
        let area = area(screen, screen, 1.0);
        let corner = |size: [f32; 2]| {
            let [x, y] = Dock::Inside.place(&area, size);
            [x + size[0], y + size[1]]
        };
        assert_eq!(corner([24.0, 24.0]), corner(CAPSULE));
    }
}
