// The click slop, scroll window and cursor thinning follow Hex (anomalyco/hex, crates/capture/src/{capture,sketch,window_log}.rs, cf8a0e942, MIT).
//! Joins buttons and wheel with the pointer's position into clicks, drags and
//! scrolls, and keeps a thinned log of where the pointer went.

use crate::capture::model::{Button, CursorSample, Event};

use super::live::PointerPosition;
use super::log::Log;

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

#[derive(Clone)]
struct Press {
    button: Button,
    at_ns: u64,
    start: Option<PointerPosition>,
    /// The farthest it has been from the start.
    wandered: f64,
}

/// With the time of everything it was made of, so that it goes when a pause
/// turns out to have begun in the middle of it.
#[derive(Clone)]
enum Gesture {
    Click {
        at: PointerPosition,
        released_ns: u64,
        button: Button,
    },
    Drag {
        from: PointerPosition,
        to: PointerPosition,
        button: Button,
    },
    /// One turn of the wheel. `collect` puts them together.
    Scroll(Turn),
}

#[derive(Clone, Copy)]
struct Turn {
    at: PointerPosition,
    dx: f64,
    dy: f64,
}

/// Turns so far, and when the last one was.
struct Scroll {
    first: Turn,
    last_ns: u64,
}

impl Scroll {
    fn goes_on_with(&self, turn: Turn, kept: Kept<'_>) -> bool {
        turn.at.at_ns.saturating_sub(self.last_ns) < SCROLL_GAP_NS
            && turn.dx * self.first.dx >= 0.0
            && turn.dy * self.first.dy >= 0.0
            && in_one_go(self.last_ns, turn.at.at_ns, kept).is_some()
    }

    fn event(&self, kept: Kept<'_>) -> Option<Event> {
        let Turn { at, dx, dy } = self.first;
        Some(Event::Scroll {
            t: kept(at.at_ns)? / MS,
            x: at.fraction.0,
            y: at.fraction.1,
            dx: dx as f32,
            dy: dy as f32,
        })
    }
}

/// Gives the capture time of what counts, in nanoseconds.
type Kept<'a> = &'a dyn Fn(u64) -> Option<u64>;

/// The capture times of two moments with no pause between them.
fn in_one_go(from_ns: u64, to_ns: u64, kept: Kept<'_>) -> Option<(u64, u64)> {
    let (from, to) = (kept(from_ns)?, kept(to_ns)?);
    (to.checked_sub(from) == to_ns.checked_sub(from_ns)).then_some((from, to))
}

#[derive(Clone, Default)]
pub(super) struct PointerLog {
    /// `None` while the pointer is off the output or hidden.
    position: Option<PointerPosition>,
    presses: Vec<Press>,
    gestures: Log<Gesture>,
    samples: Log<PointerPosition>,
    /// The newest position, not yet old enough to be a sample of its own.
    waiting: Option<PointerPosition>,
}

impl PointerLog {
    /// Everything here has to be told in order of time. Returns presses that
    /// were waiting for this position.
    pub(super) fn moved(
        &mut self,
        position: Option<PointerPosition>,
    ) -> Vec<(Button, PointerPosition)> {
        self.position = position;
        let Some(position) = position else {
            return Vec::new();
        };
        let mut placed = Vec::new();
        for press in &mut self.presses {
            match press.start {
                Some(start) => press.wandered = press.wandered.max(distance(start, position)),
                None if position.at_ns <= press.at_ns + LATE_POSITION_NS => {
                    let start = PointerPosition {
                        at_ns: press.at_ns,
                        ..position
                    };
                    press.start = Some(start);
                    placed.push((press.button, start));
                }
                None => {}
            }
        }
        self.sample(position);
        placed
    }

