//! What the overlay baked into the video, and when: fading ink, click ripples
//! and key labels. Keyframes are timed by it and screen comparisons skip it.

use crate::capture::model::{CursorSample, Event, Pause, Stroke, Tool};

/// Ink stays this long after the pointer lifts, then fades over `INK_FADE_MS`.
pub const INK_HOLD_MS: u64 = 650;
pub const INK_FADE_MS: u64 = 650;
/// How long after a stroke ends its last part is sure to be in the video.
pub(super) const SETTLE_MS: u64 = 120;
/// Slack around an overlay element's times, for frames that show it late.
const LAG_MS: u64 = 150;

/// How the overlay looks, in logical units.
/// It only has to cover what is drawn: a little too big costs nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayLook {
    /// How far ink reaches from the pointer's path.
    pub ink_reach: f32,
    /// How far an arrow's head and a pin's badge reach from their point.
    pub badge_reach: f32,
    pub ripple_reach: f32,
    pub ripple_ms: u64,
    /// How long a label stays after its last key.
    pub keys_linger_ms: u64,
}

impl Default for OverlayLook {
    fn default() -> Self {
        Self {
            ink_reach: 6.0,
            badge_reach: 44.0,
            ripple_reach: 33.0,
            ripple_ms: 700,
            keys_linger_ms: 2_000,
        }
    }
}

/// How many key labels show at once.
const MOST_LABELS: usize = 3;
/// How high over the area's bottom edge the lowest one can be: over the dictation island and the
/// toolbar when there is no room beside them. Where on the screen the area was is not known here.
const RAISED: f32 = 224.0;

/// The part of the area that this many key labels can appear in, `[x0, y0, x1, y1]`: rows from
/// the bottom left, which the overlay scales with the area.
fn keys_area([width, height]: [f32; 2], labels: usize) -> [f32; 4] {
    let scale = (width.min(1.6 * height) / 1_280.0).clamp(0.7, 1.5);
    let rows = 54.0 * labels.min(MOST_LABELS) as f32;
    let top = 1.0 - (RAISED + rows * scale) / height;
    let right = 0.57 + 30.0 * scale / width;
    [0.0, top.max(0.0), right.min(1.0), 1.0]
}

/// Capture time with the pauses put back in. Ink fades in this time: it is gone after a pause.
fn with_pauses(pauses: &[Pause], t: u64) -> u64 {
    let before = pauses.iter().take_while(|pause| pause.t <= t);
    t + before.map(|pause| pause.lasted_ms).sum::<u64>()
}

/// A stroke and when the overlay began to fade it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Drawn<'a> {
    pub stroke: &'a Stroke,
    pauses: &'a [Pause],
    /// Counted with the pauses.
    fades_at: u64,
}

/// The strokes in the order given. One started before the last ones begin to fade joins their
/// group, and a group holds until `INK_HOLD_MS` after its last stroke.
pub(super) fn drawn<'a>(strokes: &'a [Stroke], pauses: &'a [Pause]) -> Vec<Drawn<'a>> {
    let mut order: Vec<usize> = (0..strokes.len()).collect();
    order.sort_by_key(|&i| strokes[i].t0);
    let mut out: Vec<Drawn> = strokes
        .iter()
        .map(|stroke| {
            let mut drawn = Drawn {
                stroke,
                pauses,
                fades_at: 0,
            };
            drawn.fades_at = with_pauses(pauses, drawn.done_at()) + INK_HOLD_MS;
            drawn
        })
        .collect();
    let mut group: Vec<usize> = Vec::new();
    let mut fades_at = 0;
    for i in order {
        if with_pauses(pauses, strokes[i].t0) >= fades_at {
            group.clear();
        }
        group.push(i);
        fades_at = fades_at.max(out[i].fades_at);
        for &j in &group {
            out[j].fades_at = fades_at;
        }
    }
    out
}

