//! Drawing a [`Scene`]: everything but the target dimmed, a ring just outside
//! what would be recorded, a label with its size in pixels, and one hint line.
//! Changes land at once; a picker that glides is a picker that lies about
//! what a click takes.

use rune::{Color, El, TextStyle, el, row, text};

use super::super::super::controls::Paint;
use super::geometry::{Grid, Px};
use super::state::{Foot, Kind, Label, Notice, Scene};
use crate::capture::protocol::TargetKind;

/// The veil over what is not chosen.
const DIM: f32 = 0.42;
const CROSSHAIR: f32 = 0.45;
const CROSSHAIR_EDGE: f32 = 0.3;
const RING: f32 = 2.0;
/// The dark line outside the ring, so it reads on white too.
const RING_EDGE: f32 = 0.55;
const WINDOW_TINT: f32 = 0.08;
const LABEL_H: f32 = 28.0;
const LABEL_PX: f32 = 12.0;
const LABEL_GAP: f32 = 14.0;
const LABEL_MAX: f32 = 460.0;
const WORD_GAP: f32 = 8.0;
const MARGIN: f32 = 8.0;
const FOOT_H: f32 = 36.0;
const FOOT_PX: f32 = 16.0;
const FOOT_GAP: f32 = 16.0;
const FOOT_BOTTOM: f32 = 48.0;
const CAP_H: f32 = 20.0;
const CAP_PX: f32 = 6.0;

pub(super) fn draw(p: Paint, scene: &Scene, grid: &Grid, size: [f32; 2]) -> El {
    let mut layer = el()
        .key("scene")
        .absolute(0.0, 0.0)
        .size(size[0], size[1])
        .instant_changes()
        .children(veil(p, scene.target, grid, size));
    if let Some([x, y]) = scene.crosshair {
        layer = layer.children(crosshair(p, grid, [x, y], size));
    }
    if let Some((px, kind)) = scene.target {
        layer = layer.children(ring(p, grid.local(px), kind, size));
    }
    if let Some(label) = &scene.label {
        layer = layer.child(label_pill(p, label, scene.target, grid, size));
    }
    if let Some(foot) = &scene.foot {
        layer = layer.child(foot_pill(p, foot, size));
    }
    layer
}

/// Four bands around the target. Their edges are whole pixels, so they meet
/// without a seam.
fn veil(p: Paint, target: Option<(Px, Kind)>, grid: &Grid, [w, h]: [f32; 2]) -> Vec<El> {
    let band = |key: &'static str, x: f32, y: f32, bw: f32, bh: f32| {
        el().key(key)
            .absolute(x, y)
            .size(bw.max(0.0), bh.max(0.0))
            .fill(p.k.c.black.alpha(DIM))
            .a11y_hidden()
    };
    let Some((px, _)) = target else {
        return vec![band("veil", 0.0, 0.0, w, h)];
    };
    let [x, y, tw, th] = grid.local(px);
    vec![
        band("veil-top", 0.0, 0.0, w, y),
        band("veil-left", 0.0, y, x, th),
        band("veil-right", x + tw, y, w - x - tw, th),
        band("veil-bottom", 0.0, y + th, w, h - y - th),
    ]
}

/// `rect` grown by `by`, kept on the output so that a ring against its edge
/// moves inside instead of out of sight.
fn grown([x, y, w, h]: [f32; 4], by: f32, [sw, sh]: [f32; 2]) -> [f32; 4] {
    let (x0, y0) = ((x - by).max(0.0), (y - by).max(0.0));
    let (x1, y1) = ((x + w + by).min(sw), (y + h + by).min(sh));
    [x0, y0, x1 - x0, y1 - y0]
}

fn ring_color(p: Paint, kind: Kind) -> Color {
    match kind {
        Kind::Region | Kind::Held => p.k.c.white,
        Kind::Window | Kind::Output => p.k.c.border_focus,
    }
}

fn ring(p: Paint, target: [f32; 4], kind: Kind, size: [f32; 2]) -> Vec<El> {
    let framed = |key: &'static str, [x, y, w, h]: [f32; 4]| {
        el().key(key).absolute(x, y).size(w, h).a11y_hidden()
    };
    let color = ring_color(p, kind);
    let mut parts = Vec::with_capacity(11);
    if kind == Kind::Window {
        parts.push(framed("tint", target).fill(color.alpha(WINDOW_TINT)));
    }
    parts.push(
        framed("ring-edge", grown(target, RING + p.hair, size))
            .border(RING + p.hair, p.k.c.black.alpha(RING_EDGE)),
    );
    parts.push(framed("ring", grown(target, RING, size)).border(RING, color));
    if kind == Kind::Held {
        parts.extend(handles(p, target));
    }
    parts
}

