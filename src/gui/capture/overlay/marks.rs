//! Drawing the marks: pen ink, arrows, rectangles and numbered pins. How the
//! pen's segments become Rune layers follows Hex
//! `src/rune_ui/capture_capsule/ink.rs`, revision cf8a0e942 (MIT; see `LICENSE`).
//!
//! Every mark has a soft dark edge under it, so white ink shows on a white
//! page and yellow on a pale one. The movie keeps what is drawn here, so the
//! colours are the marks' own and do not follow the appearance.

use rune::{Color, El, LineCap, Path, Shadow, Shape, TextStyle, canvas, el, text};

use crate::capture::model::{InkColor, Tool};

use super::super::super::controls::Paint;
use super::board::{Drawn, LANDING};
use super::geometry::snap_down;
use super::ink::{Disc, MAX_WIDTH};

/// How far the dark edge reaches past a mark, and how dark it is.
const EDGE: f32 = 1.25;
const EDGE_OPACITY: f32 = 0.34;

/// The rectangle's line and its corners.
const FRAME_LINE: f32 = 4.0;
const FRAME_RADIUS: f32 = 7.0;

/// OmaSnap's standard arrow at a line width of 4: a body that widens from a
/// narrow tail into a broad head, all with rounded corners.
const ARROW_BODY: f32 = 9.2;
const ARROW_ROUND: f32 = 3.0;
const ARROW_HEAD_LENGTH: f32 = 25.5;
const ARROW_HEAD_WIDTH: f32 = 23.5;
const ARROW_SHOULDER: f32 = 0.05;
/// An arrow shorter than this many heads is drawn smaller as a whole.
const ARROW_SHORTEST: f32 = 1.8;

pub(super) const PIN: f32 = 28.0;
const PIN_RING: f32 = 1.75;
/// A pin that has not been dropped yet.
pub(super) const PIN_WAITING: f32 = 0.62;

/// Outline points one canvas holds before the next one starts.
const CHUNK: usize = 96;

pub(super) fn ink_color(color: InkColor) -> Color {
    let hex = match color {
        InkColor::Red => "#ff3b30",
        InkColor::Yellow => "#ffd60a",
        InkColor::Green => "#30d158",
        InkColor::Blue => "#0a84ff",
        InkColor::White => "#ffffff",
    };
    rune::color::hex(hex).unwrap_or(Color::WHITE)
}

/// Text on a disc of this ink.
pub(super) fn on_ink(color: InkColor) -> Color {
    match color {
        InkColor::Yellow | InkColor::White => Color::BLACK.alpha(0.86),
        InkColor::Red | InkColor::Green | InkColor::Blue => Color::WHITE,
    }
}

/// A pen stroke as it is drawn: finished parts that never change, one canvas
/// each, and the tail that does.
#[derive(Clone, Debug)]
pub(super) struct InkPaint {
    color: InkColor,
    chunks: Vec<Vec<Disc>>,
    tail: Vec<Disc>,
}

impl InkPaint {
    pub(super) fn new(color: InkColor) -> Self {
        Self {
            color,
            chunks: Vec::new(),
            tail: Vec::new(),
        }
    }

    /// Adds outline that will not change again. Each run of points starts
    /// where the last one ended.
    pub(super) fn add(&mut self, discs: &[Disc]) {
        if discs.is_empty() {
            return;
        }
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < CHUNK => chunk.extend(&discs[1..]),
            _ => self.chunks.push(discs.to_vec()),
        }
    }

    pub(super) fn set_tail(&mut self, discs: &[Disc]) {
        self.tail = discs.to_vec();
    }

    fn view(&self, scale: f32) -> Option<El> {
        let parts: Vec<&[Disc]> = self
            .chunks
            .iter()
            .map(Vec::as_slice)
            .chain([self.tail.as_slice()])
            .filter(|discs| !discs.is_empty())
            .collect();
        let bounds = parts.iter().map(|discs| bounds(discs)).reduce(|a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        })?;
        let origin = [snap_down(bounds[0], scale), snap_down(bounds[1], scale)];
        let size = [bounds[2] - origin[0], bounds[3] - origin[1]];
        let layer = |grow: f32, color: Color| {
            parts
                .iter()
                .enumerate()
                .map(move |(index, discs)| part(discs, origin, scale, grow, color, index))
                .collect::<Vec<_>>()
        };
        Some(
            el().key("ink")
                .pin(Some(origin[0]), Some(origin[1]), None, None)
                .size(size[0], size[1])
                .child(
                    // One group, so where two parts meet the edge is not
                    // darker.
                    el().key("edge")
                        .pin(Some(0.0), Some(0.0), None, None)
                        .size(size[0], size[1])
                        .opacity(EDGE_OPACITY)
                        .children(layer(EDGE, Color::BLACK)),
                )
                .children(layer(0.0, ink_color(self.color))),
        )
    }
}

