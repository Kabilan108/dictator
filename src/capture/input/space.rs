//! From output pixels to global logical coordinates to fractions of the target.

use crate::capture::model::{Rect, Target};

use super::live::PointerPosition;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TargetSpace {
    /// The output's top left in global logical coordinates.
    origin: (f64, f64),
    scale: f64,
    frame: Rect,
}

impl TargetSpace {
    pub(super) fn new(target: &Target, origin: (f64, f64)) -> Self {
        Self {
            origin,
            scale: if target.scale > 0.0 {
                target.scale
            } else {
                1.0
            },
            frame: target.frame,
        }
    }

    /// `x` and `y` are pixels of the output as displayed: niri applies the
    /// output's rotation before it reports a cursor position.
    pub(super) fn position(&self, x: i32, y: i32, at_ns: u64) -> PointerPosition {
        let global = (
            self.origin.0 + f64::from(x) / self.scale,
            self.origin.1 + f64::from(y) / self.scale,
        );
        PointerPosition {
            at_ns,
            global,
            fraction: (
                round4((global.0 - self.frame.x) / self.frame.width.max(1.0)),
                round4((global.1 - self.frame.y) / self.frame.height.max(1.0)),
            ),
        }
    }
}

/// `rect` as fractions of `frame`, or `None` when they do not overlap.
pub(super) fn overlap_fraction(rect: Rect, frame: Rect) -> Option<Rect> {
    let apart = rect.x >= frame.x + frame.width
        || rect.y >= frame.y + frame.height
        || rect.x + rect.width <= frame.x
        || rect.y + rect.height <= frame.y;
    if apart || frame.width <= 0.0 || frame.height <= 0.0 {
        return None;
    }
    Some(Rect {
        x: (rect.x - frame.x) / frame.width,
        y: (rect.y - frame.y) / frame.height,
        width: rect.width / frame.width,
        height: rect.height / frame.height,
    })
}

/// The part of `rect` inside `edge`, or `None` when nothing is.
pub(super) fn clip(rect: Rect, edge: Rect) -> Option<Rect> {
    let (left, top) = (rect.x.max(edge.x), rect.y.max(edge.y));
    let width = (rect.x + rect.width).min(edge.x + edge.width) - left;
    let height = (rect.y + rect.height).min(edge.y + edge.height) - top;
    (width > 0.0 && height > 0.0).then_some(Rect {
        x: left,
        y: top,
        width,
        height,
    })
}

fn round4(value: f64) -> f32 {
    ((value * 10_000.0).round() / 10_000.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scaled_second_output_maps_to_global_and_target() {
        let target = Target {
            frame: Rect {
                x: 2020.0,
                y: 150.0,
                width: 400.0,
                height: 200.0,
            },
            scale: 1.5,
            ..Target::default()
        };
        let space = TargetSpace::new(&target, (1920.0, 100.0));
        let position = space.position(300, 150, 7);
        assert_eq!(position.global, (2120.0, 200.0));
        assert_eq!(position.fraction, (0.25, 0.25));
        assert!(position.on_target());
        assert!(!space.position(0, 0, 7).on_target());
    }

    #[test]
    fn touching_edges_do_not_overlap() {
        let frame = Rect {
            x: 100.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        };
        let left = Rect { x: 0.0, ..frame };
        assert_eq!(overlap_fraction(left, frame), None);
        let half = Rect { x: 50.0, ..frame };
        assert_eq!(overlap_fraction(half, frame).map(|r| r.x), Some(-0.5));
    }
}
