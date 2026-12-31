//! Ported from Scrawl `Sources/ScrawlKit/Ink.swift`, kitlangton/scrawl (MIT; see `LICENSE`).
//!
//! The pen: smoothing, width, geometry and when strokes fade. Plain values
//! with the time passed in; `marks` draws them. Points are local points and
//! times are seconds.
//!
//! Unlike Scrawl, strokes hold for as long as the settings say, and the live tip
//! runs on to the pointer itself, because a resting mouse sends no more
//! events to bring the filtered line up to it.

pub(super) const FADE: f64 = 0.65;

fn distance(a: [f32; 2], b: [f32; 2]) -> f32 {
    (b[0] - a[0]).hypot(b[1] - a[1])
}

/// One-euro filter (Casiez, Roussel and Vogel, CHI 2012) on points: a
/// low-pass whose cutoff rises with speed, so slow lines lose their jitter
/// while fast ones do not lag. One cutoff from the 2D speed serves both axes,
/// so a straight line stays straight.
#[derive(Clone, Debug)]
struct OneEuro {
    min_cutoff: f64,
    beta: f64,
    derivative_cutoff: f64,
    last: Option<([f64; 2], f64)>,
    velocity: [f64; 2],
}

impl OneEuro {
    fn new(min_cutoff: f64, beta: f64) -> Self {
        Self {
            min_cutoff,
            beta,
            derivative_cutoff: 1.0,
            last: None,
            velocity: [0.0; 2],
        }
    }

    fn alpha(cutoff: f64, dt: f64) -> f64 {
        1.0 / (1.0 + 1.0 / (std::f64::consts::TAU * cutoff) / dt)
    }

    fn filter(&mut self, point: [f32; 2], t: f64) -> [f32; 2] {
        let raw = [f64::from(point[0]), f64::from(point[1])];
        let Some((value, time)) = self.last else {
            self.last = Some((raw, t));
            return point;
        };
        let dt = (t - time).max(0.001);
        let d = Self::alpha(self.derivative_cutoff, dt);
        for axis in 0..2 {
            self.velocity[axis] += d * ((raw[axis] - value[axis]) / dt - self.velocity[axis]);
        }
        let speed = self.velocity[0].hypot(self.velocity[1]);
        let a = Self::alpha(self.min_cutoff + self.beta * speed, dt);
        let next = [
            value[0] + a * (raw[0] - value[0]),
            value[1] + a * (raw[1] - value[1]),
        ];
        self.last = Some((next, t));
        [next[0] as f32, next[1] as f32]
    }
}

/// A point of a stroke as recorded: its filtered position, when, and the
/// line's width there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Sample {
    pub(super) at: [f32; 2],
    pub(super) time: f64,
    pub(super) width: f32,
}

/// The line's width when drawn slowly.
pub(super) const MAX_WIDTH: f32 = 4.6;
/// How much thinner a fast line gets: 0.45 makes it 55 % of [`MAX_WIDTH`].
const THINNING: f32 = 0.45;
/// Points a second at which a line is thinnest.
const FAST: f64 = 1600.0;
const MIN_SPACING: f32 = 0.4;

fn width_at(speed: f64) -> f32 {
    let t = (speed / FAST).clamp(0.0, 1.0) as f32;
    MAX_WIDTH * (1.0 - THINNING * t * t * (3.0 - 2.0 * t))
}

/// Turns pointer positions into a stroke's samples: filtered, spaced at least
/// [`MIN_SPACING`] apart, thinner the faster the pointer goes.
#[derive(Clone, Debug)]
struct Nib {
    filter: OneEuro,
    speed: f64,
    last: Option<Sample>,
}

impl Nib {
    fn new() -> Self {
        Self {
            filter: OneEuro::new(3.0, 0.03),
            speed: 0.0,
            last: None,
        }
    }

    fn add(&mut self, point: [f32; 2], t: f64) -> Option<Sample> {
        let filtered = self.filter.filter(point, t);
        self.lay(filtered, t)
    }

    fn lay(&mut self, at: [f32; 2], time: f64) -> Option<Sample> {
        if let Some(last) = self.last {
            let moved = distance(last.at, at);
            if moved < MIN_SPACING {
                return None;
            }
            let dt = (time - last.time).max(0.001);
            self.speed += (1.0 - (-dt / 0.04).exp()) * (f64::from(moved) / dt - self.speed);
        }
        let sample = Sample {
            at,
            time,
            width: width_at(self.speed),
        };
        self.last = Some(sample);
        Some(sample)
    }
}