impl Drawn<'_> {
    /// When all of it was there. A pause ends a stroke, and the last picture with it is from
    /// before that.
    fn done_at(&self) -> u64 {
        let Stroke { t0, t1, .. } = *self.stroke;
        let cut = self
            .pauses
            .iter()
            .find(|pause| t0 < pause.t && pause.t <= t1);
        cut.map_or(t1, |pause| pause.t - 1)
    }

    /// The last moment before it begins to fade.
    fn holds_until(&self) -> u64 {
        let mut removed = 0;
        for pause in self.pauses {
            if self.fades_at < pause.t + removed {
                break;
            }
            if self.fades_at < pause.t + removed + pause.lasted_ms {
                return pause.t.saturating_sub(1);
            }
            removed += pause.lasted_ms;
        }
        self.fades_at - removed
    }

    /// How opaque the finished stroke is at `t`; one still being drawn counts as not there.
    pub fn opacity(&self, t: u64) -> f32 {
        if t < self.done_at() {
            return 0.0;
        }
        let faded = with_pauses(self.pauses, t).saturating_sub(self.fades_at);
        let faded = faded as f32 / INK_FADE_MS as f32;
        (1.0 - faded).max(0.0).powi(2)
    }

    /// Whether any of it may be in the video at `t`.
    fn inked(&self, t: u64) -> bool {
        t + LAG_MS >= self.stroke.t0
            && with_pauses(self.pauses, t) <= self.fades_at + INK_FADE_MS + LAG_MS
    }
}

/// The span in which every stroke is complete and none has begun to fade.
pub(super) fn fully_shown(strokes: &[Drawn]) -> Option<(u64, u64)> {
    let from = strokes.iter().map(Drawn::done_at).max()?;
    let until = strokes.iter().map(Drawn::holds_until).min()?;
    (from <= until).then_some((from, until))
}

/// When to look at strokes that are all fully shown in `span`: once the last
/// one is surely in the video.
pub(super) fn settled_in((from, until): (u64, u64)) -> u64 {
    (from + SETTLE_MS).min(until)
}

/// The best moment for strokes drawn too far apart to be fully shown together:
/// the one that keeps the most ink legible. Ink reads well down to half
/// opacity, so a slightly faded arrow shaft with its head beats the shaft alone.
pub(super) fn best_moment(strokes: &[Drawn], size: [f32; 2]) -> u64 {
    let worth: Vec<f32> = strokes
        .iter()
        .map(|drawn| (20.0 + path_length(drawn.stroke, size)).sqrt())
        .collect();
    let score = |t: u64| -> f32 {
        strokes
            .iter()
            .zip(&worth)
            .map(|(drawn, worth)| {
                let alpha = drawn.opacity(t);
                worth * ((alpha / 0.5).min(1.0) + 0.1 * alpha)
            })
            .sum()
    };
    strokes
        .iter()
        .map(|drawn| (drawn.done_at() + SETTLE_MS).min(drawn.holds_until()))
        .max_by(|&a, &b| score(a).total_cmp(&score(b)).then(a.cmp(&b)))
        .unwrap_or(0)
}

fn path_length(stroke: &Stroke, [w, h]: [f32; 2]) -> f32 {
    stroke
        .points
        .windows(2)
        .map(|p| ((p[1].x - p[0].x) * w).hypot((p[1].y - p[0].y) * h))
        .sum()
}

/// What a keyframe at `t` is missing of a mark's `strokes`, in words, or
/// `None` when all of it is fully visible.
pub(super) fn missing_ink(strokes: &[Drawn], t: u64) -> Option<String> {
    let numbers = |wanted: &dyn Fn(f32) -> bool| -> Vec<String> {
        strokes
            .iter()
            .enumerate()
            .filter(|(_, drawn)| wanted(drawn.opacity(t)))
            .map(|(i, _)| (i + 1).to_string())
            .collect()
    };
    let gone = numbers(&|alpha| alpha < 0.1);
    let fading = numbers(&|alpha| (0.1..1.0).contains(&alpha));
    let said = |which: &[String], what: &str| {
        (!which.is_empty()).then(|| {
            let noun = if which.len() == 1 {
                "stroke"
            } else {
                "strokes"
            };
            format!("{noun} {} {what}", which.join(", "))
        })
    };
    let parts: Vec<String> = [said(&gone, "not visible"), said(&fading, "partly faded")]
        .into_iter()
        .flatten()
        .collect();
    (!parts.is_empty()).then(|| format!("in its frame, {}", parts.join(" and ")))
}

