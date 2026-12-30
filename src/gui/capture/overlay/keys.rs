//! The pressed keys, at the bottom left of the recorded area. The newest is
//! lowest; older ones move up, and each goes a moment after it was last
//! pressed.
//!
//! The labels are white on a dark plate in either appearance: they are in the
//! movie, over whatever it shows.

use std::fmt;

use rune::{Color, El, Shadow, Spring, TextStyle, el, row, text};

use super::super::super::controls::Paint;
use super::geometry::Area;
use super::spring::{OPACITY, Track};

/// How many labels show at once.
const MOST: usize = 3;
/// How long a label stays after its last key.
const STAY: f64 = 1.5;
const PLATE_H: f32 = 46.0;
const FONT: f32 = 23.0;
const PAD: f32 = 17.0;
const GAP: f32 = 8.0;
const COUNT_GAP: f32 = 9.0;
/// Between the labels and the recorded area's edges, below and to the left.
const MARGIN: f32 = 30.0;
/// The least room beside something else on the screen that a shortcut needs.
const LEAST: f32 = 190.0;
/// The widest a label gets, as a fraction of the recorded area.
const WIDEST: f32 = 0.56;

const ARRIVE: Spring = Spring::new(0.3, 0.24);
const LEAVE: Spring = Spring::new(0.34, 0.0);
const STACK: Spring = Spring::new(0.36, 0.12);
const WIDTH: Spring = Spring::new(0.22, 0.0);

/// One label. A newer one with the same `id` replaces it.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyLabel {
    pub id: u64,
    /// `Ctrl+K`, or typed text. Empty takes the label away.
    pub text: String,
    /// How many times in a row; shown from 2.
    pub count: u32,
}

/// Typed text can be a password, so it never reaches a log through `{:?}`.
impl fmt::Debug for KeyLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyLabel")
            .field("id", &self.id)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

struct Plate {
    label: KeyLabel,
    /// The text that fits, its newest end.
    shown: String,
    until: f64,
    /// 0 gone, 1 in place.
    presence: Track,
    /// Places up from the bottom.
    row: Track,
    width: Track,
}

impl Plate {
    fn leaving(&self) -> bool {
        self.presence.target == 0.0
    }
}

/// Something else at the bottom of the screen, by its reach to the left and to
/// the right of the middle and its top's height over the edge.
pub(super) struct Neighbour {
    pub(super) reach: [f32; 2],
    pub(super) top: f32,
}

/// How large the labels are drawn in this recorded area, and where. They are in
/// the movie, so they stay there for all of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Fit {
    pub(super) area: [f32; 2],
    pub(super) scale: f32,
    /// The widest a label gets.
    pub(super) widest: f32,
    /// How far they move up from their usual place.
    pub(super) lift: f32,
}

impl Fit {
    /// Beside the `neighbours`, the tallest first, or over them when there is
    /// no room for a shortcut beside them.
    pub(super) fn new(area: &Area, neighbours: &[Neighbour]) -> Self {
        const CLEAR: f32 = 8.0;
        let scale = area.type_scale();
        let margin = MARGIN * scale;
        let left = area.origin[0] + margin;
        let mut low = area.origin[1] + area.size[1] - margin;
        let lowest = low;
        let highest = area.origin[1] + margin + PLATE_H * scale;
        let mut widest = area.size[0] * WIDEST;
        let middle = area.screen[0] / 2.0;
        for Neighbour { reach, top } in neighbours {
            let top = area.screen[1] - top - CLEAR;
            if low <= top || left >= middle + reach[1] + CLEAR {
                continue;
            }
            let beside = middle - reach[0] - CLEAR - left;
            if beside >= LEAST * scale {
                widest = widest.min(beside);
            } else {
                low = top.max(highest).min(low);
            }
        }
        Self {
            area: area.size,
            scale,
            widest,
            lift: lowest - low,
        }
    }

    fn text_max(self) -> f32 {
        self.widest - PAD * 2.0 * self.scale
    }
}

#[derive(Default)]
pub(super) struct Keys {
    plates: Vec<Plate>,
    /// The newest label, shown or gone.
    last: Option<KeyLabel>,
}

fn style(p: Paint, scale: f32) -> TextStyle {
    let mut style = p.k.ty.ui_medium.lh(PLATE_H * scale);
    style.size = FONT * scale;
    style
}

fn width_of(value: &str, style: TextStyle) -> f32 {
    rune::text::advance(value, style)
}

/// The end of `value` that fits in `max`, after an ellipsis when it was cut.
fn fitting(value: &str, max: f32, width: impl Fn(&str) -> f32) -> String {
    if width(value) <= max {
        return value.to_owned();
    }
    let starts: Vec<usize> = value.char_indices().map(|(at, _)| at).collect();
    let cut = starts.partition_point(|&at| width(&format!("…{}", &value[at..])) > max);
    let tail = starts.get(cut).map_or("", |&at| &value[at..]);
    format!("…{tail}")
}

