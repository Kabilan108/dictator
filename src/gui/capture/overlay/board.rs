//! What has been drawn: the stroke under way, the ones still on screen and
//! all of them as data. Undo and clear take strokes out of both.
//!
//! Points are local points and times are seconds of `CLOCK_MONOTONIC`, which
//! an `f64` holds to the nanosecond for years of uptime.

use crate::capture::clock::CaptureClock;
use crate::capture::model::{InkColor, Stroke, StrokePoint, Tool};

use super::geometry::Area;
use super::ink::{Fading, Pen};

/// An arrow or rectangle smaller than this was a slip, not a mark.
const SMALLEST_SHAPE: f32 = 8.0;
/// The least a held key has to move to leave ink: holding it still is not a
/// dot, but clicking with the pen is.
const SMALLEST_LINE: f32 = 3.0;
/// How long a pin takes to settle where it was dropped.
pub(super) const LANDING: f64 = 0.22;

pub(super) fn seconds(ns: u64) -> f64 {
    ns as f64 / 1e9
}

fn nanoseconds(seconds: f64) -> u64 {
    (seconds * 1e9).round() as u64
}

/// One stroke as it is drawn.
#[derive(Clone, Debug)]
pub(super) struct Drawn {
    pub(super) id: u64,
    pub(super) tool: Tool,
    pub(super) color: InkColor,
    pub(super) from: [f32; 2],
    pub(super) to: [f32; 2],
    /// The number a pin has.
    pub(super) pin: Option<u32>,
    pub(super) ink: Option<super::marks::InkPaint>,
    pub(super) ended: Option<f64>,
    pen: Option<Pen>,
    began: f64,
    /// Drawn with the button rather than the held key.
    clicked: bool,
}

impl Drawn {
    fn counts(&self) -> bool {
        let across = (self.to[0] - self.from[0]).hypot(self.to[1] - self.from[1]);
        match self.tool {
            Tool::Pen => {
                self.clicked
                    || self
                        .pen
                        .as_ref()
                        .is_some_and(|pen| pen.length() >= SMALLEST_LINE)
            }
            Tool::Arrow | Tool::Rectangle => across >= SMALLEST_SHAPE,
            Tool::Pin => true,
        }
    }

    /// The stroke in capture time and fractions of the target. Points outside
    /// the recording or inside a pause are left out; `None` if none are left.
    fn data(&self, area: &Area, clock: &CaptureClock) -> Option<Stroke> {
        let place = |at: [f32; 2], t: u64| {
            let [x, y] = area.fraction(at);
            StrokePoint { t, x, y }
        };
        let recorded = |t: f64| clock.at_ms(nanoseconds(t));
        // A pause that cuts a shape short is where its last moment was
        // recorded; the capture clock stands still there.
        let end = clock.elapsed_ms(nanoseconds(self.ended.unwrap_or(self.began)));
        let points: Vec<StrokePoint> = match &self.pen {
            Some(pen) => pen
                .drawn()
                .filter_map(|(at, t)| Some(place(at, recorded(t)?)))
                .collect(),
            None => {
                let began = recorded(self.began)?;
                if self.tool == Tool::Pin {
                    vec![place(self.to, end)]
                } else {
                    vec![place(self.from, began), place(self.to, end)]
                }
            }
        };
        Some(Stroke {
            t0: points.first()?.t,
            t1: points.last()?.t,
            tool: self.tool,
            color: self.color,
            pin: self.pin,
            points,
        })
    }
}

/// What a change on screen means for the data.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Change {
    Added(u64, Stroke),
    Removed(Vec<u64>),
}

#[derive(Debug, Default)]
pub(super) struct Board {
    pub(super) tool: Tool,
    pub(super) color: InkColor,
    live: Option<Drawn>,
    done: Vec<Drawn>,
    fading: Fading,
    data: Vec<(u64, Stroke)>,
    next_id: u64,
}

impl Board {
    /// Finished ink stays for `hold` seconds before it fades.
    pub(super) fn new(hold: f64) -> Self {
        Self {
            fading: Fading::new(hold),
            ..Self::default()
        }
    }

    pub(super) fn live(&self) -> Option<&Drawn> {
        self.live.as_ref()
    }

    /// The strokes on screen, oldest first, with their opacity.
    pub(super) fn visible(&self, now: f64) -> impl Iterator<Item = (&Drawn, f32)> {
        self.done
            .iter()
            .chain(&self.live)
            .map(move |drawn| (drawn, self.fading.opacity(drawn.id, now)))
            .filter(|(_, opacity)| *opacity > 0.0)
    }