/// Everything the overlay drew during a recording.
pub(super) struct Overlay<'a> {
    /// In the session's order, which marks refer to.
    pub strokes: Vec<Drawn<'a>>,
    events: &'a [Event],
    /// In time order; a held button's ring follows it.
    cursor: &'a [CursorSample],
    look: &'a OverlayLook,
    /// The captured area in logical units.
    pub size: [f32; 2],
}

/// The cells of a grid over the captured area that the overlay covers.
#[derive(Clone, Debug)]
pub(super) struct Mask {
    pub columns: usize,
    pub rows: usize,
    pub covered: Vec<bool>,
}

impl<'a> Overlay<'a> {
    pub fn new(
        strokes: &'a [Stroke],
        pauses: &'a [Pause],
        events: &'a [Event],
        cursor: &'a [CursorSample],
        look: &'a OverlayLook,
        size: [f32; 2],
    ) -> Self {
        Self {
            strokes: drawn(strokes, pauses),
            events,
            cursor,
            look,
            size,
        }
    }

    fn is_clear(&self, t: u64) -> bool {
        self.is_clear_of_ink(t) && !self.events.iter().any(|event| self.shows(event, t))
    }

    /// Whether no ink may be in the video at `t`.
    pub fn is_clear_of_ink(&self, t: u64) -> bool {
        !self.strokes.iter().any(|drawn| drawn.inked(t))
    }

    fn shows(&self, event: &Event, t: u64) -> bool {
        let (from, until) = match event {
            Event::Click { t, .. } => (*t, *t + self.look.ripple_ms),
            Event::Drag { t, t1, .. } => (*t, *t1 + self.look.ripple_ms),
            Event::Keys { t, t1, .. } => (*t, *t1 + self.look.keys_linger_ms),
            Event::Scroll { .. } | Event::AppChange { .. } => return false,
        };
        during(t, from, until)
    }

    /// What the overlay covers at any of `times`, or `None` when it shows nothing.
    pub fn mask(&self, times: &[u64], columns: usize, rows: usize) -> Option<Mask> {
        if times.iter().all(|&t| self.is_clear(t)) || columns == 0 || rows == 0 {
            return None;
        }
        let mut mask = Mask {
            columns,
            rows,
            covered: vec![false; columns * rows],
        };
        for drawn in &self.strokes {
            if times.iter().any(|&t| drawn.inked(t)) {
                // While it is dragged out, a rectangle's or arrow's far end is somewhere else.
                let unfinished = times
                    .iter()
                    .any(|&t| drawn.inked(t) && t < drawn.stroke.t1 + LAG_MS);
                self.cover_stroke(&mut mask, drawn.stroke, unfinished);
            }
        }
        for event in self.events {
            if !times.iter().any(|&t| self.shows(event, t)) {
                continue;
            }
            match event {
                Event::Click { x, y, .. } => {
                    self.cover_line(&mut mask, [*x, *y], [*x, *y], self.look.ripple_reach);
                }
                Event::Drag {
                    t,
                    t1,
                    x0,
                    y0,
                    x1,
                    y1,
                    ..
                } => {
                    let from = self.cursor.partition_point(|sample| sample.t < *t);
                    let until = self.cursor.partition_point(|sample| sample.t <= *t1);
                    let path = self.cursor.get(from..until).unwrap_or_default();
                    let mut at = [*x0, *y0];
                    for next in path.iter().map(|c| [c.x, c.y]).chain([[*x1, *y1]]) {
                        self.cover_line(&mut mask, at, next, self.look.ripple_reach);
                        at = next;
                    }
                }
                Event::Keys { .. } | Event::Scroll { .. } | Event::AppChange { .. } => {}
            }
        }
        let is_label = |event: &&Event| matches!(event, Event::Keys { .. });
        let labels_at = |&t: &u64| {
            let labels = self.events.iter().filter(is_label);
            labels.filter(|event| self.shows(event, t)).count()
        };
        let labels = times.iter().map(labels_at).max().unwrap_or(0);
        if labels > 0 {
            mask.cover_box(keys_area(self.size, labels));
        }
        Some(mask)
    }