/// A point of a stroke's drawn outline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Disc {
    pub(super) at: [f32; 2],
    pub(super) radius: f32,
}

const TAPER: f32 = 10.0;
/// The width at the very tip of a taper, as a fraction of the full width.
const TAPER_TIP: f32 = 0.35;
/// About one curve point for this much length.
const STEP: f32 = 1.5;

/// A pen stroke as it grows: a centripetal Catmull-Rom curve through its
/// samples. The start tapers in, and the end tapers once the pen lifts.
///
/// Behind the tip, samples also get a centred smoothing, which takes out
/// jitter without the lag a stronger filter on the input would add.
///
/// A segment is final once its smoothing cannot change and it is a taper's
/// length from the end. [`Pen::freeze`] hands each one out once, so only the
/// last few points are drawn again on each move.
#[derive(Clone, Debug)]
pub(super) struct Pen {
    nib: Nib,
    samples: Vec<Sample>,
    lengths: Vec<f32>,
    frozen: usize,
    pointer: Option<([f32; 2], f64)>,
}

impl Pen {
    pub(super) fn new() -> Self {
        Self {
            nib: Nib::new(),
            samples: Vec::new(),
            lengths: Vec::new(),
            frozen: 0,
            pointer: None,
        }
    }

    pub(super) fn add(&mut self, point: [f32; 2], t: f64) {
        self.pointer = Some((point, t));
        if let Some(sample) = self.nib.add(point, t) {
            self.push(sample);
        }
    }

    /// The pen lifted: the stroke ends exactly where the pointer is.
    pub(super) fn finish(&mut self) {
        if let Some((point, t)) = self.pointer
            && let Some(sample) = self.nib.lay(point, t)
        {
            self.push(sample);
        }
    }

    fn push(&mut self, sample: Sample) {
        let step = self
            .samples
            .last()
            .map_or(0.0, |last| distance(last.at, sample.at));
        self.lengths.push(self.length() + step);
        self.samples.push(sample);
    }

    pub(super) fn length(&self) -> f32 {
        self.lengths.last().copied().unwrap_or_default()
    }

    /// The samples as drawn, for the bundle.
    pub(super) fn drawn(&self) -> impl Iterator<Item = ([f32; 2], f64)> + '_ {
        let count = self.samples.len();
        (0..count).map(move |k| {
            let at = smoothed(k, count, |k| self.samples[k].at);
            (at, self.samples[k].time)
        })
    }

    /// The outline of the segments that just became final, from the first
    /// one's start.
    pub(super) fn freeze(&mut self) -> Vec<Disc> {
        let mut out = Vec::new();
        // Segment i reads smoothed samples up to i + 2, final once two more
        // samples follow them.
        while self.frozen + 4 < self.samples.len()
            && self.length() - self.lengths[self.frozen + 1] >= TAPER
        {
            self.segment(self.frozen, &self.samples, &self.lengths, None, &mut out);
            self.frozen += 1;
        }
        out
    }

    /// The outline after the frozen segments: while drawing, on to the
    /// pointer; once `finished`, with the end tapered.
    pub(super) fn tail(&self, finished: bool) -> Vec<Disc> {
        let mut samples = Vec::new();
        let mut lengths = Vec::new();
        if !finished
            && let Some((pointer, time)) = self.pointer
            && let Some(last) = self.samples.last()
        {
            let gap = distance(last.at, pointer);
            if gap >= MIN_SPACING {
                samples.clone_from(&self.samples);
                lengths.clone_from(&self.lengths);
                samples.push(Sample {
                    at: pointer,
                    time,
                    width: last.width,
                });
                lengths.push(self.length() + gap);
            }
        }
        let (samples, lengths) = if samples.is_empty() {
            (&self.samples, &self.lengths)
        } else {
            (&samples, &lengths)
        };
        match samples.as_slice() {
            [] => Vec::new(),
            [only] => vec![Disc {
                at: only.at,
                radius: only.width / 2.0 * 0.8,
            }],
            _ => {
                let total = finished.then(|| self.length());
                let mut out = Vec::new();
                for i in self.frozen..samples.len() - 1 {
                    self.segment(i, samples, lengths, total, &mut out);
                }
                out
            }
        }
    }

    fn segment(
        &self,
        i: usize,
        samples: &[Sample],
        lengths: &[f32],
        total: Option<f32>,
        out: &mut Vec<Disc>,
    ) {
        let count = samples.len();
        let point = |k: usize| smoothed(k, count, |k| samples[k].at);
        let past = |a: [f32; 2], b: [f32; 2]| [2.0 * a[0] - b[0], 2.0 * a[1] - b[1]];
        let (p1, p2) = (point(i), point(i + 1));
        // Past its ends the curve goes on straight.
        let p0 = if i > 0 { point(i - 1) } else { past(p1, p2) };
        let p3 = if i + 2 < count {
            point(i + 2)
        } else {
            past(p2, p1)
        };
        let steps = ((distance(p1, p2) / STEP).ceil() as usize).clamp(1, 12);
        let (a, b) = (samples[i].width, samples[i + 1].width);
        let (from, to) = (lengths[i], lengths[i + 1]);
        for k in usize::from(!out.is_empty())..=steps {
            let u = k as f32 / steps as f32;
            out.push(Disc {
                at: catmull_rom(p0, p1, p2, p3, u),
                radius: (a + (b - a) * u) / 2.0 * taper(from + (to - from) * u, total),
            });
        }
    }
}