/// `[left, top, right, bottom]` around some outline and its dark edge.
fn bounds(discs: &[Disc]) -> [f32; 4] {
    let mut out = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    for disc in discs {
        let reach = disc.radius + EDGE + 1.5;
        out[0] = out[0].min(disc.at[0] - reach);
        out[1] = out[1].min(disc.at[1] - reach);
        out[2] = out[2].max(disc.at[0] + reach);
        out[3] = out[3].max(disc.at[1] + reach);
    }
    out
}

/// Some outline as one canvas, cropped to it and placed within `origin`'s box
/// on a whole device pixel, so parts of one stroke never shift apart.
fn part(discs: &[Disc], origin: [f32; 2], scale: f32, grow: f32, color: Color, index: usize) -> El {
    let [left, top, right, bottom] = bounds(discs);
    let at = [snap_down(left, scale), snap_down(top, scale)];
    let local = |p: [f32; 2]| [p[0] - at[0], p[1] - at[1]];
    let mut shape = Shape::with_capacity(discs.len());
    if let [dot] = discs {
        let [x, y] = local(dot.at);
        let width = (dot.radius + grow) * 2.0;
        shape = shape.segment([x, y], [x + 0.01, y], width, LineCap::Round, color);
    }
    for pair in discs.windows(2) {
        let width = pair[0].radius + pair[1].radius + grow * 2.0;
        shape = shape.segment(
            local(pair[0].at),
            local(pair[1].at),
            width,
            LineCap::Round,
            color,
        );
    }
    canvas(shape)
        .key(format!("part{index}"))
        .pin(Some(at[0] - origin[0]), Some(at[1] - origin[1]), None, None)
        .size(right - at[0], bottom - at[1])
}

/// The arrow's outline from `from` to `to` and how round its corners are.
fn arrow_outline(from: [f32; 2], to: [f32; 2]) -> Option<(Vec<[f32; 2]>, f32)> {
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    let length = dx.hypot(dy);
    if length < 1.0 {
        return None;
    }
    let k = (length / (ARROW_HEAD_LENGTH * ARROW_SHORTEST)).min(1.0);
    let (ux, uy) = (dx / length, dy / length);
    let round = ARROW_ROUND * k;
    let head = ARROW_HEAD_LENGTH * k;
    // The rounded corners are a stroke around the outline, so the outline
    // stops half of it short of each end.
    let inset = round / 2.0;
    let wings = length - inset - head;
    let neck = wings + head * ARROW_SHOULDER;
    let body = (ARROW_BODY * k - round) / 2.0;
    let wing = ARROW_HEAD_WIDTH * k / 2.0 - inset;
    let at = |along: f32, across: f32| {
        [
            from[0] + ux * along - uy * across,
            from[1] + uy * along + ux * across,
        ]
    };
    let outline = vec![
        at(inset, 0.0),
        at(neck, body),
        at(wings, wing),
        at(length - inset, 0.0),
        at(wings, -wing),
        at(neck, -body),
    ];
    Some((outline, round))
}