    pub(super) fn strokes(&self) -> Vec<Stroke> {
        self.data.iter().map(|(_, stroke)| stroke.clone()).collect()
    }

    /// The number the next pin gets: one past the highest still in the data,
    /// so undoing a pin gives its number back.
    pub(super) fn next_pin(&self) -> u32 {
        let highest = self.data.iter().filter_map(|(_, stroke)| stroke.pin).max();
        highest.unwrap_or(0) + 1
    }

    pub(super) fn begin(&mut self, at: [f32; 2], now: f64, clicked: bool) {
        self.next_id += 1;
        let id = self.next_id;
        let pen = (self.tool == Tool::Pen).then(|| {
            let mut pen = Pen::new();
            pen.add(at, now);
            pen
        });
        let mut drawn = Drawn {
            id,
            tool: self.tool,
            color: self.color,
            from: at,
            to: at,
            pin: (self.tool == Tool::Pin).then(|| self.next_pin()),
            ink: None,
            ended: None,
            pen,
            began: now,
            clicked,
        };
        drawn.paint(false);
        self.live = Some(drawn);
        self.fading.pen_down(id, now);
    }

    pub(super) fn drag(&mut self, at: [f32; 2], now: f64) {
        if let Some(live) = &mut self.live {
            live.to = at;
            if let Some(pen) = &mut live.pen {
                pen.add(at, now);
            }
            live.paint(false);
        }
    }

    /// The pen lifted. Slips are dropped; so is a stroke with no moment in
    /// the recording, though it still fades on screen.
    pub(super) fn lift(&mut self, now: f64, area: &Area, clock: &CaptureClock) -> Option<Change> {
        let mut live = self.live.take()?;
        if !live.counts() {
            self.fading.remove(live.id);
            self.fading.pen_up(now);
            return None;
        }
        live.ended = Some(now);
        if let Some(pen) = &mut live.pen {
            pen.finish();
        }
        live.paint(true);
        self.fading.pen_up(now);
        let id = live.id;
        let data = live.data(area, clock);
        self.done.push(live);
        let stroke = data?;
        self.data.push((id, stroke.clone()));
        Some(Change::Added(id, stroke))
    }

    /// The colour of what is drawn next, and of a shape still under way.
    pub(super) fn recolor(&mut self, color: InkColor) {
        self.color = color;
        if let Some(live) = &mut self.live {
            live.color = color;
        }
    }

    /// Drops the stroke under way as if it never began.
    pub(super) fn abandon(&mut self, now: f64) {
        if let Some(live) = self.live.take() {
            self.fading.remove(live.id);
            self.fading.pen_up(now);
        }
    }

    /// Takes back the stroke under way, or else the newest one, even after it
    /// has faded.
    pub(super) fn undo(&mut self, now: f64) -> Option<Change> {
        if self.live.as_ref().is_some_and(Drawn::counts) {
            self.abandon(now);
            return None;
        }
        let (id, _) = self.data.pop()?;
        self.done.retain(|drawn| drawn.id != id);
        self.fading.remove(id);
        Some(Change::Removed(vec![id]))
    }

    /// Takes back every stroke on screen. Ink that has already faded was not
    /// what the user is looking at, so it stays in the data.
    pub(super) fn clear(&mut self, now: f64) -> Option<Change> {
        self.abandon(now);
        self.advance(now);
        let on_screen: Vec<u64> = self.done.iter().map(|drawn| drawn.id).collect();
        self.done.clear();
        for &id in &on_screen {
            self.fading.remove(id);
        }
        let before = self.data.len();
        let mut removed = Vec::new();
        self.data.retain(|(id, _)| {
            let gone = on_screen.contains(id);
            if gone {
                removed.push(*id);
            }
            !gone
        });
        (self.data.len() < before).then_some(Change::Removed(removed))
    }

    pub(super) fn advance(&mut self, now: f64) {
        self.fading.advance(now);
        let fading = &self.fading;
        self.done
            .retain(|drawn| fading.opacity(drawn.id, now) > 0.0);
    }

    /// Whether something on screen changes by itself.
    pub(super) fn moving(&self, now: f64) -> bool {
        let landing = |drawn: &Drawn| {
            drawn.tool == Tool::Pin && drawn.ended.is_some_and(|at| now - at < LANDING)
        };
        self.fading.moving() || self.done.iter().any(landing)
    }

    /// When ink that rests now starts to fade.
    pub(super) fn deadline(&self) -> Option<f64> {
        self.fading.deadline()
    }

    /// Fades everything at once, for the end of a recording.
    pub(super) fn wipe(&mut self) {
        self.live = None;
        self.done.clear();
        self.fading.clear();
    }
}

