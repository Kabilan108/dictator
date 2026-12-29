//! Ported from Hex `src/capture_host/drawing.rs`, revision cf8a0e942 (MIT; see `LICENSE`).
//!
//! When the overlay draws. The draw key held past [`DRAW_HOLD_NS`] draws as
//! the pointer moves, with no click, until it comes up. The pen draws only
//! while the button is down, and stays on until it is turned off, the key is
//! tapped or held and let go, or Escape.
//!
//! Unlike Hex, a tap of the key turns the pen on and off: here it never stops
//! the recording. Times are `CLOCK_MONOTONIC` nanoseconds. The caller resets
//! the machine when a recording pauses or ends, so a press never outlives it.

/// A press shorter than this is a tap; held longer, it draws.
pub(super) const DRAW_HOLD_NS: u64 = 250_000_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Mode {
    #[default]
    Off,
    Pen {
        button_down: bool,
    },
    /// The draw key went down at `since`. `pen_before` holds the button when
    /// the pen was on already, so drawing goes on through the first moments
    /// of the press.
    KeyDown {
        since: u64,
        pen_before: Option<bool>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Drawing {
    mode: Mode,
}

impl Drawing {
    fn long_enough(since: u64, now: u64) -> bool {
        now.saturating_sub(since) >= DRAW_HOLD_NS
    }

    /// Whether the overlay takes the pointer and the keyboard.
    pub(super) fn active(&self, now: u64) -> bool {
        match self.mode {
            Mode::Off => false,
            Mode::Pen { .. } => true,
            Mode::KeyDown { since, pen_before } => {
                pen_before.is_some() || Self::long_enough(since, now)
            }
        }
    }

    /// Whether the draw key draws, with no button needed.
    pub(super) fn held(&self, now: u64) -> bool {
        matches!(self.mode, Mode::KeyDown { since, .. } if Self::long_enough(since, now))
    }

    /// Whether a pointer move lays ink.
    pub(super) fn inking(&self, now: u64) -> bool {
        match self.mode {
            Mode::Off => false,
            Mode::Pen { button_down } => button_down,
            Mode::KeyDown { pen_before, .. } => self.held(now) || pen_before == Some(true),
        }
    }

    pub(super) fn pen_is_on(&self) -> bool {
        matches!(
            self.mode,
            Mode::Pen { .. }
                | Mode::KeyDown {
                    pen_before: Some(_),
                    ..
                }
        )
    }

    /// When the state changes by itself: a held key starts to draw.
    pub(super) fn deadline(&self, now: u64) -> Option<u64> {
        match self.mode {
            Mode::KeyDown { since, .. } if !Self::long_enough(since, now) => {
                Some(since + DRAW_HOLD_NS)
            }
            _ => None,
        }
    }

    /// Clicks while the key is held to draw leave no button behind.
    pub(super) fn button(&mut self, down: bool, now: u64) {
        let held = self.held(now);
        match &mut self.mode {
            Mode::Pen { button_down } => *button_down = down,
            Mode::KeyDown {
                pen_before: Some(button_down),
                ..
            } => *button_down = down && !held,
            _ => {}
        }
    }

    pub(super) fn key_down(&mut self, at: u64) {
        self.mode = match self.mode {
            Mode::Off => Mode::KeyDown {
                since: at,
                pen_before: None,
            },
            Mode::Pen { button_down } => Mode::KeyDown {
                since: at,
                pen_before: Some(button_down),
            },
            already @ Mode::KeyDown { .. } => already,
        };
    }

    /// A tap turns the pen on or off; the end of a hold turns it off.
    pub(super) fn key_up(&mut self, at: u64) {
        let Mode::KeyDown { since, pen_before } = self.mode else {
            return;
        };
        let tapped = !Self::long_enough(since, at);
        self.mode = if tapped && pen_before.is_none() {
            Mode::Pen { button_down: false }
        } else {
            Mode::Off
        };
    }

    /// The press was part of a chord for the app below, so it means nothing
    /// here. A key already held long enough to draw keeps drawing.
    pub(super) fn key_cancelled(&mut self, at: u64) {
        if let Mode::KeyDown { since, pen_before } = self.mode
            && !Self::long_enough(since, at)
        {
            self.mode = pen_before.map_or(Mode::Off, |button_down| Mode::Pen { button_down });
        }
    }

    pub(super) fn set_pen(&mut self, on: bool) {
        self.mode = match (self.mode, on) {
            (Mode::Off, true) => Mode::Pen { button_down: false },
            (Mode::KeyDown { since, pen_before }, true) => Mode::KeyDown {
                since,
                pen_before: pen_before.or(Some(false)),
            },
            (Mode::KeyDown { since, .. }, false) => Mode::KeyDown {
                since,
                pen_before: None,
            },
            (Mode::Pen { .. }, false) => Mode::Off,
            (same, _) => same,
        };
    }

    pub(super) fn reset(&mut self) {
        self.mode = Mode::Off;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn a_held_key_draws_after_the_hold_and_stops_when_let_go() {
        let mut drawing = Drawing::default();
        drawing.key_down(1_000 * MS);
        assert!(!drawing.active(1_249 * MS), "not yet a hold");
        assert_eq!(drawing.deadline(1_100 * MS), Some(1_250 * MS));
        assert!(drawing.active(1_250 * MS) && drawing.inking(1_250 * MS));
        assert_eq!(drawing.deadline(1_250 * MS), None);
        drawing.key_up(3_000 * MS);
        assert!(!drawing.active(3_000 * MS) && !drawing.pen_is_on());
    }

    #[test]
    fn a_tap_turns_the_pen_on_and_the_next_one_off() {
        let mut drawing = Drawing::default();
        drawing.key_down(0);
        drawing.key_up(100 * MS);
        assert!(drawing.pen_is_on() && drawing.active(100 * MS));
        assert!(!drawing.inking(100 * MS), "no ink without the button");
        drawing.key_down(500 * MS);
        assert!(
            drawing.active(510 * MS),
            "the pen stays on through the press"
        );
        drawing.key_up(600 * MS);
        assert!(!drawing.pen_is_on() && !drawing.active(600 * MS));
    }

    #[test]
    fn the_pen_inks_only_while_the_button_is_down() {
        let mut drawing = Drawing::default();
        drawing.button(true, 0);
        assert!(!drawing.active(0), "a click alone never draws");
        drawing.set_pen(true);
        assert!(!drawing.inking(0));
        drawing.button(true, 0);
        assert!(drawing.inking(0));
        drawing.button(false, 0);
        assert!(!drawing.inking(0) && drawing.active(0));
    }

    #[test]
    fn autorepeat_keeps_the_first_press() {
        let mut drawing = Drawing::default();
        drawing.key_down(0);
        drawing.key_down(200 * MS);
        assert!(drawing.held(250 * MS));
    }

    #[test]
    fn holding_the_key_with_the_pen_on_ends_with_the_pen_off() {
        let mut drawing = Drawing::default();
        drawing.set_pen(true);
        drawing.key_down(0);
        assert!(!drawing.inking(100 * MS));
        assert!(drawing.inking(300 * MS));
        drawing.button(true, 300 * MS);
        drawing.button(false, 310 * MS);
        assert!(drawing.inking(320 * MS), "a click does not lift a held key");
        drawing.key_up(400 * MS);
        assert!(!drawing.active(400 * MS));
    }

    #[test]
    fn a_chord_leaves_the_pen_as_it_was() {
        let mut drawing = Drawing::default();
        drawing.key_down(0);
        drawing.key_cancelled(50 * MS);
        drawing.key_up(80 * MS);
        assert!(!drawing.pen_is_on());
        drawing.set_pen(true);
        drawing.key_down(100 * MS);
        drawing.key_cancelled(150 * MS);
        drawing.key_up(180 * MS);
        assert!(drawing.pen_is_on());
    }

    #[test]
    fn a_release_after_escape_or_a_pause_does_nothing() {
        let mut drawing = Drawing::default();
        drawing.key_down(0);
        drawing.reset();
        drawing.key_up(100 * MS);
        assert!(!drawing.active(100 * MS));
    }

    #[test]
    fn the_capsules_pen_works_while_the_key_is_down() {
        let mut drawing = Drawing::default();
        drawing.key_down(0);
        drawing.set_pen(true);
        assert!(drawing.active(10 * MS));
        drawing.set_pen(false);
        assert!(!drawing.active(10 * MS));
        assert!(drawing.active(300 * MS), "the hold still counts");
    }
}
