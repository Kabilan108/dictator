// The click slop, scroll window and cursor thinning follow Hex (anomalyco/hex, crates/capture/src/{capture,sketch,window_log}.rs, cf8a0e942, MIT).
//! Joins buttons and wheel with the pointer's position into clicks, drags and
//! scrolls, and keeps a thinned log of where the pointer went.

use std::collections::VecDeque;

use crate::capture::model::{Button, CursorSample, Event};

use super::live::PointerPosition;

const MS: u64 = 1_000_000;
/// Logical pixels a press may wander and still be a click.
const CLICK_SLOP: f64 = 12.0;
/// Wheel movement closer together than this is one scroll.
const SCROLL_GAP_NS: u64 = 1_500 * MS;
/// niri shows a hidden pointer again when a button goes down, so the position
/// can arrive just after the press.
const LATE_POSITION_NS: u64 = 50 * MS;
const SAMPLE_NS: u64 = 1_000 * MS / 15;
/// Moves shorter than this, in logical pixels, are not worth a sample.
const MIN_MOVE: f64 = 2.0;

/// How long positions are kept for button events that are read late.
const HISTORY_NS: u64 = 1_000 * MS;

struct Press {
    button: Button,
    at_ns: u64,
    start: Option<PointerPosition>,
    /// The farthest from the start, among positions the history let go.
    wandered: f64,
}

enum Gesture {
    Click {
        at: PointerPosition,
        button: Button,
    },
    Drag {
        from: PointerPosition,
        to: PointerPosition,
        button: Button,
    },
    Scroll {
        at: PointerPosition,
        last_ns: u64,
        dx: f64,
        dy: f64,
    },
}

#[derive(Default)]
pub(super) struct PointerLog {
    /// Where the pointer was and since when, oldest first; `None` while it is
    /// off the output or hidden.
    history: VecDeque<(u64, Option<PointerPosition>)>,
    presses: Vec<Press>,
    gestures: Vec<Gesture>,
    samples: Vec<PointerPosition>,
    /// The newest position, not yet old enough to be a sample of its own.
    waiting: Option<PointerPosition>,
}

impl PointerLog {
    /// Returns presses that were waiting for this position.
    pub(super) fn moved(
        &mut self,
        position: Option<PointerPosition>,
        at_ns: u64,
    ) -> Vec<(Button, PointerPosition)> {
        self.history.push_back((at_ns, position));
        while let [_, (next_ns, _), ..] = *self.history.make_contiguous()
            && next_ns + HISTORY_NS < at_ns
            && let Some((_, Some(old))) = self.history.pop_front()
        {
            for press in &mut self.presses {
                if let Some(start) = press.start.filter(|_| old.at_ns >= press.at_ns) {
                    press.wandered = press.wandered.max(distance(start, old));
                }
            }
        }
        let Some(position) = position else {
            return Vec::new();
        };
        let mut placed = Vec::new();
        for press in self
            .presses
            .iter_mut()
            .filter(|press| press.start.is_none() && at_ns <= press.at_ns + LATE_POSITION_NS)
        {
            let start = PointerPosition {
                at_ns: press.at_ns,
                ..position
            };
            press.start = Some(start);
            placed.push((press.button, start));
        }
        self.sample(position);
        placed
    }

    /// Where the pointer was at `at_ns`, or just after for one that only then
    /// came out of hiding.
    fn position_at(&self, at_ns: u64) -> Option<PointerPosition> {
        let later = self.history.partition_point(|(since, _)| *since <= at_ns);
        let before = later.checked_sub(1).and_then(|index| self.history[index].1);
        before
            .or_else(|| {
                self.history
                    .range(later..)
                    .take_while(|(since, _)| *since <= at_ns + LATE_POSITION_NS)
                    .find_map(|(_, position)| *position)
            })
            .map(|position| PointerPosition { at_ns, ..position })
    }

    /// Where the press landed, when that is already known.
    pub(super) fn pressed(&mut self, button: Button, at_ns: u64) -> Option<PointerPosition> {
        let start = self.position_at(at_ns);
        self.presses.retain(|press| press.button != button);
        self.presses.push(Press {
            button,
            at_ns,
            start,
            wandered: 0.0,
        });
        start
    }