impl Drawn {
    fn paint(&mut self, finished: bool) {
        if let Some(pen) = &mut self.pen {
            let ink = self
                .ink
                .get_or_insert_with(|| super::marks::InkPaint::new(self.color));
            ink.add(&pen.freeze());
            ink.set_tail(&pen.tail(finished));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::model::{Rect, Target};

    /// The recording started ten seconds after boot.
    const START: f64 = 10.0;

    fn setup() -> (Board, Area, CaptureClock) {
        let frame = Rect {
            x: 100.0,
            y: 50.0,
            width: 400.0,
            height: 200.0,
        };
        let output = Rect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let target = Target {
            frame,
            scale: 1.0,
            ..Target::default()
        };
        (
            Board::new(0.65),
            Area::new(&target, output),
            CaptureClock::new(nanoseconds(START)),
        )
    }

    /// Draws from `a` to `b` over 100 ms from `at` seconds into the recording.
    fn stroke(
        board: &mut Board,
        area: &Area,
        clock: &CaptureClock,
        at: f64,
        a: [f32; 2],
        b: [f32; 2],
    ) -> Option<Change> {
        let start = START + at;
        board.begin(a, start, true);
        for k in 1..=10 {
            let u = k as f32 / 10.0;
            let point = [a[0] + (b[0] - a[0]) * u, a[1] + (b[1] - a[1]) * u];
            board.drag(point, start + f64::from(k) * 0.01);
        }
        board.lift(start + 0.1, area, clock)
    }

    fn added(change: Option<Change>) -> Stroke {
        match change {
            Some(Change::Added(_, stroke)) => stroke,
            other => panic!("expected a stroke, got {other:?}"),
        }
    }

    #[test]
    fn a_pen_stroke_keeps_its_path_in_fractions_and_capture_time() {
        let (mut board, area, clock) = setup();
        board.color = InkColor::Green;
        let stroke = added(stroke(
            &mut board,
            &area,
            &clock,
            2.0,
            [40.0, 100.0],
            [360.0, 100.0],
        ));
        assert_eq!((stroke.t0, stroke.t1), (2_000, 2_100));
        assert_eq!((stroke.tool, stroke.color), (Tool::Pen, InkColor::Green));
        assert!(stroke.points.len() >= 10);
        let (first, last) = (stroke.points[0], stroke.points[stroke.points.len() - 1]);
        assert!((first.x - 0.1).abs() < 1e-4 && (last.x - 0.9).abs() < 1e-4);
        assert!(stroke.points.iter().all(|p| (p.y - 0.5).abs() < 1e-4));
        assert!(stroke.points.windows(2).all(|p| p[0].t <= p[1].t));
        assert_eq!(board.strokes(), [stroke]);
    }

    #[test]
    fn shapes_keep_their_two_ends_and_a_pin_its_point() {
        let (mut board, area, clock) = setup();
        for tool in [Tool::Arrow, Tool::Rectangle] {
            board.tool = tool;
            let stroke = added(stroke(
                &mut board,
                &area,
                &clock,
                1.0,
                [0.0, 0.0],
                [200.0, 200.0],
            ));
            let ends: Vec<_> = stroke.points.iter().map(|p| (p.t, p.x, p.y)).collect();
            assert_eq!(ends, [(1_000, 0.0, 0.0), (1_100, 0.5, 1.0)], "{tool:?}");
            assert_eq!(stroke.pin, None);
        }
        board.tool = Tool::Pin;
        let pin = added(stroke(
            &mut board,
            &area,
            &clock,
            3.0,
            [100.0, 100.0],
            [100.0, 100.0],
        ));
        assert_eq!((pin.points.len(), pin.pin), (1, Some(1)));
        assert_eq!((pin.t0, pin.points[0].x), (3_100, 0.25));
    }

    fn pin(board: &mut Board, area: &Area, clock: &CaptureClock, at: f64) -> u32 {
        board.tool = Tool::Pin;
        added(stroke(board, area, clock, at, [9.0, 9.0], [9.0, 9.0]))
            .pin
            .unwrap()
    }

    #[test]
    fn pins_count_on_after_they_fade_and_an_undone_number_comes_back() {
        let (mut board, area, clock) = setup();
        assert_eq!(pin(&mut board, &area, &clock, 1.0), 1);
        board.advance(START + 60.0);
        assert_eq!(board.visible(START + 60.0).count(), 0);
        assert_eq!(pin(&mut board, &area, &clock, 61.0), 2);
        board.undo(START + 61.2);
        assert_eq!(pin(&mut board, &area, &clock, 62.0), 2);
    }

    #[test]
    fn undo_takes_the_newest_stroke_from_the_screen_and_the_data() {
        let (mut board, area, clock) = setup();
        let ends = ([10.0, 10.0], [90.0, 90.0]);
        stroke(&mut board, &area, &clock, 1.0, ends.0, ends.1);
        let kept = board.strokes();
        let Some(Change::Added(id, _)) = stroke(&mut board, &area, &clock, 1.2, ends.0, ends.1)
        else {
            panic!("no stroke");
        };
        let now = START + 1.4;
        assert_eq!(board.visible(now).count(), 2);
        assert_eq!(board.undo(now), Some(Change::Removed(vec![id])));
        assert_eq!(board.visible(now).count(), 1);
        assert_eq!(board.strokes(), kept);
    }

    #[test]
    fn undo_in_the_middle_of_a_stroke_drops_only_that_stroke() {
        let (mut board, area, clock) = setup();
        stroke(&mut board, &area, &clock, 1.0, [10.0, 10.0], [90.0, 90.0]);
        board.begin([0.0, 0.0], START + 2.0, false);
        board.drag([50.0, 50.0], START + 2.1);
        assert_eq!(board.undo(START + 2.2), None);
        assert!(board.live().is_none());
        assert_eq!(board.strokes().len(), 1);
    }

    #[test]
    fn clear_takes_what_is_on_screen_and_leaves_what_had_faded() {
        let (mut board, area, clock) = setup();
        let ends = ([10.0, 10.0], [90.0, 90.0]);
        stroke(&mut board, &area, &clock, 1.0, ends.0, ends.1);
        let faded = board.strokes();
        board.advance(START + 10.0);
        stroke(&mut board, &area, &clock, 10.0, ends.0, ends.1);
        stroke(&mut board, &area, &clock, 10.3, ends.0, ends.1);
        let Some(Change::Removed(ids)) = board.clear(START + 10.5) else {
            panic!("nothing cleared");
        };
        assert_eq!(ids.len(), 2);
        assert_eq!(board.visible(START + 10.5).count(), 0);
        assert_eq!(board.strokes(), faded);
        assert_eq!(board.clear(START + 10.6), None);
    }

    #[test]
    fn slips_leave_nothing() {
        let (mut board, area, clock) = setup();
        board.tool = Tool::Arrow;
        let still = [20.0, 20.0];
        assert_eq!(stroke(&mut board, &area, &clock, 1.0, still, still), None);
        board.tool = Tool::Pen;
        board.begin(still, START + 2.0, false);
        assert_eq!(board.lift(START + 2.4, &area, &clock), None);
        assert!(board.strokes().is_empty());
        assert_eq!(board.visible(START + 2.4).count(), 0);
        added(stroke(&mut board, &area, &clock, 3.0, still, still));
    }

    #[test]
    fn shapes_and_pins_cut_by_a_pause_end_at_the_pause() {
        for (tool, times) in [
            (Tool::Arrow, vec![1_000, 1_250]),
            (Tool::Rectangle, vec![1_000, 1_250]),
            (Tool::Pin, vec![1_250]),
        ] {
            let (mut board, area, mut clock) = setup();
            // An earlier pause must not count.
            clock.pause(nanoseconds(START + 0.2));
            clock.resume(nanoseconds(START + 0.7));
            board.tool = tool;
            board.begin([10.0, 10.0], START + 1.5, true);
            board.drag([200.0, 100.0], START + 1.7);
            clock.pause(nanoseconds(START + 1.75));
            let cut = added(board.lift(START + 1.76, &area, &clock));
            let points: Vec<u64> = cut.points.iter().map(|point| point.t).collect();
            assert_eq!(points, times, "{tool:?}");
            assert_eq!((cut.t0, cut.t1), (times[0], times[times.len() - 1]));
            assert_eq!(cut.points[times.len() - 1].x, 0.5);
        }
    }

    #[test]
    fn a_stroke_cut_by_a_pause_keeps_what_was_recorded() {
        let (mut board, area, mut clock) = setup();
        board.begin([0.0, 100.0], START + 1.0, true);
        for k in 1..=20 {
            board.drag([k as f32 * 10.0, 100.0], START + 1.0 + f64::from(k) * 0.01);
        }
        clock.pause(nanoseconds(START + 1.1));
        let cut = added(board.lift(START + 1.2, &area, &clock));
        assert_eq!(cut.t0, 1_000);
        assert!(cut.t1 < 1_100, "{}", cut.t1);

        board.begin([0.0, 0.0], START + 1.3, true);
        board.drag([90.0, 90.0], START + 1.4);
        assert_eq!(board.lift(START + 1.5, &area, &clock), None);
        assert_eq!(board.strokes(), [cut]);
    }
}
