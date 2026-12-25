//! What the overlay baked into the video, and when: fading ink, click ripples
//! and key labels. Keyframes are timed by it and screen comparisons skip it.

use crate::capture::model::{Event, Stroke, Tool};

/// Ink stays this long after the pointer lifts, then fades over `INK_FADE_MS`.
pub const INK_HOLD_MS: u64 = 650;
pub const INK_FADE_MS: u64 = 650;
/// How long after a stroke ends its last part is sure to be in the video.
pub(super) const SETTLE_MS: u64 = 120;
/// Slack around an overlay element's times, for frames that show it late.
const LAG_MS: u64 = 150;

/// How the overlay looks, in logical units and fractions of the captured area.
/// It only has to cover what is drawn: a little too big costs nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayLook {
    /// How far ink reaches from the pointer's path.
    pub ink_reach: f32,
    /// How far an arrow's head and a pin's badge reach from their point.
    pub badge_reach: f32,
    pub ripple_reach: f32,
    pub ripple_ms: u64,
    /// Where key labels appear, `[x0, y0, x1, y1]`.
    pub keys_area: [f32; 4],
    /// How long a label stays after its last key.
    pub keys_linger_ms: u64,
}

impl Default for OverlayLook {
    fn default() -> Self {
        Self {
            ink_reach: 6.0,
            badge_reach: 28.0,
            ripple_reach: 48.0,
            ripple_ms: 700,
            keys_area: [0.2, 0.8, 0.8, 1.0],
            keys_linger_ms: 2_000,
        }
    }
}

/// How opaque a finished stroke is at `t`; one still being drawn counts as not there.
pub(super) fn opacity(stroke: &Stroke, t: u64) -> f32 {
    let Some(age) = t.checked_sub(stroke.t1) else {
        return 0.0;
    };
    let faded = age.saturating_sub(INK_HOLD_MS) as f32 / INK_FADE_MS as f32;
    (1.0 - faded).max(0.0)
}

/// The span in which every stroke is complete and none has begun to fade.
pub(super) fn fully_shown<'a>(strokes: impl IntoIterator<Item = &'a Stroke>) -> Option<(u64, u64)> {
    let (from, until) = strokes
        .into_iter()
        .fold((0, u64::MAX), |(from, until), stroke| {
            (from.max(stroke.t1), until.min(stroke.t1 + INK_HOLD_MS))
        });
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
pub(super) fn best_moment(strokes: &[&Stroke], size: [f32; 2]) -> u64 {
    let worth: Vec<f32> = strokes
        .iter()
        .map(|stroke| (20.0 + path_length(stroke, size)).sqrt())
        .collect();
    let score = |t: u64| -> f32 {
        strokes
            .iter()
            .zip(&worth)
            .map(|(stroke, worth)| {
                let alpha = opacity(stroke, t);
                worth * ((alpha / 0.5).min(1.0) + 0.1 * alpha)
            })
            .sum()
    };
    strokes
        .iter()
        .map(|stroke| stroke.t1 + SETTLE_MS)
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
pub(super) fn missing_ink(strokes: &[&Stroke], t: u64) -> Option<String> {
    let numbers = |wanted: &dyn Fn(f32) -> bool| -> Vec<String> {
        strokes
            .iter()
            .enumerate()
            .filter(|(_, stroke)| wanted(opacity(stroke, t)))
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
#[derive(Clone, Copy)]
pub(super) struct Overlay<'a> {
    pub strokes: &'a [Stroke],
    pub events: &'a [Event],
    pub look: &'a OverlayLook,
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

impl Overlay<'_> {
    fn is_clear(&self, t: u64) -> bool {
        self.is_clear_of_ink(t) && !self.events.iter().any(|event| self.shows(event, t))
    }

    /// Whether no ink may be in the video at `t`.
    pub fn is_clear_of_ink(&self, t: u64) -> bool {
        !self.strokes.iter().any(|stroke| inked(stroke, t))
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
        for stroke in self.strokes {
            if times.iter().any(|&t| inked(stroke, t)) {
                // While it is dragged out, a rectangle's or arrow's far end is somewhere else.
                let unfinished = times
                    .iter()
                    .any(|&t| inked(stroke, t) && t < stroke.t1 + LAG_MS);
                self.cover_stroke(&mut mask, stroke, unfinished);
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
                Event::Drag { x0, y0, x1, y1, .. } => {
                    self.cover_line(&mut mask, [*x0, *y0], [*x0, *y0], self.look.ripple_reach);
                    self.cover_line(&mut mask, [*x1, *y1], [*x1, *y1], self.look.ripple_reach);
                }
                Event::Keys { .. } => mask.cover_box(self.look.keys_area),
                Event::Scroll { .. } | Event::AppChange { .. } => {}
            }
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

fn inked(stroke: &Stroke, t: u64) -> bool {
    during(t, stroke.t0, stroke.t1 + INK_HOLD_MS + INK_FADE_MS)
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
    fn ink_holds_then_fades() {
        let stroke = line(0, 1_000, 0.2);
        assert_eq!(opacity(&stroke, 999), 0.0);
        assert_eq!(opacity(&stroke, 1_000), 1.0);
        assert_eq!(opacity(&stroke, 1_650), 1.0);
        assert!((opacity(&stroke, 1_975) - 0.5).abs() < 0.01);
        assert_eq!(opacity(&stroke, 2_300), 0.0);
    }

    #[test]
    fn a_shaft_and_a_late_head_are_shown_together_rather_than_the_shaft_alone() {
        let (shaft, head) = (line(0, 1_000, 0.3), line(1_800, 1_900, 0.04));
        assert_eq!(fully_shown([&shaft, &head]), None);
        let t = best_moment(&[&shaft, &head], [1000.0, 1000.0]);
        assert_eq!(t, 1_900 + SETTLE_MS);
        assert_eq!(
            missing_ink(&[&shaft, &head], t).as_deref(),
            Some("in its frame, stroke 1 partly faded")
        );
    }

    #[test]
    fn a_big_stroke_wins_over_a_small_one_drawn_after_it_is_gone() {
        let (big, small) = (line(0, 1_000, 0.6), line(2_190, 2_200, 0.02));
        let t = best_moment(&[&big, &small], [1000.0, 1000.0]);
        assert_eq!(t, 1_000 + SETTLE_MS);
        assert_eq!(
            missing_ink(&[&big, &small], t).as_deref(),
            Some("in its frame, stroke 2 not visible")
        );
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
        let overlay = Overlay {
            strokes: &strokes,
            events: &events,
            look: &look,
            size: [1000.0, 1000.0],
        };
        let covered = |t: u64, x: usize, y: usize| {
            overlay
                .mask(&[t], 100, 100)
                .is_some_and(|mask| mask.covered[y * 100 + x])
        };
        for (t, on) in [(500, false), (1_200, true), (2_700, true), (3_200, false)] {
            assert_eq!(covered(t, 25, 50), on, "{t}");
        }
        assert!(!covered(1_200, 25, 53) && !covered(1_200, 45, 50));
        assert!(covered(5_300, 80, 23) && !covered(5_300, 80, 30));
        assert!(overlay.mask(&[4_000, 6_500], 100, 100).is_none());
    }
}