fn arrow(from: [f32; 2], to: [f32; 2], color: Color, scale: f32) -> Option<El> {
    let (outline, round) = arrow_outline(from, to)?;
    let reach = round / 2.0 + EDGE + 1.5;
    let fold = |axis: usize, pick: fn(f32, f32) -> f32, start: f32| {
        outline.iter().map(|p| p[axis]).fold(start, pick)
    };
    let left = snap_down(fold(0, f32::min, f32::INFINITY) - reach, scale);
    let top = snap_down(fold(1, f32::min, f32::INFINITY) - reach, scale);
    let size = [
        fold(0, f32::max, f32::NEG_INFINITY) + reach - left,
        fold(1, f32::max, f32::NEG_INFINITY) + reach - top,
    ];
    let points: Vec<[f32; 2]> = outline.iter().map(|p| [p[0] - left, p[1] - top]).collect();
    let layer = |grow: f32, color: Color| {
        let mut path = Path::new().move_to(points[0]);
        for &point in &points[1..] {
            path = path.line_to(point);
        }
        let shape = Shape::new().fill_path(&path.close(), color).stroke_with(
            points.clone(),
            true,
            round + grow * 2.0,
            LineCap::Round,
            color,
        );
        canvas(shape)
            .pin(Some(0.0), Some(0.0), None, None)
            .size(size[0], size[1])
    };
    Some(
        el().key("arrow")
            .pin(Some(left), Some(top), None, None)
            .size(size[0], size[1])
            .child(layer(EDGE, Color::BLACK).key("edge").opacity(EDGE_OPACITY))
            .child(layer(0.0, color).key("body")),
    )
}

fn rectangle(from: [f32; 2], to: [f32; 2], color: Color) -> El {
    let half = FRAME_LINE / 2.0;
    let left = from[0].min(to[0]) - half;
    let top = from[1].min(to[1]) - half;
    let width = (to[0] - from[0]).abs() + FRAME_LINE;
    let height = (to[1] - from[1]).abs() + FRAME_LINE;
    let radius = FRAME_RADIUS.min(width / 2.0).min(height / 2.0);
    let frame = |grow: f32, color: Color| {
        el().pin(Some(EDGE - grow), Some(EDGE - grow), None, None)
            .size(width + grow * 2.0, height + grow * 2.0)
            .radius(radius + grow)
            .border((FRAME_LINE + grow * 2.0).min(width.min(height)), color)
    };
    el().key("rectangle")
        .pin(Some(left - EDGE), Some(top - EDGE), None, None)
        .size(width + EDGE * 2.0, height + EDGE * 2.0)
        .child(frame(EDGE, Color::BLACK).key("edge").opacity(EDGE_OPACITY))
        .child(frame(0.0, color).key("line"))
}

fn pin_style(p: Paint, number: u32) -> TextStyle {
    let size = match number {
        0..10 => 15.0,
        10..100 => 13.0,
        _ => 10.5,
    };
    let mut style = p.numeric(p.k.ty.ui_medium).lh(PIN);
    style.size = size;
    style
}

/// Room for a pin's ring and shadow at the recorded area's edge.
const PIN_ROOM: f32 = PIN / 2.0 + 2.0;

/// Where a pin's disc goes for the spot `at`: up and to the left, its edge on
/// the spot, because the pointer's arrow covers what is below and to the
/// right. Near the top or left edge it goes to the other side of the spot, and
/// in that corner beside it, where the arrow is narrowest.
pub(super) fn pin_centre([x, y]: [f32; 2], area: [f32; 2]) -> [f32; 2] {
    let slant = PIN / 2.0 * std::f32::consts::FRAC_1_SQRT_2;
    let (left, up) = (x - slant, y - slant);
    let centre = match (left >= PIN_ROOM, up >= PIN_ROOM) {
        (true, true) => [left, up],
        (false, true) => [x + slant, up],
        (true, false) => [left, y + slant],
        (false, false) => [x + PIN / 2.0, y],
    };
    // An area smaller than a pin has no room to choose.
    let inside = |at: f32, size: f32| at.min(size - PIN_ROOM).max(PIN_ROOM);
    [inside(centre[0], area[0]), inside(centre[1], area[1])]
}

/// How large a pin is drawn `landed` of the way into landing: no larger than
/// the recorded area has room for around `centre`.
fn landing_scale(landed: f32, centre: [f32; 2], area: [f32; 2]) -> f32 {
    let room = (0..2)
        .map(|axis| centre[axis].min(area[axis] - centre[axis]))
        .fold(f32::INFINITY, f32::min);
    let largest = (room / (PIN / 2.0)).max(1.0);
    (1.0 + 0.28 * (1.0 - landed).powi(3)).min(largest)
}