    fn position_at(&self, at_ns: u64) -> Option<PointerPosition> {
        self.position.map(|at| PointerPosition { at_ns, ..at })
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
        let here = self.position_at(at_ns);
        let to = here.unwrap_or(PointerPosition { at_ns, ..from });
        if from.on_target() {
            let wandered = press.wandered.max(distance(from, to));
            self.gestures.push(if wandered < CLICK_SLOP {
                Gesture::Click {
                    at: from,
                    released_ns: at_ns,
                    button,
                }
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
        self.gestures.push(Gesture::Scroll(Turn { at, dx, dy }));
    }

    /// Forgets presses under way, as when a pause or a stroke begins.
    pub(super) fn abandon_presses(&mut self) {
        self.presses.clear();
    }

    /// Starts a span with the pointer at `position`, whatever was before.
    pub(super) fn begin(&mut self, position: Option<PointerPosition>) {
        self.forget();
        self.waiting = None;
        self.position = position;
        if let Some(position) = position.filter(PointerPosition::on_target) {
            self.samples.push(position);
        }
    }

    /// Forgets where the pointer was and what is pressed, as at a pause.
    pub(super) fn forget(&mut self) {
        self.position = None;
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
        if self.is_worth_a_sample(&position) {
            self.samples.push(position);
        }
    }

    fn is_worth_a_sample(&self, position: &PointerPosition) -> bool {
        let last = self.samples.last();
        let moved = last.is_none_or(|last| distance(*last, *position) >= MIN_MOVE);
        moved && position.on_target()
    }

    fn events(&self, kept: Kept<'_>) -> Vec<Event> {
        let mut events = Vec::new();
        let mut scroll: Option<Scroll> = None;
        for gesture in self.gestures.iter() {
            if let Gesture::Scroll(turn) = *gesture {
                if let Some(scroll) = &mut scroll
                    && scroll.goes_on_with(turn, kept)
                {
                    scroll.last_ns = turn.at.at_ns;
                    scroll.first.dx += turn.dx;
                    scroll.first.dy += turn.dy;
                    continue;
                }
                let next = Scroll {
                    first: turn,
                    last_ns: turn.at.at_ns,
                };
                events.extend(scroll.replace(next).and_then(|scroll| scroll.event(kept)));
            } else {
                events.extend(scroll.take().and_then(|scroll| scroll.event(kept)));
                events.extend(gesture.event(kept));
            }
        }
        events.extend(scroll.and_then(|scroll| scroll.event(kept)));
        events
    }

    pub(super) fn collect(&self, kept: Kept<'_>) -> (Vec<Event>, Vec<CursorSample>) {
        let resting = self.waiting.zip(self.samples.last()).map(|(rest, last)| {
            let at_ns = rest.at_ns.max(last.at_ns + SAMPLE_NS);
            PointerPosition { at_ns, ..rest }
        });
        let resting = resting.filter(|rest| self.is_worth_a_sample(rest));
        let events = self.events(kept);
        let mut samples: Vec<CursorSample> = Vec::new();
        let mut last_ns = None;
        for sample in self.samples.iter().chain(&resting) {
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
    fn event(&self, kept: Kept<'_>) -> Option<Event> {
        match *self {
            Self::Click {
                at,
                released_ns,
                button,
            } => Some(Event::Click {
                t: in_one_go(at.at_ns, released_ns, kept)?.0 / MS,
                x: at.fraction.0,
                y: at.fraction.1,
                button,
            }),
            Self::Drag { from, to, button } => {
                let (t, t1) = in_one_go(from.at_ns, to.at_ns, kept)?;
                Some(Event::Drag {
                    t: t / MS,
                    t1: t1 / MS,
                    x0: from.fraction.0,
                    y0: from.fraction.1,
                    x1: to.fraction.0.clamp(0.0, 1.0),
                    y1: to.fraction.1.clamp(0.0, 1.0),
                    button,
                })
            }
            Self::Scroll(_) => None,
        }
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
        log.moved(Some(to))
    }

    fn finish(log: PointerLog, clock: &CaptureClock) -> (Vec<Event>, Vec<CursorSample>) {
        log.collect(&|at_ns| clock.at_ns(at_ns))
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

    fn before(end_ms: u64) -> impl Fn(u64) -> Option<u64> {
        move |at_ns| (at_ns < end_ms * MS).then_some(at_ns)
    }

    #[test]
    fn a_scroll_keeps_only_the_turns_from_before_a_pause() {
        let mut log = PointerLog::default();
        step(&mut log, at(1, 500.0, 500.0));
        for ms in [100, 200, 300, 400] {
            log.scrolled(0.0, 1.0, ms * MS);
        }
        let turns = |events: Vec<Event>| -> Vec<(u64, f32)> {
            let turns = events.iter().map(|event| match event {
                Event::Scroll { t, dy, .. } => (*t, *dy),
                _ => unreachable!(),
            });
            turns.collect()
        };
        assert_eq!(turns(log.collect(&before(250)).0), [(100, 2.0)]);
        // One pause in the middle makes two of it.
        let mut clock = CaptureClock::new(0);
        clock.pause(210 * MS);
        clock.resume(290 * MS);
        assert_eq!(turns(finish(log, &clock).0), [(100, 2.0), (220, 2.0)]);
    }

    /// The position came at 120 ms and the button up at 130 ms.
    #[test]
    fn a_click_goes_when_a_pause_began_before_all_of_it_was_there() {
        let mut log = PointerLog::default();
        log.pressed(Button::Left, 100 * MS);
        step(&mut log, at(120, 200.0, 300.0));
        log.released(Button::Left, 130 * MS);
        for (end_ms, clicks) in [(110, 0), (125, 0), (140, 1)] {
            assert_eq!(log.collect(&before(end_ms)).0.len(), clicks, "{end_ms}");
        }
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