/// Sample `k` after a centred 1-2-3-2-1 smoothing, narrower near the ends,
/// which stay exactly where they were.
fn smoothed(k: usize, count: usize, point: impl Fn(usize) -> [f32; 2]) -> [f32; 2] {
    let reach = k.min(count - 1 - k).min(2);
    let weights: &[f32] = match reach {
        0 => return point(k),
        1 => &[1.0, 2.0, 1.0],
        _ => &[1.0, 2.0, 3.0, 2.0, 1.0],
    };
    let mut sum = [0.0; 2];
    for (offset, weight) in weights.iter().enumerate() {
        let p = point(k + offset - reach);
        sum[0] += p[0] * weight;
        sum[1] += p[1] * weight;
    }
    let total: f32 = weights.iter().sum();
    [sum[0] / total, sum[1] / total]
}

fn taper(along: f32, total: Option<f32>) -> f32 {
    let ramp = |distance: f32| {
        let x = (distance / TAPER).clamp(0.0, 1.0);
        TAPER_TIP + (1.0 - TAPER_TIP) * (1.0 - (1.0 - x) * (1.0 - x))
    };
    let start = ramp(along);
    total.map_or(start, |total| start.min(ramp(total - along)))
}

/// Centripetal Catmull-Rom (Barry and Goldman's form) from `p1` at `u` 0 to
/// `p2` at 1: no cusps or loops where points bunch up or spread out.
fn catmull_rom(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2], u: f32) -> [f32; 2] {
    let knot = |a: [f32; 2], b: [f32; 2]| distance(a, b).sqrt().max(1e-4);
    let mix = |a: [f32; 2], b: [f32; 2], from: f32, to: f32, t: f32| {
        let w = (t - from) / (to - from);
        [a[0] + (b[0] - a[0]) * w, a[1] + (b[1] - a[1]) * w]
    };
    let t1 = knot(p0, p1);
    let t2 = t1 + knot(p1, p2);
    let t3 = t2 + knot(p2, p3);
    let t = t1 + (t2 - t1) * u;
    let a1 = mix(p0, p1, 0.0, t1, t);
    let a2 = mix(p1, p2, t1, t2, t);
    let a3 = mix(p2, p3, t2, t3, t);
    let b1 = mix(a1, a2, 0.0, t2, t);
    let b2 = mix(a2, a3, t1, t3, t);
    mix(b1, b2, t1, t2, t)
}

/// When strokes fade. A stroke stays until `hold` seconds after the pen last
/// lifted, then fades over [`FADE`]. Strokes drawn in quick succession are one
/// group: putting the pen down again before it starts to fade holds them all.
#[derive(Clone, Debug, Default)]
pub(super) struct Fading {
    hold: f64,
    held: Vec<u64>,
    /// When `held` starts to fade; `None` while the pen is down.
    fade_at: Option<f64>,
    groups: Vec<(Vec<u64>, f64)>,
    pen_is_down: bool,
}

impl Fading {
    pub(super) fn new(hold: f64) -> Self {
        Self {
            hold,
            ..Self::default()
        }
    }

    /// Forgets every stroke.
    pub(super) fn clear(&mut self) {
        *self = Self::new(self.hold);
    }

    pub(super) fn pen_down(&mut self, stroke: u64, now: f64) {
        self.advance(now);
        self.held.push(stroke);
        self.pen_is_down = true;
        self.fade_at = None;
    }