/// A numbered disc centred on `at`, dropped `since` seconds ago or, with
/// none, still following the pointer.
pub(super) fn pin(
    p: Paint,
    at: [f32; 2],
    number: u32,
    color: InkColor,
    since: Option<f64>,
    area: [f32; 2],
) -> El {
    let ring = match color {
        InkColor::White => Color::BLACK.alpha(0.55),
        _ => Color::WHITE,
    };
    let landed = since.map_or(0.0, |since| (since / LANDING).clamp(0.0, 1.0) as f32);
    let disc = el()
        .key("pin")
        .pin(Some(at[0] - PIN / 2.0), Some(at[1] - PIN / 2.0), None, None)
        .size(PIN, PIN)
        .radius(PIN / 2.0)
        .fill(ink_color(color))
        .border(PIN_RING, ring)
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 5.0,
            spread: 0.5,
            color: Color::BLACK.alpha(0.42),
            inset: false,
        })
        .center()
        .child(
            text(number.to_string())
                .font(pin_style(p, number))
                .color(on_ink(color)),
        );
    if since.is_some() && landed < 1.0 {
        disc.scale(landing_scale(landed, at, area))
    } else {
        disc
    }
}

/// One stroke, in local points.
pub(super) fn view(
    p: Paint,
    drawn: &Drawn,
    opacity: f32,
    now: f64,
    scale: f32,
    area: [f32; 2],
) -> Option<El> {
    let color = ink_color(drawn.color);
    let mark = match drawn.tool {
        Tool::Pen => drawn.ink.as_ref()?.view(scale)?,
        Tool::Arrow => arrow(drawn.from, drawn.to, color, scale)?,
        Tool::Rectangle => rectangle(drawn.from, drawn.to, color),
        Tool::Pin => pin(
            p,
            pin_centre(drawn.to, area),
            drawn.pin.unwrap_or_default(),
            drawn.color,
            drawn.ended.map(|at| now - at),
            area,
        ),
    };
    let waiting = drawn.tool == Tool::Pin && drawn.ended.is_none();
    let opacity = opacity * if waiting { PIN_WAITING } else { 1.0 };
    let mark = mark.key(format!("stroke{}", drawn.id)).a11y_hidden();
    Some(if opacity < 1.0 {
        mark.opacity(opacity)
    } else {
        mark
    })
}