/// Squares on the corners and edges of a region that can still be adjusted.
fn handles(p: Paint, [x, y, w, h]: [f32; 4]) -> Vec<El> {
    const SIDE: f32 = 8.0;
    let mut squares = Vec::with_capacity(8);
    for (row, fy) in [0.0, 0.5, 1.0].into_iter().enumerate() {
        for (column, fx) in [0.0, 0.5, 1.0].into_iter().enumerate() {
            if row == 1 && column == 1 {
                continue;
            }
            squares.push(
                el().key(format!("handle{row}{column}"))
                    .absolute(x + w * fx - SIDE / 2.0, y + h * fy - SIDE / 2.0)
                    .size(SIDE, SIDE)
                    .radius(2.0)
                    .fill(p.k.c.white)
                    .border(p.hair, p.k.c.black.alpha(RING_EDGE))
                    .a11y_hidden(),
            );
        }
    }
    squares
}

fn crosshair(p: Paint, grid: &Grid, at: [i32; 2], [w, h]: [f32; 2]) -> [El; 4] {
    let full = grid.full();
    // The last grid line is the output's edge; its pixel is the one before.
    let [x, y, ..] = grid.local(Px {
        x: at[0].min(full.w - 1),
        y: at[1].min(full.h - 1),
        w: 0,
        h: 0,
    });
    let line = |key: &'static str, [x, y, w, h]: [f32; 4], ink: Color| {
        el().key(key)
            .absolute(x, y)
            .size(w, h)
            .fill(ink)
            .a11y_hidden()
    };
    let light = p.k.c.white.alpha(CROSSHAIR);
    // A window under the pointer is not dimmed, and may be white.
    let dark = p.k.c.black.alpha(CROSSHAIR_EDGE);
    [
        line("cross-x-edge", [x + p.hair, 0.0, p.hair, h], dark),
        line("cross-y-edge", [0.0, y + p.hair, w, p.hair], dark),
        line("cross-x", [x, 0.0, p.hair, h], light),
        line("cross-y", [0.0, y, w, p.hair], light),
    ]
}

/// The OSD's capsule.
fn pill(p: Paint, key: &'static str, [x, y, w, h]: [f32; 4]) -> El {
    let (fill, border) = if p.k.dark {
        (p.k.c.black, p.k.c.white.alpha(0.16))
    } else {
        (p.k.c.bg_base, p.k.c.border_weak)
    };
    let mut pill = row()
        .key(key)
        .absolute(x, y)
        .size(w, h)
        .radius(h / 2.0)
        .center()
        .fill(fill)
        .border(p.hair, border);
    for shadow in &p.k.elevation.floating {
        pill = pill.box_shadow(*shadow);
    }
    pill
}

fn width(value: &str, style: TextStyle) -> f32 {
    if value.is_empty() {
        return 0.0;
    }
    rune::text::measure(value, &[], style, None).0.ceil()
}

fn dimensions([w, h]: [i32; 2]) -> String {
    format!("{w} \u{d7} {h}")
}

fn label_pill(
    p: Paint,
    label: &Label,
    target: Option<(Px, Kind)>,
    grid: &Grid,
    size: [f32; 2],
) -> El {
    let (name, title) = (p.k.ty.ui_medium, p.k.ty.ui);
    let figures = p.numeric(p.k.ty.ui_medium);
    let pixels = dimensions(label.size);
    let room = (size[0] - 2.0 * (MARGIN + LABEL_PX)).clamp(0.0, LABEL_MAX);
    let pixels_w = width(&pixels, figures);
    let gap_after = |w: f32| if w > 0.0 { WORD_GAP } else { 0.0 };
    let name_w = width(&label.name, name).min((room - pixels_w - WORD_GAP).max(0.0));
    let left = room - pixels_w - name_w - gap_after(name_w) - WORD_GAP;
    let title_w = width(&label.title, title).min(left.max(0.0));
    // A title cut to a letter or two says nothing.
    let title_w = if title_w < 24.0 { 0.0 } else { title_w };
    let inner = name_w + gap_after(name_w) + title_w + gap_after(title_w) + pixels_w;
    let pill_size = [inner + 2.0 * LABEL_PX, LABEL_H];
    let rect = target.map_or([0.0, 0.0, size[0], size[1]], |(px, _)| grid.local(px));
    let beside = label.beside.map(|[x, y]| {
        let [x, y, ..] = grid.local(Px { x, y, w: 0, h: 0 });
        [x, y]
    });
    let [x, y] = place_label(rect, pill_size, size, beside);
    let mut words = pill(p, "label", [x, y, pill_size[0], pill_size[1]]).gap(WORD_GAP);
    if name_w > 0.0 {
        words = words.child(
            text(&label.name)
                .font(name)
                .color(p.strong())
                .w(name_w)
                .truncate(),
        );
    }
    if title_w > 0.0 {
        words = words.child(
            text(&label.title)
                .font(title)
                .color(p.muted())
                .w(title_w)
                .truncate(),
        );
    }
    let ink = if name_w > 0.0 { p.muted() } else { p.strong() };
    words.child(text(&pixels).font(figures).color(ink).w(pixels_w).nowrap())
}