    pub(super) fn pen_up(&mut self, now: f64) {
        self.pen_is_down = false;
        self.fade_at = (!self.held.is_empty()).then_some(now + self.hold);
    }

    /// Moves a group whose time has come on to fading, and forgets the ones
    /// that are gone.
    pub(super) fn advance(&mut self, now: f64) {
        if let Some(start) = self.fade_at
            && start <= now
        {
            self.groups.push((std::mem::take(&mut self.held), start));
            self.fade_at = None;
        }
        self.groups.retain(|(_, start)| start + FADE > now);
    }

    pub(super) fn remove(&mut self, stroke: u64) {
        self.held.retain(|&id| id != stroke);
        for (strokes, _) in &mut self.groups {
            strokes.retain(|&id| id != stroke);
        }
        self.groups.retain(|(strokes, _)| !strokes.is_empty());
        if self.held.is_empty() {
            self.fade_at = None;
        }
    }

    /// 1 while held, easing to 0 as its group fades, 0 once gone.
    pub(super) fn opacity(&self, stroke: u64, now: f64) -> f32 {
        let start = if self.held.contains(&stroke) {
            match self.fade_at {
                Some(start) => start,
                None => return 1.0,
            }
        } else {
            match self.groups.iter().find(|(ids, _)| ids.contains(&stroke)) {
                Some((_, start)) => *start,
                None => return 0.0,
            }
        };
        let left = 1.0 - ((now - start) / FADE).clamp(0.0, 1.0) as f32;
        left * left
    }

    pub(super) fn moving(&self) -> bool {
        !self.groups.is_empty()
    }