/// A dot the size of the pen's tip in its colour: the pointer while drawing.
pub(super) fn cursor(color: InkColor) -> rune::Cursor {
    const SIDE: u32 = 32;
    const SCALE: f32 = 2.0;
    let ink = ink_color(color);
    let ring = match color {
        InkColor::White => [0.2; 3],
        _ => [1.0; 3],
    };
    let centre = SIDE as f32 / 2.0;
    let inner = (MAX_WIDTH / 2.0 + 0.6) * SCALE;
    let outer = inner + 1.5 * SCALE;
    let mut pixels = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let away = (x as f32 + 0.5 - centre).hypot(y as f32 + 0.5 - centre);
            let inside = |radius: f32| (radius - away + 0.5).clamp(0.0, 1.0);
            let (core, disc, shade) = (inside(inner), inside(outer), inside(outer + 1.5));
            let alpha = disc + (1.0 - disc) * shade * 0.4;
            let channel = |ink: f32, ring: f32| {
                let lit = ink * core + ring * (1.0 - core);
                let value = if alpha > 0.0 { lit * disc / alpha } else { 0.0 };
                (value * 255.0).round() as u8
            };
            pixels.extend([
                channel(ink.r, ring[0]),
                channel(ink.g, ring[1]),
                channel(ink.b, ring[2]),
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    rune::CursorImage::rgba(SIDE, SIDE, &pixels, [SIDE / 2; 2], SCALE)
        .map_or(rune::Cursor::Crosshair, rune::Cursor::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_arrows_tip_is_where_it_was_drawn_to() {
        for to in [[300.0, 40.0], [20.0, 10.0], [-80.0, -200.0]] {
            let from = [5.0, 5.0];
            let (outline, round) = arrow_outline(from, to).unwrap();
            let reach = outline
                .iter()
                .map(|p| {
                    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
                    let length = dx.hypot(dy);
                    ((p[0] - from[0]) * dx + (p[1] - from[1]) * dy) / length + round / 2.0 - length
                })
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(reach.abs() < 0.01, "{to:?} ends {reach} off");
        }
    }

    const AREA: [f32; 2] = [800.0, 500.0];

    fn from_spot(spot: [f32; 2]) -> [f32; 2] {
        let centre = pin_centre(spot, AREA);
        [centre[0] - spot[0], centre[1] - spot[1]]
    }

    #[test]
    fn a_pins_edge_touches_its_spot_and_leaves_the_number_to_the_pointer() {
        for spot in [[400.0, 250.0], [780.0, 480.0], [30.0, 30.0]] {
            let [dx, dy] = from_spot(spot);
            assert!(dx < 0.0 && dy < 0.0, "up and to the left of {spot:?}");
            assert!((dx.hypot(dy) - PIN / 2.0).abs() < 0.01, "{spot:?}");
        }
        assert!(from_spot([5.0, 250.0])[0] > 0.0, "at the left edge");
        assert!(from_spot([400.0, 5.0])[1] > 0.0, "at the top edge");
    }

    #[test]
    fn a_landing_pin_stays_inside_the_recording() {
        let mut largest = 1.0_f32;
        for spot in [
            [0.0, 0.0],
            [799.0, 499.0],
            [400.0, 3.0],
            [2.0, 250.0],
            [400.0, 250.0],
        ] {
            let centre = pin_centre(spot, AREA);
            for step in 0..=20 {
                let scale = landing_scale(step as f32 / 20.0, centre, AREA);
                largest = largest.max(scale);
                for axis in 0..2 {
                    let reach = PIN / 2.0 * scale;
                    assert!(centre[axis] >= reach, "{spot:?} at {scale}");
                    assert!(centre[axis] + reach <= AREA[axis], "{spot:?} at {scale}");
                }
            }
            assert_eq!(landing_scale(1.0, centre, AREA), 1.0);
        }
        assert!(largest > 1.25, "with room it still lands with a bounce");
    }

    /// The analysis covers this much around a pin's point.
    const PIN_REACH: f32 = 44.0;

    #[test]
    fn a_pin_is_whole_wherever_it_is_dropped() {
        let shadow = 6.5;
        for step in 0..=60 {
            for across in 0..=60 {
                let along = |k: i32, size: f32| (k as f32 * 0.9).min(size);
                for spot in [
                    [along(step, AREA[0]), along(across, AREA[1])],
                    [AREA[0] - along(step, AREA[0]), along(across, AREA[1])],
                    [along(step, AREA[0]), AREA[1] - along(across, AREA[1])],
                ] {
                    let centre = pin_centre(spot, AREA);
                    for axis in 0..2 {
                        let room = PIN / 2.0 + 1.9;
                        assert!(centre[axis] >= room, "{spot:?}");
                        assert!(centre[axis] <= AREA[axis] - room, "{spot:?}");
                    }
                    let [dx, dy] = from_spot(spot);
                    let reach = dx.hypot(dy) + PIN / 2.0 + shadow;
                    assert!(reach <= PIN_REACH, "{reach} from {spot:?}");
                }
            }
        }
    }

    #[test]
    fn a_short_arrow_is_a_small_arrow() {
        let width = |to: f32| {
            let (outline, _) = arrow_outline([0.0, 0.0], [to, 0.0]).unwrap();
            outline.iter().map(|p| p[1]).fold(0.0, f32::max)
        };
        assert!(width(12.0) < width(200.0) / 2.0);
        assert_eq!(width(200.0), width(900.0));
    }

    /// The pieces of a stroke meet: each starts with the point the last one
    /// ended on.
    #[test]
    fn the_parts_of_a_long_stroke_join_up() {
        let mut paint = InkPaint::new(InkColor::Red);
        let disc = |k: usize| Disc {
            at: [k as f32, 0.0],
            radius: 2.0,
        };
        let mut at = 0;
        for run in [3, 60, 90, 2, 200, 5] {
            let discs: Vec<Disc> = (at..=at + run).map(disc).collect();
            paint.add(&discs);
            at += run;
        }
        assert!(paint.chunks.len() > 1);
        for pair in paint.chunks.windows(2) {
            assert_eq!(pair[0].last(), pair[1].first());
        }
        let last = paint.chunks.last().and_then(|chunk| chunk.last());
        assert_eq!(last, Some(&disc(at)));
    }
}
