//! A value that moves on a spring, stepped once per frame.

use rune::Spring;

/// The longest step a spring takes, so a stall does not fling it.
pub(super) const MAX_STEP: f32 = 1.0 / 20.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Track {
    pub(super) x: f32,
    v: f32,
    pub(super) target: f32,
    /// How many points on screen the value moves something by, from 0 to 1.
    reach: f32,
}

/// Closer to its target than this many points, and slower than this many a
/// second, a value has arrived: what is left would only draw the same again.
const ARRIVED: f32 = 0.2;
const ARRIVED_SPEED: f32 = 4.0;
/// What an opacity counts as: a step of one in 255 is about a fifth of a point.
pub(super) const OPACITY: f32 = 50.0;

impl Track {
    /// Rests at `x`. `reach` is how many points something moves on screen when
    /// the value goes from 0 to 1.
    pub(super) const fn new(x: f32, reach: f32) -> Self {
        Self {
            x,
            v: 0.0,
            target: x,
            reach,
        }
    }

    /// Moves on and says whether it still moves.
    pub(super) fn step(&mut self, spring: Spring, dt: f32) -> bool {
        let left = (self.x - self.target).abs() * self.reach;
        if left < ARRIVED && self.v.abs() * self.reach < ARRIVED_SPEED {
            self.x = self.target;
            self.v = 0.0;
            return false;
        }
        (self.x, self.v) = spring.sample(self.x, self.v, self.target, dt);
        true
    }

    pub(super) fn settle(&mut self) {
        *self = Self::new(self.target, self.reach);
    }
}