impl Keys {
    /// Shows a label or its newer version. One that says nothing new is not a
    /// key press: the input slice repeats an item once more to close it, which
    /// must neither keep the label up nor bring it back.
    pub(super) fn put(&mut self, label: KeyLabel, fit: Fit, now: f64) {
        let last = self.last.as_ref();
        if last.is_some_and(|last| label.id < last.id || label == *last) {
            return;
        }
        self.last = Some(label.clone());
        let place = self
            .plates
            .iter()
            .position(|plate| plate.label.id == label.id);
        if label.text.is_empty() {
            if let Some(at) = place {
                self.plates[at].presence.target = 0.0;
            }
            return;
        }
        // Measuring reads only the type scale, which both appearances share.
        let p = Paint::new(true, 1.0);
        let style = style(p, fit.scale);
        let count = count_text(label.count);
        let count_width = count
            .as_ref()
            .map_or(0.0, |count| COUNT_GAP * fit.scale + width_of(count, style));
        let shown = fitting(&label.text, fit.text_max() - count_width, |value| {
            width_of(value, style)
        });
        let width = width_of(&shown, style) + count_width + PAD * 2.0 * fit.scale;
        let until = now + STAY;
        if let Some(at) = place {
            let plate = &mut self.plates[at];
            plate.label = label;
            plate.shown = shown;
            plate.until = until;
            plate.presence.target = 1.0;
            plate.width.target = width;
            return;
        }
        let mut presence = Track::new(0.0, OPACITY);
        presence.target = 1.0;
        self.plates.push(Plate {
            label,
            shown,
            until,
            presence,
            row: Track::new(0.0, (PLATE_H + GAP) * fit.scale),
            width: Track::new(width, 1.0),
        });
        self.stack();
    }

    /// Each label's place, and which are too old to show.
    fn stack(&mut self) {
        let standing = self
            .plates
            .iter_mut()
            .rev()
            .filter(|plate| !plate.leaving());
        for (row, plate) in standing.enumerate() {
            if row < MOST {
                plate.row.target = row as f32;
            } else {
                plate.presence.target = 0.0;
            }
        }
    }

    /// Moves on and says whether anything still moves.
    pub(super) fn step(&mut self, now: f64, dt: f32) -> bool {
        for plate in &mut self.plates {
            if now >= plate.until {
                plate.presence.target = 0.0;
            }
        }
        self.stack();
        let mut moving = false;
        for plate in &mut self.plates {
            let spring = if plate.leaving() { LEAVE } else { ARRIVE };
            moving |= plate.presence.step(spring, dt);
            moving |= plate.row.step(STACK, dt);
            moving |= plate.width.step(WIDTH, dt);
        }
        self.plates
            .retain(|plate| !plate.leaving() || plate.presence.x > 0.01);
        moving
    }

    /// When the next label starts to go.
    pub(super) fn deadline(&self) -> Option<f64> {
        self.plates
            .iter()
            .filter(|plate| !plate.leaving())
            .map(|plate| plate.until)
            .reduce(f64::min)
    }

    pub(super) fn view(&self, p: Paint, fit: Fit) -> impl Iterator<Item = El> + '_ {
        let k = fit.scale;
        self.plates.iter().map(move |plate| {
            let shown = plate.presence.x.clamp(0.0, 1.0);
            let sink = if plate.leaving() {
                0.0
            } else {
                (1.0 - plate.presence.x) * 12.0 * k
            };
            let width = plate.width.x;
            let from_bottom = MARGIN * k + fit.lift + plate.row.x * (PLATE_H + GAP) * k - sink;
            // Older labels step back, so the newest reads first.
            let age = 1.0 - 0.16 * plate.row.x.clamp(0.0, 2.0);
            plate_view(p, plate, k)
                .key(format!("keys{}", plate.label.id))
                .pin(
                    Some(MARGIN * k),
                    Some(fit.area[1] - from_bottom - PLATE_H * k),
                    None,
                    None,
                )
                .size(width, PLATE_H * k)
                .opacity(shown * age)
        })
    }
}

fn count_text(count: u32) -> Option<String> {
    (count > 1).then(|| format!("×{count}"))
}