/// Where a label goes: centred on the target, or outside it beside a point.
/// In a corner of the output it moves along the target's edge, and covers the
/// target only when there is no room around it.
fn place_label(
    [x, y, w, h]: [f32; 4],
    [lw, lh]: [f32; 2],
    [sw, sh]: [f32; 2],
    beside: Option<[f32; 2]>,
) -> [f32; 2] {
    let keep = |v: f32, label: f32, limit: f32| v.min(limit - MARGIN - label).max(MARGIN).round();
    let Some([px, py]) = beside else {
        return [
            keep(x + (w - lw) / 2.0, lw, sw),
            keep(y + (h - lh) / 2.0, lh, sh),
        ];
    };
    let axis = |at: f32, start: f32, length: f32, label: f32| {
        let (after, before) = (at + LABEL_GAP, at - LABEL_GAP - label);
        if at >= start + length / 2.0 {
            [after, before]
        } else {
            [before, after]
        }
    };
    let ([x1, x2], [y1, y2]) = (axis(px, x, w, lw), axis(py, y, h, lh));
    let (above, below) = (y - LABEL_GAP - lh, y + h + LABEL_GAP);
    let (left, right) = (x - LABEL_GAP - lw, x + w + LABEL_GAP);
    let clear = |[lx, ly]: [f32; 2]| lx >= x + w || lx + lw <= x || ly >= y + h || ly + lh <= y;
    [
        [x1, y1],
        [x2, y1],
        [x1, y2],
        [px - lw, above],
        [px - lw, below],
        [left, py - lh],
        [right, py - lh],
    ]
    .into_iter()
    .map(|[lx, ly]| [keep(lx, lw, sw), keep(ly, lh, sh)])
    .find(|&place| clear(place))
    .unwrap_or_else(|| [keep(x2, lw, sw), keep(y2, lh, sh)])
}

/// A key and what it does; without a key, a plain phrase.
type Tip = (&'static str, &'static str);

fn tips(foot: &Foot) -> &'static [Tip] {
    match foot {
        Foot::Hint(TargetKind::Region) => &[
            ("", "Drag a region or click a window"),
            ("Space", "focused window"),
            ("Ctrl A", "whole output"),
            ("Esc", "cancel"),
            // Last, as the first to go where there is no room.
            ("Shift", "hold to adjust"),
        ],
        Foot::Hint(TargetKind::Window) => &[
            ("", "Click a window"),
            ("Space", "focused window"),
            ("Esc", "cancel"),
        ],
        Foot::Hint(TargetKind::Monitor) => &[("", "Click an output"), ("Esc", "cancel")],
        Foot::Adjusting => &[
            ("", "Drag to adjust"),
            ("Enter", "record"),
            ("Esc", "cancel"),
        ],
        Foot::Notice(_) => &[],
    }
}

fn notice_text(notice: &Notice) -> String {
    match notice {
        Notice::NoPosition(name) => {
            format!("niri does not say where {name} is. Drag a region over it instead.")
        }
        Notice::OutOfSight(name) => format!("Too little of {name} is on screen."),
        Notice::NoFocus => "No window has the focus.".into(),
        Notice::NoWindowHere => "No window here. Drag to choose a region.".into(),
    }
}