    /// When a held group starts to fade.
    pub(super) fn deadline(&self) -> Option<f64> {
        self.fade_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: f64 = 0.65;

    /// A pen drawn through `points`, `dt` seconds apart.
    fn drawn(points: impl IntoIterator<Item = [f32; 2]>, dt: f64) -> Pen {
        let mut pen = Pen::new();
        for (k, point) in points.into_iter().enumerate() {
            pen.add(point, k as f64 * dt);
        }
        pen.finish();
        pen
    }

    fn line(length: f32, count: usize) -> impl Iterator<Item = [f32; 2]> {
        (0..count).map(move |k| [k as f32 / (count - 1) as f32 * length, 0.0])
    }

    #[test]
    fn a_shaky_slow_line_comes_out_smoother() {
        let shaky = (0..200).map(|k| [k as f32 * 0.8, if k % 2 == 0 { 1.0 } else { -1.0 }]);
        let pen = drawn(shaky, 0.008);
        let off = pen
            .tail(true)
            .iter()
            .skip(20)
            .rev()
            .skip(20)
            .map(|disc| disc.at[1].abs())
            .fold(0.0, f32::max);
        assert!(off < 0.2, "still {off} off the line");
    }

    #[test]
    fn a_diagonal_stays_straight_through_the_filter() {
        let diagonal = (0..60).map(|k| [k as f32 * 7.0, k as f32 * 3.5]);
        for disc in drawn(diagonal, 0.004).tail(true) {
            assert!((disc.at[1] - disc.at[0] / 2.0).abs() < 0.05, "{disc:?}");
        }
    }

    #[test]
    fn a_stroke_starts_and_ends_where_the_pointer_did() {
        let pen = drawn(line(300.0, 30), 0.004);
        let outline = pen.tail(true);
        assert_eq!(outline[0].at, [0.0, 0.0]);
        let end = outline[outline.len() - 1].at;
        assert!(distance(end, [300.0, 0.0]) < 0.01, "{end:?}");
    }

    #[test]
    fn the_live_tip_reaches_the_pointer() {
        let mut pen = Pen::new();
        for (k, point) in line(120.0, 20).enumerate() {
            pen.add(point, k as f64 * 0.01);
        }
        let filtered = pen.samples[pen.samples.len() - 1].at;
        assert!(filtered[0] < 119.5, "the filter lags: {filtered:?}");
        let tip = pen.tail(false).last().map(|disc| disc.at);
        assert!(tip.is_some_and(|tip| distance(tip, [120.0, 0.0]) < 0.01));
    }

    #[test]
    fn a_fast_line_is_thinner_and_both_ends_taper() {
        let middle = |pen: &Pen| {
            let outline = pen.tail(true);
            outline[outline.len() / 2].radius
        };
        let slow = drawn(line(300.0, 300), 0.02);
        let fast = drawn(line(600.0, 40), 0.004);
        assert!((middle(&slow) - MAX_WIDTH / 2.0).abs() < 0.05);
        assert!(middle(&fast) < MAX_WIDTH / 2.0 * 0.6);
        let outline = slow.tail(true);
        let (first, last) = (outline[0].radius, outline[outline.len() - 1].radius);
        for end in [first, last] {
            assert!((end - MAX_WIDTH / 2.0 * TAPER_TIP).abs() < 0.05, "{end}");
        }
    }

    /// What was handed out as final is what the finished stroke draws there.
    #[test]
    fn frozen_segments_match_the_finished_stroke() {
        let points: Vec<[f32; 2]> = (0..160)
            .map(|k| {
                let t = k as f32 / 20.0;
                [t * 60.0, (t * 2.0).sin() * 40.0]
            })
            .collect();
        let mut pen = Pen::new();
        let mut frozen: Vec<Disc> = Vec::new();
        for (k, &point) in points.iter().enumerate() {
            pen.add(point, k as f64 * 0.008);
            let more = pen.freeze();
            let joint = usize::from(!frozen.is_empty()).min(more.len());
            frozen.extend(&more[joint..]);
        }
        pen.finish();
        assert!(frozen.len() > 100, "most of a long stroke is frozen");
        let tail = pen.tail(true);
        assert_eq!(frozen.last().map(|d| d.at), tail.first().map(|d| d.at));
        frozen.extend(&tail[1..]);
        let whole = drawn(points, 0.008).tail(true);
        assert_eq!(frozen.len(), whole.len());
        for (a, b) in frozen.iter().zip(&whole) {
            assert!(distance(a.at, b.at) < 1e-3 && (a.radius - b.radius).abs() < 1e-3);
        }
    }

    #[test]
    fn a_curve_through_bunched_points_has_no_loops() {
        let (a, b) = ([10.0, 0.0], [10.5, 0.0]);
        let mut last = a[0];
        for k in 0..=20 {
            let x = catmull_rom([0.0, 0.0], a, b, [60.0, 0.0], k as f32 / 20.0)[0];
            assert!(x >= last - 1e-4 && x <= b[0] + 1e-4, "went back to {x}");
            last = x;
        }
    }

    #[test]
    fn a_click_leaves_a_dot() {
        let mut pen = Pen::new();
        pen.add([5.0, 5.0], 0.0);
        pen.finish();
        assert_eq!(pen.tail(true).len(), 1);
    }

    #[test]
    fn ink_holds_then_fades_without_a_step() {
        let mut fading = Fading::new(HOLD);
        fading.pen_down(1, 0.0);
        fading.advance(9.0);
        assert_eq!(
            fading.opacity(1, 9.0),
            1.0,
            "a pen that is down never fades"
        );
        fading.pen_up(10.0);
        let mut last = 1.0;
        for frame in 0..100 {
            let now = 10.0 + f64::from(frame) / 60.0;
            fading.advance(now);
            let opacity = fading.opacity(1, now);
            if now < 10.0 + HOLD {
                assert_eq!(opacity, 1.0);
                assert!(!fading.moving());
            }
            assert!(opacity <= last && last - opacity < 0.06);
            last = opacity;
        }
        assert_eq!(last, 0.0);
        assert!(!fading.moving() && fading.deadline().is_none());
    }

    #[test]
    fn strokes_in_quick_succession_fade_together() {
        let mut fading = Fading::new(HOLD);
        fading.pen_down(1, 0.0);
        fading.pen_up(1.0);
        fading.pen_down(2, 1.6);
        fading.pen_up(2.0);
        let late = 2.0 + HOLD + 0.2;
        fading.advance(late);
        assert_eq!(fading.opacity(1, late), fading.opacity(2, late));
        assert!(fading.opacity(1, late) < 1.0);

        fading.pen_down(3, late);
        assert_eq!(fading.opacity(3, late), 1.0);
        assert!(
            fading.opacity(1, late) < 1.0,
            "a fading group is not revived"
        );
    }

    #[test]
    fn a_removed_stroke_leaves_the_rest_of_its_group() {
        let mut fading = Fading::new(HOLD);
        fading.pen_down(1, 0.0);
        fading.pen_down(2, 0.1);
        fading.pen_up(0.2);
        fading.remove(2);
        assert_eq!((fading.opacity(1, 0.3), fading.opacity(2, 0.3)), (1.0, 0.0));
        fading.remove(1);
        assert_eq!(fading.deadline(), None);
    }
}