fn plate_view(p: Paint, plate: &Plate, k: f32) -> El {
    let style = style(p, k);
    let count = count_text(plate.label.count)
        .map(|count| text(count).font(style).color(Color::WHITE.alpha(0.62)));
    el().radius(13.0 * k)
        .continuous_corners()
        .clip_corners([13.0 * k; 4])
        .fill(Color::BLACK.alpha(0.8))
        .border(1.0, Color::WHITE.alpha(0.17))
        .box_shadow(Shadow {
            x: 0.0,
            y: 3.0,
            blur: 14.0,
            spread: -1.0,
            color: Color::BLACK.alpha(0.38),
            inset: false,
        })
        .a11y_hidden()
        .child(
            row()
                .pin(Some(0.0), Some(0.0), None, None)
                .size(plate.width.x, PLATE_H * k)
                .center()
                .gap(COUNT_GAP * k)
                .child(
                    text(&plate.shown)
                        .font(style)
                        .color(Color::WHITE)
                        .max_lines(1),
                )
                .children(count),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIT: Fit = Fit {
        area: [1280.0, 720.0],
        scale: 1.0,
        widest: 1280.0 * WIDEST,
        lift: 0.0,
    };

    fn label(id: u64, text: &str, count: u32) -> KeyLabel {
        KeyLabel {
            id,
            text: text.to_owned(),
            count,
        }
    }

    fn run(keys: &mut Keys, from: f64, to: f64) -> bool {
        let mut now = from;
        let mut moving = false;
        while now < to {
            moving = keys.step(now, 1.0 / 60.0);
            now += 1.0 / 60.0;
        }
        moving
    }

    fn standing(keys: &Keys) -> Vec<(u64, f32)> {
        let standing = keys.plates.iter().filter(|plate| !plate.leaving());
        standing
            .map(|plate| (plate.label.id, plate.row.target))
            .collect()
    }

    #[test]
    fn newer_labels_push_older_ones_up_and_the_oldest_out() {
        let mut keys = Keys::default();
        for id in 1..=4 {
            keys.put(label(id, "Ctrl+K", 1), FIT, 0.1 * id as f64);
            run(&mut keys, 0.1 * id as f64, 0.1 * id as f64 + 0.09);
        }
        assert_eq!(standing(&keys), [(2, 2.0), (3, 1.0), (4, 0.0)]);
    }

    #[test]
    fn a_label_rests_then_goes_and_leaves_nothing_to_repaint() {
        let mut keys = Keys::default();
        keys.put(label(1, "Ctrl+K", 1), FIT, 0.0);
        assert!(!run(&mut keys, 0.0, 1.4), "still moving at rest");
        assert_eq!(keys.deadline(), Some(STAY));
        run(&mut keys, 1.4, 3.0);
        assert!(keys.plates.is_empty() && keys.deadline().is_none());
    }

    #[test]
    fn a_repeat_updates_its_label_and_keeps_it_longer() {
        let mut keys = Keys::default();
        keys.put(label(1, "Ctrl+Z", 1), FIT, 0.0);
        let narrow = keys.plates[0].width.target;
        run(&mut keys, 0.0, 1.0);
        keys.put(label(1, "Ctrl+Z", 2), FIT, 1.0);
        assert_eq!(keys.plates.len(), 1);
        assert!(keys.plates[0].width.target > narrow, "room for the count");
        run(&mut keys, 1.0, 2.0);
        assert_eq!(standing(&keys), [(1, 0.0)]);
    }

    #[test]
    fn the_message_that_closes_a_label_is_not_a_key_press() {
        for closes_at in [1.0, 1.55, 4.0] {
            let mut keys = Keys::default();
            keys.put(label(1, "hello", 1), FIT, 0.0);
            run(&mut keys, 0.0, closes_at);
            keys.put(label(1, "hello", 1), FIT, closes_at);
            run(&mut keys, closes_at, closes_at + 0.02);
            let up = if closes_at < STAY { 1 } else { 0 };
            assert_eq!(standing(&keys).len(), up, "closed at {closes_at}");
            run(&mut keys, closes_at, closes_at.max(STAY) + 0.5);
            assert!(keys.plates.is_empty(), "closed at {closes_at}");
        }
    }

    #[test]
    fn a_key_brings_back_a_label_that_was_going() {
        let mut keys = Keys::default();
        keys.put(label(1, "hell", 1), FIT, 0.0);
        run(&mut keys, 0.0, STAY + 0.05);
        assert!(standing(&keys).is_empty());
        keys.put(label(1, "hello", 1), FIT, STAY + 0.05);
        assert_eq!(standing(&keys), [(1, 0.0)]);
        assert_eq!(keys.plates.len(), 1);
    }

    #[test]
    fn text_that_was_deleted_takes_its_label_away() {
        let mut keys = Keys::default();
        keys.put(label(1, "h", 1), FIT, 0.0);
        keys.put(label(1, "", 1), FIT, 0.2);
        assert!(standing(&keys).is_empty());
        keys.put(label(9, "", 1), FIT, 0.3);
        run(&mut keys, 0.2, 1.0);
        assert!(keys.plates.is_empty());
    }

    #[test]
    fn long_text_keeps_its_newest_end() {
        let width = |value: &str| value.chars().count() as f32;
        assert_eq!(fitting("hello", 10.0, width), "hello");
        assert_eq!(fitting("the quick brown fox", 10.0, width), "…brown fox");
        assert_eq!(fitting("ééééééééé", 4.0, width), "…ééé");
    }

    #[test]
    fn no_label_is_wider_than_its_share_of_the_area() {
        let mut keys = Keys::default();
        for (id, count) in [(1, 1), (2, 128)] {
            keys.put(label(id, &"typing on and on ".repeat(20), count), FIT, 0.0);
            let width = keys.plates[id as usize - 1].width.target;
            assert!(width <= FIT.area[0] * WIDEST + 1.0, "{width}");
        }
    }

    #[test]
    fn a_label_never_prints_what_was_typed() {
        let printed = format!("{:?}", label(1, "hunter2", 1));
        assert!(!printed.contains("hunter2"), "{printed}");
    }
}