    fn cover_stroke(&self, mask: &mut Mask, stroke: &Stroke, unfinished: bool) {
        let points: Vec<[f32; 2]> = stroke.points.iter().map(|p| [p.x, p.y]).collect();
        let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
            return;
        };
        let reach = self.look.ink_reach;
        match stroke.tool {
            Tool::Pen => {
                // Points closer together than a cell add nothing.
                let (dx, dy) = (0.5 / mask.columns as f32, 0.5 / mask.rows as f32);
                let mut from = first;
                self.cover_line(mask, first, first, reach);
                for &to in &points[1..] {
                    if (to[0] - from[0]).abs() > dx || (to[1] - from[1]).abs() > dy {
                        self.cover_line(mask, from, to, reach);
                        from = to;
                    }
                }
                self.cover_line(mask, from, last, reach);
            }
            Tool::Rectangle | Tool::Arrow if unfinished => {
                let [x0, y0, x1, y1] = super::sketch::bounds(&points);
                let (dx, dy) = (
                    self.look.badge_reach / self.size[0],
                    self.look.badge_reach / self.size[1],
                );
                mask.cover_box([x0 - dx, y0 - dy, x1 + dx, y1 + dy]);
            }
            Tool::Rectangle => {
                let [x0, y0, x1, y1] = super::sketch::bounds(&points);
                let corners = [[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]];
                for side in corners.windows(2) {
                    self.cover_line(mask, side[0], side[1], reach);
                }
            }
            Tool::Arrow => {
                self.cover_line(mask, first, last, reach);
                self.cover_line(mask, last, last, self.look.badge_reach);
            }
            Tool::Pin => self.cover_line(mask, first, first, self.look.badge_reach),
        }
    }

    /// Covers every cell that something drawn within `reach` of the line from
    /// `a` to `b` can touch.
    fn cover_line(&self, mask: &mut Mask, a: [f32; 2], b: [f32; 2], reach: f32) {
        let [w, h] = self.size;
        let (cell_w, cell_h) = (w / mask.columns as f32, h / mask.rows as f32);
        let reach = reach + cell_w.hypot(cell_h) / 2.0;
        let (a, b) = ([a[0] * w, a[1] * h], [b[0] * w, b[1] * h]);
        let span = |lo: f32, hi: f32, cell: f32, n: usize| {
            let from = ((lo - reach) / cell).floor().max(0.0) as usize;
            let to = ((hi + reach) / cell).ceil().max(0.0) as usize;
            from.min(n)..to.min(n)
        };
        let columns = span(a[0].min(b[0]), a[0].max(b[0]), cell_w, mask.columns);
        for row in span(a[1].min(b[1]), a[1].max(b[1]), cell_h, mask.rows) {
            for column in columns.clone() {
                let centre = [(column as f32 + 0.5) * cell_w, (row as f32 + 0.5) * cell_h];
                if to_segment(centre, a, b) <= reach {
                    mask.covered[row * mask.columns + column] = true;
                }
            }
        }
    }
}

impl Mask {
    fn cover_box(&mut self, [x0, y0, x1, y1]: [f32; 4]) {
        let span = |lo: f32, hi: f32, n: usize| {
            let from = (lo * n as f32).floor().max(0.0) as usize;
            let to = (hi * n as f32).ceil().max(0.0) as usize;
            from.min(n)..to.min(n)
        };
        for row in span(y0, y1, self.rows) {
            for column in span(x0, x1, self.columns) {
                self.covered[row * self.columns + column] = true;
            }
        }
    }
}

fn during(t: u64, from: u64, until: u64) -> bool {
    t + LAG_MS >= from && t <= until + LAG_MS
}

