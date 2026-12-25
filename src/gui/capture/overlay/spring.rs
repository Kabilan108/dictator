//! A value that moves on a spring, stepped once per frame.

use rune::Spring;

/// The longest step a spring takes, so a stall does not fling it.
pub(super) const MAX_STEP: f32 = 1.0 / 20.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Track {
    pub(super) x: f32,
    v: f32,
    pub(super) target: f32,
}

impl Track {
    pub(super) const fn at(x: f32) -> Self {
        Self {
            x,
            v: 0.0,
            target: x,
        }
    }

    /// Moves on and says whether it still moves.
    pub(super) fn step(&mut self, spring: Spring, dt: f32) -> bool {
        if (self.x - self.target).abs() < 1e-3 && self.v.abs() < 1e-2 {
            self.x = self.target;
            self.v = 0.0;
            return false;
        }
        (self.x, self.v) = spring.sample(self.x, self.v, self.target, dt);
        true
    }

    pub(super) fn settle(&mut self) {
        *self = Self::at(self.target);
    }
}