    /// Where the button came up, unless its press was never placed.
    pub(super) fn released(&mut self, button: Button, at_ns: u64) -> Option<PointerPosition> {
        let index = self.presses.iter().position(|p| p.button == button)?;
        let press = self.presses.swap_remove(index);
        let from = press.start?;
        let to = self
            .position_at(at_ns)
            .unwrap_or(PointerPosition { at_ns, ..from });
        let wandered = self
            .history
            .iter()
            .filter(|(since, _)| (press.at_ns..=at_ns).contains(since))
            .filter_map(|(_, position)| Some(distance(from, (*position)?)))
            .fold(press.wandered.max(distance(from, to)), f64::max);
        if from.on_target() {
            self.gestures.push(if wandered < CLICK_SLOP {
                Gesture::Click { at: from, button }
            } else {
                Gesture::Drag { from, to, button }
            });
        }
        Some(to)
    }

    /// Wheel notches; positive is right and down, as on Wayland and in Hex.
    pub(super) fn scrolled(&mut self, dx: f64, dy: f64, at_ns: u64) {
        let at = self.position_at(at_ns);
        let Some(at) = at.filter(PointerPosition::on_target) else {
            return;
        };
        if let Some(Gesture::Scroll {
            last_ns,
            dx: total_x,
            dy: total_y,
            ..
        }) = self.gestures.last_mut()
            && at_ns.saturating_sub(*last_ns) < SCROLL_GAP_NS
            && dx * *total_x >= 0.0
            && dy * *total_y >= 0.0
        {
            *last_ns = at_ns;
            *total_x += dx;
            *total_y += dy;
            return;
        }
        self.gestures.push(Gesture::Scroll {
            at,
            last_ns: at_ns,
            dx,
            dy,
        });
    }

    /// Forgets presses under way, as when a pause or a stroke begins.
    pub(super) fn abandon_presses(&mut self) {
        self.presses.clear();
    }

    /// Forgets where the pointer was and what is pressed, as at a pause.
    pub(super) fn forget(&mut self) {
        self.history.clear();
        self.presses.clear();
    }

    fn sample(&mut self, position: PointerPosition) {
        let Some(&last) = self.samples.last() else {
            if position.on_target() {
                self.samples.push(position);
            }
            return;
        };
        let due = last.at_ns + SAMPLE_NS;
        // Where the pointer came to rest, before it set off again.
        if let Some(rest) = self.waiting.take()
            && position.at_ns >= due + SAMPLE_NS
        {
            self.push_sample(PointerPosition {
                at_ns: rest.at_ns.max(due),
                ..rest
            });
        }
        if position.at_ns >= self.samples.last().map_or(0, |last| last.at_ns + SAMPLE_NS) {
            self.push_sample(position);
        } else {
            self.waiting = Some(position);
        }
    }

    fn push_sample(&mut self, position: PointerPosition) {
        let moved = self
            .samples
            .last()
            .is_none_or(|last| distance(*last, position) >= MIN_MOVE);
        if moved && position.on_target() {
            self.samples.push(position);
        }
    }

    /// `kept` gives the capture time of what counts, in nanoseconds.
    pub(super) fn finish(
        mut self,
        kept: &dyn Fn(u64) -> Option<u64>,
    ) -> (Vec<Event>, Vec<CursorSample>) {
        if let (Some(rest), Some(last)) = (self.waiting.take(), self.samples.last()) {
            let at_ns = rest.at_ns.max(last.at_ns + SAMPLE_NS);
            self.push_sample(PointerPosition { at_ns, ..rest });
        }
        let events = self
            .gestures
            .iter()
            .filter_map(|gesture| gesture.event(kept))
            .collect();
        let mut samples: Vec<CursorSample> = Vec::with_capacity(self.samples.len());
        let mut last_ns = None;
        for sample in &self.samples {
            let Some(at) = kept(sample.at_ns) else {
                continue;
            };
            // Cutting a pause out can bring two samples together.
            if last_ns.is_some_and(|last| at < last + SAMPLE_NS) {
                continue;
            }
            last_ns = Some(at);
            samples.push(CursorSample {
                t: at / MS,
                x: sample.fraction.0,
                y: sample.fraction.1,
            });
        }
        (events, samples)
    }
}