fn to_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let length = dx * dx + dy * dy;
    let along = if length > 0.0 {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p[0] - a[0] - along * dx).hypot(p[1] - a[1] - along * dy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::model::{Button, InkColor, StrokePoint};

    fn line(t0: u64, t1: u64, length: f32) -> Stroke {
        Stroke {
            t0,
            t1,
            tool: Tool::Pen,
            color: InkColor::Red,
            pin: None,
            points: vec![
                StrokePoint {
                    t: t0,
                    x: 0.1,
                    y: 0.5,
                },
                StrokePoint {
                    t: t1,
                    x: 0.1 + length,
                    y: 0.5,
                },
            ],
        }
    }

    #[test]
    fn ink_holds_then_fades_ever_more_slowly() {
        let strokes = [line(0, 1_000, 0.2)];
        let opacity = |t| drawn(&strokes, &[])[0].opacity(t);
        assert_eq!(opacity(999), 0.0);
        assert_eq!(opacity(1_000), 1.0);
        assert_eq!(opacity(1_650), 1.0);
        assert!((opacity(1_975) - 0.25).abs() < 0.01);
        assert_eq!(opacity(2_300), 0.0);
    }

    #[test]
    fn a_stroke_started_before_the_last_ones_fade_holds_them_all() {
        // Given out of order: the third starts just as the first two begin to fade.
        let strokes = [
            line(2_650, 2_700, 0.2),
            line(0, 1_000, 0.2),
            line(1_649, 2_000, 0.2),
        ];
        let fades: Vec<_> = drawn(&strokes, &[]).iter().map(|d| d.fades_at).collect();
        assert_eq!(fades, [3_350, 2_650, 2_650]);
        let first = drawn(&strokes, &[])[1];
        assert_eq!((first.opacity(2_650), first.opacity(3_300)), (1.0, 0.0));
        assert!(first.inked(3_300) && !first.inked(3_500));
        assert_eq!(
            fully_shown(&drawn(&strokes, &[])[1..]),
            Some((2_000, 2_650))
        );
        assert_eq!(fully_shown(&drawn(&strokes, &[])), None);
    }

    #[test]
    fn a_shaft_and_a_late_head_are_shown_together_rather_than_the_shaft_alone() {
        let strokes = [line(0, 1_000, 0.3), line(1_680, 1_740, 0.04)];
        let drawn = drawn(&strokes, &[]);
        assert_eq!(fully_shown(&drawn), None);
        let t = best_moment(&drawn, [1000.0, 1000.0]);
        assert_eq!(t, 1_740 + SETTLE_MS);
        assert_eq!(
            missing_ink(&drawn, t).as_deref(),
            Some("in its frame, stroke 1 partly faded")
        );
    }

    #[test]
    fn a_big_stroke_wins_over_a_small_one_drawn_after_it_is_gone() {
        let strokes = [line(0, 1_000, 0.6), line(2_190, 2_200, 0.02)];
        let drawn = drawn(&strokes, &[]);
        let t = best_moment(&drawn, [1000.0, 1000.0]);
        assert_eq!(t, 1_000 + SETTLE_MS);
        assert_eq!(
            missing_ink(&drawn, t).as_deref(),
            Some("in its frame, stroke 2 not visible")
        );
    }

    /// Whether cell (`x`, `y`) of a 100×100 grid is covered at `t`.
    fn covered(overlay: &Overlay, t: u64, x: usize, y: usize) -> bool {
        overlay
            .mask(&[t], 100, 100)
            .is_some_and(|mask| mask.covered[y * 100 + x])
    }

    #[test]
    fn the_mask_covers_what_is_on_screen_and_nothing_else() {
        let strokes = [line(1_000, 1_500, 0.3)];
        let events = [Event::Click {
            t: 5_000,
            x: 0.8,
            y: 0.2,
            button: Button::Left,
        }];
        let look = OverlayLook::default();
        let overlay = Overlay::new(&strokes, &[], &events, &[], &look, [1000.0, 1000.0]);
        for (t, on) in [(500, false), (1_200, true), (2_700, true), (3_200, false)] {
            assert_eq!(covered(&overlay, t, 25, 50), on, "{t}");
        }
        assert!(!covered(&overlay, 1_200, 25, 53) && !covered(&overlay, 1_200, 45, 50));
        assert!(covered(&overlay, 5_300, 80, 22) && !covered(&overlay, 5_300, 80, 25));
        assert!(overlay.mask(&[4_000, 6_500], 100, 100).is_none());
    }

    #[test]
    fn a_held_buttons_ring_is_covered_all_along_its_drag() {
        let events = [Event::Drag {
            t: 1_000,
            t1: 2_000,
            x0: 0.1,
            y0: 0.1,
            x1: 0.9,
            y1: 0.1,
            button: Button::Left,
        }];
        // Down and back up on the way, and somewhere else entirely afterwards.
        let cursor =
            [(1_500, 0.5, 0.7), (3_000, 0.1, 0.9)].map(|(t, x, y)| CursorSample { t, x, y });
        let look = OverlayLook::default();
        let size = [1000.0, 1000.0];
        let overlay = Overlay::new(&[], &[], &events, &cursor, &look, size);
        for (x, y) in [(10, 10), (30, 40), (50, 70), (70, 40), (90, 10)] {
            assert!(covered(&overlay, 1_500, x, y), "{x}, {y}");
        }
        assert!(!covered(&overlay, 1_500, 50, 10) && !covered(&overlay, 1_500, 10, 90));
        // Without samples, the ring went straight there.
        assert!(covered(
            &Overlay::new(&[], &[], &events, &[], &look, size),
            1_500,
            50,
            10
        ));
    }

    #[test]
    fn key_labels_cover_more_of_a_short_area() {
        let top = |width, height| keys_area([width, height], 3)[1];
        // 162 units of labels at the overlay's scale (1.35, 1.5, 0.7), over the island.
        assert!((top(1_920.0, 1_080.0) - (1.0 - 442.7 / 1_080.0)).abs() < 1e-4);
        assert!((top(3_840.0, 2_160.0) - (1.0 - 467.0 / 2_160.0)).abs() < 1e-4);
        assert!((top(800.0, 400.0) - (1.0 - 337.4 / 400.0)).abs() < 1e-4);
        assert_eq!(top(300.0, 100.0), 0.0);

        let press = |t| Event::Keys {
            t,
            t1: t + 100,
            text: "Ctrl+K".into(),
        };
        let look = OverlayLook::default();
        // One label covers a row, and only as many as show at once count.
        for (labels, top) in [(1, 72), (2, 65), (3, 59), (5, 59)] {
            let events: Vec<_> = (0..labels).map(|i| press(1_000 + 100 * i)).collect();
            let overlay = Overlay::new(&[], &[], &events, &[], &look, [1_920.0, 1_080.0]);
            assert!(covered(&overlay, 1_500, 2, top), "{labels}");
            assert!(!covered(&overlay, 1_500, 2, top - 1), "{labels}");
            assert!(covered(&overlay, 1_500, 57, 97) && !covered(&overlay, 1_500, 62, 97));
        }
        // Two pictures with a label each still have only one row of them.
        let events = [press(1_000), press(4_000)];
        let overlay = Overlay::new(&[], &[], &events, &[], &look, [1_920.0, 1_080.0]);
        let mask = overlay.mask(&[1_200, 4_200], 100, 100).unwrap();
        assert!(mask.covered[72 * 100 + 50] && !mask.covered[71 * 100 + 50]);
    }

    #[test]
    fn ink_is_gone_after_a_pause_and_not_before() {
        let strokes = [line(500, 1_000, 0.3), line(1_500, 2_100, 0.3)];
        let long = [Pause {
            t: 1_300,
            lasted_ms: 4_000,
        }];
        let inked = drawn(&strokes, &long);
        assert_eq!(
            (inked[0].opacity(1_299), inked[0].opacity(1_300)),
            (1.0, 0.0)
        );
        assert!(inked[0].inked(1_299) && !inked[0].inked(1_300));
        assert_eq!(fully_shown(&inked[..1]), Some((1_000, 1_299)));
        assert_eq!(fully_shown(&inked), None);
        assert_eq!(fully_shown(&inked[1..]), Some((2_100, 2_750)));

        // A short pause only takes its own length off.
        let short = [Pause {
            t: 1_300,
            lasted_ms: 100,
        }];
        assert_eq!(
            fully_shown(&drawn(&strokes, &short)[..1]),
            Some((1_000, 2_750))
        );
        let alone = drawn(&strokes[..1], &short);
        assert_eq!(fully_shown(&alone), Some((1_000, 1_550)));
    }

    #[test]
    fn a_stroke_that_a_pause_ended_is_looked_at_before_the_pause() {
        let strokes = [line(500, 1_300, 0.3)];
        let pauses = [Pause {
            t: 1_300,
            lasted_ms: 4_000,
        }];
        let inked = drawn(&strokes, &pauses);
        let span = fully_shown(&inked).unwrap();
        assert_eq!(settled_in(span), 1_299);
        assert_eq!(missing_ink(&inked, 1_299), None);
    }
}