fn foot_pill(p: Paint, foot: &Foot, size: [f32; 2]) -> El {
    let phrase = p.k.ty.ui;
    let cap = p.k.ty.small_medium;
    let room = (size[0] - 2.0 * (MARGIN + FOOT_PX)).max(0.0);
    let (inner, children) = if let Foot::Notice(notice) = foot {
        let said = notice_text(notice);
        let w = width(&said, phrase).min(room);
        let line = text(&said)
            .font(phrase)
            .color(p.warning())
            .role("status")
            .w(w)
            .truncate();
        (w, vec![line])
    } else {
        let mut inner = 0.0;
        let mut children = Vec::new();
        for &(key, does) in tips(foot) {
            let does_w = width(does, phrase);
            let cap_w = width(key, cap) + 2.0 * CAP_PX;
            let tip_w = if key.is_empty() {
                does_w
            } else {
                cap_w + CAP_PX + does_w
            };
            let lead = if children.is_empty() { 0.0 } else { FOOT_GAP };
            // A narrow output keeps the first tips.
            if inner + lead + tip_w > room {
                break;
            }
            inner += lead + tip_w;
            let mut tip = row().key(does).center_y().gap(CAP_PX).w(tip_w);
            if !key.is_empty() {
                tip = tip.child(
                    row()
                        .center()
                        .size(cap_w, CAP_H)
                        .radius(p.k.radius.sm)
                        .fill(p.text().alpha(0.12))
                        .child(text(key).font(cap).color(p.strong()).nowrap()),
                );
            }
            let ink = if key.is_empty() { p.text() } else { p.muted() };
            children.push(tip.child(text(does).font(phrase).color(ink).nowrap()));
        }
        (inner, children)
    };
    let w = inner + 2.0 * FOOT_PX;
    let x = ((size[0] - w) / 2.0).round();
    let y = (size[1] - FOOT_BOTTOM - FOOT_H).max(MARGIN).round();
    pill(p, "foot", [x, y, w, FOOT_H])
        .gap(FOOT_GAP)
        .children(children)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: [f32; 2] = [1000.0, 600.0];
    const LABEL: [f32; 2] = [100.0, 28.0];

    fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    #[test]
    fn a_region_label_stays_outside_the_region_when_there_is_room() {
        let region = [300.0, 200.0, 200.0, 150.0];
        for corner in [
            [300.0, 200.0],
            [500.0, 200.0],
            [300.0, 350.0],
            [500.0, 350.0],
        ] {
            let [x, y] = place_label(region, LABEL, SCREEN, Some(corner));
            assert!(
                !overlaps([x, y, LABEL[0], LABEL[1]], region),
                "{corner:?} put it at {x},{y}"
            );
        }
    }

    #[test]
    fn a_label_does_not_cover_a_small_region_in_a_corner() {
        for (x, y) in [(0.0, 0.0), (936.0, 0.0), (0.0, 536.0), (936.0, 536.0)] {
            let region = [x, y, 64.0, 64.0];
            for corner in [[x, y], [x + 64.0, y], [x, y + 64.0], [x + 64.0, y + 64.0]] {
                let [lx, ly] = place_label(region, LABEL, SCREEN, Some(corner));
                assert!(
                    !overlaps([lx, ly, LABEL[0], LABEL[1]], region),
                    "{region:?} from {corner:?} put it at {lx},{ly}"
                );
            }
        }
    }

    #[test]
    fn a_label_never_leaves_the_output() {
        for region in [
            [0.0, 0.0, 64.0, 64.0],
            [936.0, 536.0, 64.0, 64.0],
            [0.0, 0.0, 1000.0, 600.0],
        ] {
            for fx in [0.0, 1.0] {
                for fy in [0.0, 1.0] {
                    let at = [region[0] + region[2] * fx, region[1] + region[3] * fy];
                    for beside in [None, Some(at)] {
                        let [x, y] = place_label(region, LABEL, SCREEN, beside);
                        assert!(x >= MARGIN && x + LABEL[0] <= SCREEN[0] - MARGIN);
                        assert!(y >= MARGIN && y + LABEL[1] <= SCREEN[1] - MARGIN);
                    }
                }
            }
        }
    }

    #[test]
    fn the_region_hint_tells_of_shift_and_gives_it_up_first() {
        let tips = tips(&Foot::Hint(TargetKind::Region));
        assert_eq!(tips.last().map(|tip| tip.0), Some("Shift"));
    }

    #[test]
    fn a_ring_against_the_edge_stays_in_sight() {
        assert_eq!(
            grown([0.0, 100.0, 1000.0, 500.0], 2.0, SCREEN),
            [0.0, 98.0, 1000.0, 502.0]
        );
    }
}