impl Gesture {
    fn event(&self, kept: &dyn Fn(u64) -> Option<u64>) -> Option<Event> {
        let ms = |at_ns| Some(kept(at_ns)? / MS);
        Some(match *self {
            Self::Click { at, button } => Event::Click {
                t: ms(at.at_ns)?,
                x: at.fraction.0,
                y: at.fraction.1,
                button,
            },
            Self::Drag { from, to, button } => Event::Drag {
                t: ms(from.at_ns)?,
                t1: ms(to.at_ns)?,
                x0: from.fraction.0,
                y0: from.fraction.1,
                x1: to.fraction.0.clamp(0.0, 1.0),
                y1: to.fraction.1.clamp(0.0, 1.0),
                button,
            },
            Self::Scroll { at, dx, dy, .. } => Event::Scroll {
                t: ms(at.at_ns)?,
                x: at.fraction.0,
                y: at.fraction.1,
                dx: dx as f32,
                dy: dy as f32,
            },
        })
    }
}

fn distance(a: PointerPosition, b: PointerPosition) -> f64 {
    (a.global.0 - b.global.0).hypot(a.global.1 - b.global.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::clock::CaptureClock;

    fn at(ms: u64, x: f64, y: f64) -> PointerPosition {
        PointerPosition {
            at_ns: ms * MS,
            global: (x, y),
            fraction: ((x / 1000.0) as f32, (y / 1000.0) as f32),
        }
    }

    fn step(log: &mut PointerLog, to: PointerPosition) -> Vec<(Button, PointerPosition)> {
        log.moved(Some(to), to.at_ns)
    }

    fn finish(log: PointerLog, clock: &CaptureClock) -> (Vec<Event>, Vec<CursorSample>) {
        log.finish(&|at_ns| clock.at_ns(at_ns))
    }

    fn events(log: PointerLog) -> Vec<Event> {
        finish(log, &CaptureClock::new(0)).0
    }

    #[test]
    fn a_shaky_press_is_a_click_and_a_far_one_a_drag() {
        let mut log = PointerLog::default();
        step(&mut log, at(1, 100.0, 100.0));
        log.pressed(Button::Left, 10 * MS);
        step(&mut log, at(20, 105.0, 100.0));
        log.released(Button::Left, 30 * MS);
        log.pressed(Button::Right, 40 * MS);
        step(&mut log, at(50, 400.0, 1200.0));
        log.released(Button::Right, 60 * MS);
        assert_eq!(
            events(log),
            [
                Event::Click {
                    t: 10,
                    x: 0.1,
                    y: 0.1,
                    button: Button::Left
                },
                Event::Drag {
                    t: 40,
                    t1: 60,
                    x0: 0.105,
                    y0: 0.1,
                    x1: 0.4,
                    y1: 1.0,
                    button: Button::Right
                },
            ]
        );
    }

    #[test]
    fn a_drag_that_returns_to_its_start_is_still_a_drag() {
        let mut log = PointerLog::default();
        step(&mut log, at(1, 100.0, 100.0));
        log.pressed(Button::Left, 10 * MS);
        step(&mut log, at(20, 300.0, 100.0));
        step(&mut log, at(30, 100.0, 100.0));
        log.released(Button::Left, 40 * MS);
        assert!(matches!(events(log)[..], [Event::Drag { .. }]));
    }

    #[test]
    fn a_late_button_event_lands_where_the_pointer_was_then() {
        let mut log = PointerLog::default();
        step(&mut log, at(10, 100.0, 100.0));
        step(&mut log, at(50, 500.0, 100.0));
        let pressed = log.pressed(Button::Left, 20 * MS).map(|at| at.global.0);
        let released = log.released(Button::Left, 30 * MS).map(|at| at.global.0);
        assert_eq!((pressed, released), (Some(100.0), Some(100.0)));
        assert!(matches!(events(log)[..], [Event::Click { t: 20, .. }]));
    }

    #[test]
    fn a_press_on_a_hidden_pointer_takes_the_position_that_follows() {
        let mut log = PointerLog::default();
        assert_eq!(log.pressed(Button::Left, 10 * MS), None);
        let placed = step(&mut log, at(14, 200.0, 300.0));
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].1.at_ns, 10 * MS);
        log.released(Button::Left, 90 * MS);
        assert!(matches!(events(log)[..], [Event::Click { t: 10, .. }]));
    }

    #[test]
    fn presses_on_another_output_or_off_the_target_are_not_events() {
        let mut log = PointerLog::default();
        log.pressed(Button::Left, 10 * MS);
        log.released(Button::Left, 20 * MS);
        log.scrolled(0.0, 1.0, 25 * MS);
        step(&mut log, at(100, 1500.0, 10.0));
        log.pressed(Button::Left, 110 * MS);
        log.released(Button::Left, 120 * MS);
        log.scrolled(0.0, 1.0, 130 * MS);
        assert!(events(log).is_empty());
    }

    #[test]
    fn wheel_notches_add_up_until_a_turn_or_a_gap() {
        let mut log = PointerLog::default();
        step(&mut log, at(1, 500.0, 500.0));
        for (ms, dy) in [(10, 1.0), (500, 1.0), (1_900, 1.0), (2_000, -1.0)] {
            log.scrolled(0.0, dy, ms * MS);
        }
        log.scrolled(0.0, -1.0, 9_000 * MS);
        let totals: Vec<_> = events(log)
            .iter()
            .map(|event| match event {
                Event::Scroll { t, dy, .. } => (*t, *dy),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(totals, [(10, 3.0), (2_000, -1.0), (9_000, -1.0)]);
    }

    #[test]
    fn gestures_touching_a_pause_are_dropped() {
        let mut clock = CaptureClock::new(0);
        clock.pause(100 * MS);
        clock.resume(1_100 * MS);
        let mut log = PointerLog::default();
        step(&mut log, at(1, 100.0, 100.0));
        for ms in [50, 500, 1_200] {
            log.pressed(Button::Left, ms * MS);
            log.released(Button::Left, (ms + 10) * MS);
        }
        let times: Vec<_> = finish(log, &clock).0.iter().map(Event::time).collect();
        assert_eq!(times, [50, 200]);
    }

    #[test]
    fn samples_keep_to_the_rate_and_end_where_the_pointer_rests() {
        let mut log = PointerLog::default();
        for ms in 0..=1_000 {
            step(&mut log, at(ms, 100.0 + ms as f64 / 2.0, 100.0));
        }
        step(&mut log, at(5_000, 100.0, 900.0));
        let samples = finish(log, &CaptureClock::new(0)).1;
        assert!(samples.len() <= 18, "{}", samples.len());
        assert!(samples.windows(2).all(|p| p[1].t - p[0].t >= 66));
        assert_eq!(samples[samples.len() - 2].x, 0.6);
        assert!(samples[samples.len() - 2].t < 1_100);
        assert_eq!(samples[samples.len() - 1].t, 5_000);
    }

    #[test]
    fn a_still_pointer_adds_no_samples() {
        let mut log = PointerLog::default();
        for ms in 0..2_000 {
            step(&mut log, at(ms, 100.0 + (ms % 2) as f64, 100.0));
        }
        assert_eq!(finish(log, &CaptureClock::new(0)).1.len(), 1);
    }

    #[test]
    fn samples_stay_apart_across_a_pause() {
        let mut clock = CaptureClock::new(0);
        clock.pause(110 * MS);
        clock.resume(1_110 * MS);
        let mut log = PointerLog::default();
        for (ms, x) in [(0, 0.0), (100, 50.0), (500, 500.0), (1_120, 100.0)] {
            step(&mut log, at(ms, x, 0.0));
        }
        let times: Vec<_> = finish(log, &clock).1.iter().map(|s| s.t).collect();
        assert_eq!(times, [0, 100]);
    }
}
