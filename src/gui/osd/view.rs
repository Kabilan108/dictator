//! Drawing the island: floating, a capsule round all over; attached, one
//! surface on its edge, square where it meets the edge and round elsewhere,
//! with concave fillets that blend it into the edge. Each content layer is
//! laid out at its own state's size and centred in the surface, which clips
//! it while the shape morphs. The dot scope is drawn once, over the layers,
//! wherever the motion has slid it.
//!
//! A live preview is written on the slate, a second component clear of the
//! island on the side away from the edge: a translucent smoked-glass surface
//! with a top-lit rim, a fixed text column, and a caret in the record light's
//! red that breathes with it. Unsettled words are muted over a dotted rule,
//! the scope's dots again; words that rolled out leave an ellipsis hanging in
//! the margin.

use rune::{
    Color, Cx, El, LineCap, Path, ScreenEdge, Shadow, Shape, Span, TextStyle, canvas, el, row, text,
};

use super::super::controls::Paint;
use super::Island;
use super::model::{Mode, Model, PreviewText};
use super::motion::{Content, Fit, Layer};
use super::scope::{COLUMNS, Dot, ROWS};
use super::slate::{self, Column, INK_FLOOR, Line, Slate};

/// The overlay surface: room for the tallest island with the slate beside
/// it, a floating island's gap, and their shadows.
pub(super) const SURFACE: (f32, f32) = (560.0, 208.0);
const PILL_H: f32 = 40.0;
const PAD: f32 = 16.0;
const GAP: f32 = 12.0;
const RADIUS_MAX: f32 = 22.0;
/// The concave fillets where the island leaves the edge.
const FILLET: f32 = 10.0;
const DOT: f32 = 8.0;
const DOT_BOX: f32 = 18.0;
const BADGE: f32 = 22.0;
/// The dot scope: dot spacing and size, and the bloom drawn under it.
const PITCH: f32 = 6.0;
const SCOPE_DOT: f32 = 3.2;
const GLOW_DOT: f32 = 7.0;
const GLOW_BLUR: f32 = 2.2;
const SCOPE_W: f32 = COLUMNS as f32 * PITCH;
const SCOPE_H: f32 = PILL_H;
/// Room either side of the scope for the newest column's bloom.
const BLOOM_ROOM: f32 = 6.0;
/// The widest a transcript or error line runs before it wraps.
const LINE_MAX: f32 = 340.0;
const LINE_H: f32 = 18.0;
/// The transcript and error lines the tall states show before an ellipsis.
const MAX_LINES: usize = 2;
const TALL_PAD_Y: f32 = 12.0;
/// The slate: its width never follows the words. A row is half the pill's
/// height, so one row of slate stands as tall as the pill.
const SLATE_W: f32 = 440.0;
const SLATE_ROW: f32 = PILL_H / 2.0;
const SLATE_PAD_X: f32 = 24.0;
const SLATE_PAD_Y: f32 = 10.0;
pub(super) const SLATE_TEXT_W: f32 = SLATE_W - SLATE_PAD_X * 2.0;
const SLATE_RADIUS: f32 = 14.0;
/// The desktop showing between the island and the slate.
const SLATE_GAP: f32 = 12.0;
/// How far behind the island a docked slate tucks, and how much of its
/// width and height it keeps there.
const SLATE_TUCK: f32 = 12.0;
const DOCKED_W: f32 = 0.8;
const DOCKED_H: f32 = 0.6;
/// The margin the rolled-history mark hangs in, left of the text column.
const HANG: f32 = 16.0;
const HANG_GAP: f32 = 4.0;
/// The caret, and the room it needs past a full line.
const CARET_W: f32 = 2.0;
const CARET_H: f32 = 14.0;
const CARET_GAP: f32 = 3.0;
const CARET_ROOM: f32 = 10.0;
/// How wide the write row's newest words fade in behind the caret.
const REVEAL: f32 = 10.0;
/// The dotted rule under unsettled words: its pitch, dot and drop below
/// the row's top.
const RULE_PITCH: f32 = 4.0;
const RULE_DOT: f32 = 1.5;
const RULE_Y: f32 = 18.5;
/// How far the line above the write row steps back towards muted ink.
const HISTORY_INK: f32 = 0.3;
/// What marks words that rolled out above the top line.
const ELLIPSIS: &str = "\u{2026}";
/// One breath of the record light and the caret, in seconds.
const BREATH: f64 = 1.4;

fn time_style(p: Paint) -> TextStyle {
    p.numeric(p.k.ty.ui_medium)
}

fn label_style(p: Paint) -> TextStyle {
    p.k.ty.ui
}

fn provider_style(p: Paint) -> TextStyle {
    p.k.ty.small
}

fn line_style(p: Paint) -> TextStyle {
    p.k.ty.ui.lh(LINE_H)
}

fn slate_style(p: Paint) -> TextStyle {
    p.k.ty.body.lh(SLATE_ROW)
}

/// The advance of `text` on a slate row.
pub(super) fn slate_advance(p: Paint, text: &str) -> f32 {
    rune::text::advance(text, slate_style(p))
}

fn measure(value: &str, style: TextStyle, max_width: Option<f32>) -> (f32, f32) {
    rune::text::measure(value, &[], style, max_width)
}

/// `m:ss`, the way a stopwatch reads.
pub(super) fn clock(milliseconds: i64) -> String {
    let seconds = milliseconds.max(0) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// How `content` lays out: one row, or a badge beside a line or two.
/// `elapsed_ms` is the recording's clock.
pub(super) fn fit(content: &Content, p: Paint, elapsed_ms: i64) -> Fit {
    match content {
        Content::Recording { provider } => {
            let time = measure(&clock(elapsed_ms), time_style(p), None).0;
            let lead = provider.as_ref().map_or(0.0, |name| {
                measure(name, provider_style(p), None).0 + GAP + p.hair + GAP
            });
            let scope = PAD + lead + DOT_BOX + GAP;
            Fit {
                size: ((scope + SCOPE_W + GAP + time + PAD).ceil(), PILL_H),
                scope: Some(scope),
            }
        }
        Content::Transcribing { duration_ms } => {
            let label = measure("Transcribing", label_style(p), None).0;
            let time = measure(&clock(*duration_ms), time_style(p), None).0;
            let width = PAD * 2.0 + SCOPE_W + GAP + label + GAP + time;
            Fit {
                size: (width.ceil(), PILL_H),
                scope: Some(PAD),
            }
        }
        Content::Pasted { transcript: None } => {
            let label = measure("Pasted", label_style(p), None).0;
            Fit {
                size: ((PAD * 2.0 + BADGE + 10.0 + label).ceil(), PILL_H),
                scope: None,
            }
        }
        Content::Pasted {
            transcript: Some(line),
        }
        | Content::Failed { message: line } => {
            let (width, height) = measure(line, line_style(p), Some(LINE_MAX));
            let height = height.min(LINE_H * MAX_LINES as f32);
            Fit {
                size: (
                    (PAD * 2.0 + BADGE + GAP + width).ceil(),
                    (height + TALL_PAD_Y * 2.0).max(PILL_H).ceil(),
                ),
                scope: None,
            }
        }
    }
}

/// The island's own surface colour, and the tint an error mixes in.
fn surface(p: Paint, tint: f32) -> Color {
    let base = if p.k.dark { p.k.c.black } else { p.k.c.bg_base };
    base.mix(p.danger(), 0.15 * tint.clamp(0.0, 1.0))
}

pub(super) fn view(island: &Island, cx: &mut Cx<Island>) -> El {
    let dark = island.dark.unwrap_or_else(|| cx.system_dark());
    let p = Paint::new(dark, cx.env().scale);
    let placement = island.placement;
    let motion = &island.motion;
    let height = motion.height.x;
    let width = if placement.attached() {
        motion.width.x.max(0.0)
    } else {
        motion.width.x.max(height)
    };
    let root = el()
        .key("osd")
        .size(SURFACE.0, SURFACE.1)
        .instant_changes()
        .role("status")
        .label(status(&island.model));
    if island.first_frame.is_some() {
        return root.child(warm_up(island, p));
    }
    if height < 0.25 || motion.fade.x < 0.005 {
        return root;
    }
    let left = ((SURFACE.0 - width) / 2.0).round();
    let top = placement.top(height, SURFACE.1) + placement.away() * motion.rise.x;
    let corners = placement.corners((height / 2.0).min(RADIUS_MAX));
    let fill = surface(p, motion.tint.x);
    let elapsed = island.model.elapsed_ms(island.now);
    let mut body = el()
        .key("island")
        .pin(Some(left), Some(top), None, None)
        .size(width, height)
        .corners(corners)
        .fill(fill)
        .clip_corners(corners);
    if motion.fade.x < 1.0 {
        body = body.opacity(motion.fade.x.clamp(0.0, 1.0));
    }
    if motion.tint.x > 0.01 {
        body = body.border(p.hair, p.k.c.danger.border.alpha(motion.tint.x));
    } else if !p.k.dark {
        body = body.border(p.hair, p.k.c.border_weak);
    }
    for shadow in &p.k.elevation.floating {
        body = body.box_shadow(*shadow);
    }
    let layers = motion
        .layers
        .iter()
        .map(|layer| place(island, p, layer, (width, height), elapsed));
    let mut body = body.children(layers);
    if motion.scope.x > 0.005 {
        let (opacity, lift, blur) = arrival(motion.scope.x, motion.scope_leaving());
        let mut scope = scope(island, p)
            .pin(
                Some((width / 2.0 + motion.scope_x.x - BLOOM_ROOM).round()),
                Some((height - PILL_H) / 2.0 + lift * placement.away()),
                None,
                None,
            )
            .opacity(opacity);
        if blur > 0.05 {
            scope = scope.blur(blur);
        }
        body = body.child(scope);
    }
    // Under the island, which it docks behind.
    let root = root
        .children(docked_slate(island, p, top, (width, height)))
        .child(body);
    if placement.attached() {
        root.child(fillets(placement.edge(), left, width, height, fill))
    } else {
        root
    }
}

fn status(model: &Model) -> &'static str {
    match model.mode {
        Mode::Recording { .. } => "Recording",
        Mode::Transcribing { .. } => "Transcribing",
        Mode::Pasted { .. } => "Pasted",
        Mode::Failed { .. } => "Dictation failed",
        _ => "",
    }
}

/// The concave corners either side of where the island meets its edge.
fn fillets(edge: ScreenEdge, left: f32, width: f32, height: f32, fill: Color) -> El {
    let size = FILLET.min(height * 0.5);
    let k = 0.552_285 * size;
    let right = left + width;
    let (top, y): (f32, fn(f32) -> f32) = match edge {
        ScreenEdge::Top => (0.0, |y| y),
        ScreenEdge::Bottom => (SURFACE.1 - FILLET, |y| FILLET - y),
    };
    let ear = |side: f32, x: f32| {
        Path::new()
            .move_to([x, y(0.0)])
            .line_to([x, y(size)])
            .cubic_to(
                [x, y(size - k)],
                [x + side * (size - k), y(0.0)],
                [x + side * size, y(0.0)],
            )
            .close()
    };
    let shape = Shape::new()
        .fill_path(&ear(-1.0, left), fill)
        .fill_path(&ear(1.0, right), fill);
    canvas(shape)
        .key("fillets")
        .pin(Some(0.0), Some(top), None, None)
        .size(SURFACE.0, FILLET)
        .a11y_hidden()
}

/// Every content, blurred and all but transparent, drawn in the frame the
/// island waits on before it shows: the renderer builds its pipelines and
/// glyphs here instead of stalling the first time each state arrives.
fn warm_up(island: &Island, p: Paint) -> El {
    let contents = [
        Content::Recording {
            provider: Some("openai".into()),
        },
        Content::Transcribing { duration_ms: 0 },
        Content::Pasted {
            transcript: Some("The quick brown fox jumps over the lazy dog, 0123456789.".into()),
        },
        Content::Pasted { transcript: None },
        Content::Failed {
            message: "Transcription failed".into(),
        },
    ];
    let layers = contents.into_iter().map(|content| {
        let layer = Layer::settled(content);
        let (width, height) = fit(&layer.content, p, 0).size;
        content_of(island, p, &layer)
            .size(width, height)
            .pin(Some(0.0), Some(0.0), None, None)
            .blur(2.0)
    });
    let far_side = if island.placement.away() > 0.0 {
        SURFACE.1 - PILL_H * 2.0
    } else {
        0.0
    };
    el().key("warm-up")
        .size(SURFACE.0, PILL_H * 2.0)
        .pin(Some(0.0), Some(far_side), None, None)
        .fill(surface(p, 1.0))
        .opacity(0.01)
        .a11y_hidden()
        .children(layers)
        .child(scope(island, p).blur(1.0))
        .child(
            slate_body(p, &sample_slate(p), 0.0, slate_size(ROWS_MAX), 1.0)
                .pin(Some(0.0), Some(0.0), None, None)
                .blur(2.0),
        )
}

/// A full slate with every mark on it: settled and unsettled words, the
/// dotted rule, the caret and the rolled-history mark.
fn sample_slate(p: Paint) -> Slate {
    let advance = |text: &str| slate_advance(p, text);
    let column = Column {
        width: SLATE_TEXT_W,
        advance: &advance,
    };
    let sample = PreviewText {
        seq: 0,
        stable: "The quick brown fox jumps over the lazy dog, then packs my box with five \
                 dozen liquor jugs: 0123456789."
            .into(),
        tentative: "Sphinx of black quartz".into(),
        truncated: true,
    };
    Slate::settled(&sample, &column)
}

const ROWS_MAX: f32 = slate::ROWS as f32;

/// A slate `rows` tall.
fn slate_size(rows: f32) -> (f32, f32) {
    (SLATE_W, rows * SLATE_ROW + SLATE_PAD_Y * 2.0)
}

/// The slate where its motion has it: out beside the island, clear of it by
/// a gap, or part of the way to its dock behind it. `top`, `width` and
/// `height` are the island's.
fn docked_slate(island: &Island, p: Paint, top: f32, (width, height): (f32, f32)) -> Option<El> {
    let slate = &island.motion.slate;
    let out = slate.presence.x;
    if out < 0.005 || slate.lines.is_empty() {
        return None;
    }
    let full = slate_size(slate.rows.x);
    let docked = width.min(SLATE_W) * DOCKED_W;
    let size = (
        docked + (full.0 - docked) * out,
        full.1 * (DOCKED_H + (1.0 - DOCKED_H) * out),
    );
    let gap = SLATE_GAP * out - SLATE_TUCK * (1.0 - out).max(0.0);
    let y = if island.placement.away() < 0.0 {
        top - gap - size.1
    } else {
        top + height + gap
    };
    let shown = if slate.leaving() { out } else { out * 2.5 };
    let written = ((out - 0.5) / 0.4).clamp(0.0, 1.0);
    Some(
        slate_body(p, slate, island.now, size, written)
            .pin(Some((SURFACE.0 - size.0) / 2.0), Some(y), None, None)
            .opacity(shown.clamp(0.0, 1.0) * island.motion.fade.x.clamp(0.0, 1.0)),
    )
}

/// The slate's smoked-glass shell, with its page centred in it so the words
/// keep their place while the shell springs.
fn slate_body(p: Paint, slate: &Slate, now: f64, size: (f32, f32), written: f32) -> El {
    let dim = slate.dim.x.clamp(0.0, 1.0);
    let mut body = el()
        .key("slate")
        .size(size.0, size.1)
        .radius(SLATE_RADIUS)
        .continuous_corners()
        .clip_corners([SLATE_RADIUS; 4]);
    if p.k.dark {
        let glass = p.k.c.bg_base.mix(p.k.c.black, 0.36).alpha(0.84);
        let rim_top = 0.25 - 0.08 * dim;
        let rim_bottom = 0.08 - 0.02 * dim;
        body = body
            .fill(glass)
            .gradient(
                p.k.c.white.alpha(0.068 - 0.022 * dim),
                p.k.c.black.alpha(0.055),
            )
            .border_gradient(
                p.hair,
                p.k.c.white.alpha(rim_top),
                p.k.c.white.alpha(rim_bottom),
            )
            .box_shadow(Shadow {
                x: 0.0,
                y: 8.0,
                blur: 22.0,
                spread: -3.0,
                color: p.k.c.black.alpha(0.42),
                inset: false,
            })
            .box_shadow(Shadow {
                x: 0.0,
                y: 2.0,
                blur: 6.0,
                spread: 0.0,
                color: p.k.c.black.alpha(0.26),
                inset: false,
            })
            .box_shadow(Shadow {
                x: 0.0,
                y: 1.0,
                blur: 0.0,
                spread: 0.0,
                color: p.k.c.white.alpha(0.11 - 0.04 * dim),
                inset: true,
            });
    } else {
        let glass = p.k.c.bg_base.mix(p.k.c.layer_01, 0.30).alpha(0.90);
        body = body
            .fill(glass)
            .gradient(
                p.k.c.white.alpha(0.42 - 0.12 * dim),
                p.k.c.black.alpha(0.015),
            )
            .border_gradient(
                p.hair,
                p.k.c.white.alpha(0.94 - 0.18 * dim),
                p.k.c.black.alpha(0.13),
            )
            .box_shadow(Shadow {
                x: 0.0,
                y: 8.0,
                blur: 20.0,
                spread: -2.0,
                color: p.k.c.black.alpha(0.12),
                inset: false,
            })
            .box_shadow(Shadow {
                x: 0.0,
                y: 2.0,
                blur: 6.0,
                spread: 0.0,
                color: p.k.c.black.alpha(0.07),
                inset: false,
            })
            .box_shadow(Shadow {
                x: 0.0,
                y: 0.0,
                blur: 0.0,
                spread: 0.5,
                color: p.k.c.black.alpha(0.11),
                inset: false,
            })
            .box_shadow(Shadow {
                x: 0.0,
                y: 1.0,
                blur: 0.0,
                spread: 0.0,
                color: p.k.c.white.alpha(0.85 - 0.20 * dim),
                inset: true,
            });
    }
    body.child(
        page(p, slate, now)
            .pin(
                Some((size.0 - SLATE_TEXT_W) / 2.0 - HANG),
                Some(0.0),
                None,
                None,
            )
            .opacity(written),
    )
}

/// The slate's words: its lines on their rows, the dotted rule under the
/// unsettled ones, the caret after the newest and the mark for those that
/// rolled out. Its text column starts [`HANG`] in.
fn page(p: Paint, slate: &Slate, now: f64) -> El {
    let rows = slate.rows.x;
    let top = slate.top();
    let bottom = slate.lines.last().map_or(top, |line| line.number);
    let dim = slate.dim.x.clamp(0.0, 1.0);
    let inked = INK_FLOOR + (1.0 - INK_FLOOR) * slate.ink.x.clamp(0.0, 1.0);
    let size = (
        HANG + SLATE_TEXT_W + CARET_ROOM,
        rows * SLATE_ROW + SLATE_PAD_Y * 2.0,
    );
    let mut page = el().key("page").size(size.0, size.1);
    let mut rule = Shape::new();
    for line in slate.gone.iter().chain(&slate.lines) {
        let row = (line.number - top) as f32 + slate.roll.x;
        // A line fades as it rolls out of the top row or up into the last.
        let presence = (row + 1.0).min(rows - row).clamp(0.0, 1.0);
        if presence < 0.01 {
            continue;
        }
        let y = SLATE_PAD_Y + row * SLATE_ROW;
        let newest = line.number == bottom;
        let depth = match bottom - line.number {
            0 => 0.0,
            1 => slate.recede.x.clamp(0.0, 1.0),
            _ => 1.0,
        };
        let words = line_of(p, line, depth, dim, inked)
            .key(format!("line{}", line.number))
            .opacity(presence);
        // The write row's words show up to the caret, which writes them.
        let written = if newest {
            slate.caret_x.x.min(line.width)
        } else {
            line.width
        };
        page = page.child(if newest {
            el().key("write-row")
                .pin(Some(HANG), Some(y), None, None)
                .size((written + REVEAL).max(0.0), SLATE_ROW)
                .clip_fade_linear(0.0, 0.0, REVEAL, 0.0)
                .child(words.pin(Some(0.0), Some(0.0), None, None))
        } else {
            words.pin(Some(HANG), Some(y), None, None)
        });
        let ink = p.muted().alpha(0.8 * (1.0 - dim) * presence);
        let mut x = (line.tentative_x / RULE_PITCH).ceil() * RULE_PITCH + RULE_DOT / 2.0;
        while line.tentative < line.text.len() && x <= written - RULE_DOT / 2.0 {
            rule = dot_at(rule, [HANG + x, y + RULE_Y], RULE_DOT, ink);
            x += RULE_PITCH;
        }
    }
    let rolled = slate.rolled.x.clamp(0.0, 1.0);
    let mark = (rolled > 0.01).then(|| {
        text(ELLIPSIS)
            .key("rolled")
            .font(slate_style(p))
            .color(p.faint())
            .opacity(rolled)
            .a11y_hidden()
            .pin(
                Some(HANG - HANG_GAP - slate_advance(p, ELLIPSIS)),
                Some(SLATE_PAD_Y),
                None,
                None,
            )
    });
    page.children(mark)
        .child(
            canvas(rule)
                .key("rule")
                .pin(Some(0.0), Some(0.0), None, None)
                .size(size.0, size.1)
                .a11y_hidden(),
        )
        .children(caret(p, slate, now))
}

/// One line's words: settled ones in strong ink, a step back for the line
/// above the write row by its `depth`; unsettled ones muted. The final pass
/// mutes them all by `dim`, and the words new to the latest preview are
/// `inked` of the way in. All three run 0 to 1.
fn line_of(p: Paint, line: &Line, depth: f32, dim: f32, inked: f32) -> El {
    let settled = p
        .strong()
        .mix(p.muted(), HISTORY_INK * depth)
        .mix(p.muted(), dim);
    let end = line.text.len();
    let mut cuts = vec![line.tentative.min(end), line.fresh.min(end), end];
    cuts.sort_unstable();
    cuts.dedup();
    let spans: Vec<Span> = cuts
        .windows(2)
        .map(|range| {
            let ink = if range[0] >= line.tentative {
                p.muted()
            } else {
                settled
            };
            let ink = if range[0] >= line.fresh {
                ink.alpha(inked)
            } else {
                ink
            };
            Span::new(range[0], range[1]).color(ink)
        })
        .collect();
    text(&line.text)
        .font(slate_style(p))
        .color(settled)
        .spans(spans)
}

/// How lit the record light and the caret are at `now`, 0 to 1: one breath
/// for both.
fn breath(now: f64) -> f32 {
    (0.5 + 0.5 * (now * std::f64::consts::TAU / BREATH).cos()) as f32
}

/// The caret after the newest word, in the record light's red and breathing
/// with it, over a soft bloom. It rides the newest line's row and goes out
/// for the final pass.
fn caret(p: Paint, slate: &Slate, now: f64) -> Option<El> {
    let row = (slate.lines.len() as f32 - 1.0) + slate.roll.x;
    let lit = (1.0 - slate.dim.x) * (slate.rows.x - row).clamp(0.0, 1.0);
    if lit < 0.01 {
        return None;
    }
    let breath = breath(now);
    let bloom = if p.k.dark { 0.5 } else { 0.22 };
    let x = HANG + slate.caret_x.x + CARET_GAP;
    let y = SLATE_PAD_Y + row * SLATE_ROW + (SLATE_ROW - CARET_H) / 2.0;
    let bar = |grow: f32, alpha: f32| {
        el().size(CARET_W + grow * 2.0, CARET_H + grow * 2.0)
            .radius(CARET_W / 2.0 + grow)
            .fill(p.danger().alpha(alpha * lit))
            .pin(Some(x - grow), Some(y - grow), None, None)
            .a11y_hidden()
    };
    Some(
        el().key("caret")
            .a11y_hidden()
            .child(bar(2.0, bloom * breath).blur(2.5))
            .child(bar(0.0, 0.55 + 0.45 * breath)),
    )
}

/// How far along arriving or leaving something is: its opacity, how far it
/// has slid (towards the edge, in points) and its blur.
fn arrival(presence: f32, leaving: bool) -> (f32, f32, f32) {
    if leaving {
        let left = presence.clamp(0.0, 1.0);
        (left, -(1.0 - left) * 5.0, (1.0 - left) * 4.0)
    } else {
        (presence.clamp(0.0, 1.0), (1.0 - presence) * 10.0, 0.0)
    }
}

/// A content layer at its own size, centred in the island, faded and slid
/// by how far it has arrived or left: in from away from the edge, out
/// towards it.
fn place(island: &Island, p: Paint, layer: &Layer, island_size: (f32, f32), elapsed: i64) -> El {
    let (width, height) = fit(&layer.content, p, elapsed).size;
    let (opacity, lift, blur) = arrival(layer.presence.x, layer.leaving());
    let mut placed = content_of(island, p, layer)
        .size(width, height)
        .pin(
            Some(((island_size.0 - width) / 2.0).round()),
            Some((island_size.1 - height) / 2.0 + lift * island.placement.away()),
            None,
            None,
        )
        .opacity(opacity);
    if blur > 0.05 {
        placed = placed.blur(blur);
    }
    placed
}

/// Where the dot scope sits in a layout; the scope itself is drawn on top.
fn scope_slot() -> El {
    el().w(SCOPE_W).h(SCOPE_H).a11y_hidden()
}

/// A content's own row.
fn content_of(island: &Island, p: Paint, layer: &Layer) -> El {
    let now = island.now;
    let since = (now - layer.born).max(0.0);
    match &layer.content {
        Content::Recording { provider } => {
            let provider = provider.as_ref().map(|name| {
                row()
                    .key("provider")
                    .gap(GAP)
                    .center_y()
                    .child(text(name).font(provider_style(p)).color(p.faint()))
                    .child(el().w(p.hair).h(14.0).fill(p.k.c.border_base))
            });
            row()
                .key("recording")
                .px(PAD)
                .gap(GAP)
                .center_y()
                .children(provider)
                .child(record_dot(p, now))
                .child(scope_slot())
                .child(
                    text(clock(island.model.elapsed_ms(now)))
                        .font(time_style(p))
                        .color(p.strong()),
                )
        }
        Content::Transcribing { duration_ms } => row()
            .key("transcribing")
            .px(PAD)
            .gap(GAP)
            .center_y()
            .child(scope_slot())
            .child(text("Transcribing").font(label_style(p)).color(p.text()))
            .child(
                text(clock(*duration_ms))
                    .font(time_style(p))
                    .color(p.muted()),
            ),
        Content::Pasted { transcript: None } => row()
            .key("pasted")
            .px(PAD)
            .gap(10.0)
            .center_y()
            .child(check_badge(p, since))
            .child(text("Pasted").font(label_style(p)).color(p.strong())),
        Content::Pasted {
            transcript: Some(line),
        } => tall(p, "pasted-line", check_badge(p, since), line),
        Content::Failed { message } => tall(p, "failed", alert_badge(p), message),
    }
}

/// A badge beside a line or two of text.
fn tall(p: Paint, key: &str, badge: El, line: &str) -> El {
    let (width, _) = measure(line, line_style(p), Some(LINE_MAX));
    row()
        .key(key)
        .px(PAD)
        .gap(GAP)
        .center_y()
        .child(badge)
        .child(
            text(line)
                .font(line_style(p))
                .color(p.strong())
                .max_lines(MAX_LINES)
                .w(width),
        )
}

/// The record light: a steady dot with a ring that breathes out from it.
fn record_dot(p: Paint, now: f64) -> El {
    let phase = (now / BREATH).fract() as f32;
    let ring = DOT + (DOT_BOX - DOT) * phase;
    let centre = |size: f32| Some((DOT_BOX - size) / 2.0);
    let glow = 0.64 + 0.36 * breath(now);
    el().key("dot")
        .size(DOT_BOX, DOT_BOX)
        .a11y_hidden()
        .child(
            el().size(ring, ring)
                .radius(ring / 2.0)
                .fill(p.danger().alpha(0.4 * (1.0 - phase) * (1.0 - phase)))
                .pin(centre(ring), centre(ring), None, None),
        )
        .child(
            el().size(DOT, DOT)
                .radius(DOT / 2.0)
                .fill(p.danger().alpha(glow))
                .pin(centre(DOT), centre(DOT), None, None),
        )
}

struct Inks {
    rest: Color,
    ink: Color,
    /// Bloom reads as light on a dark island and as a smudge on a light one.
    bloom: f32,
}

impl Inks {
    fn new(p: Paint) -> Self {
        Self {
            rest: p.faint().alpha(if p.k.dark { 0.3 } else { 0.36 }),
            ink: p.strong(),
            bloom: if p.k.dark { 0.6 } else { 0.3 },
        }
    }
}

/// The centre of the dot at `column` and `row` within the scope's box.
fn dot_centre(column: usize, row: usize) -> [f32; 2] {
    [
        BLOOM_ROOM + (column as f32 + 0.5) * PITCH,
        SCOPE_H / 2.0 + (row as f32 - (ROWS / 2) as f32) * PITCH,
    ]
}

fn dot_at(shape: Shape, at: [f32; 2], diameter: f32, color: Color) -> Shape {
    let half = diameter * 0.01;
    shape.line(
        [at[0] - half, at[1]],
        [at[0] + half, at[1]],
        diameter,
        LineCap::Round,
        color,
    )
}

/// The dot scope: every dot at rest, lit towards the ink by its level, over
/// a blurred bloom for the brightest.
fn scope(island: &Island, p: Paint) -> El {
    let dots: [[Dot; ROWS]; COLUMNS] = island.scope.dots(island.now);
    let inks = Inks::new(p);
    let (mut matrix, mut bloom) = (Shape::new(), Shape::new());
    for (column, cells) in dots.iter().enumerate() {
        for (row, dot) in cells.iter().enumerate() {
            let at = dot_centre(column, row);
            matrix = dot_at(matrix, at, SCOPE_DOT, inks.rest.mix(inks.ink, dot.light));
            if dot.glow > 0.02 {
                bloom = dot_at(bloom, at, GLOW_DOT, inks.ink.alpha(dot.glow * inks.bloom));
            }
        }
    }
    let size = (SCOPE_W + BLOOM_ROOM * 2.0, SCOPE_H);
    el().key("scope")
        .size(size.0, size.1)
        .a11y_hidden()
        .child(
            canvas(bloom)
                .key("bloom")
                .pin(Some(0.0), Some(0.0), None, None)
                .size(size.0, size.1)
                .blur(GLOW_BLUR),
        )
        .child(
            canvas(matrix)
                .key("matrix")
                .pin(Some(0.0), Some(0.0), None, None)
                .size(size.0, size.1),
        )
}

fn badge(key: &str, fill: Color, mark: Shape) -> El {
    el().key(key)
        .size(BADGE, BADGE)
        .radius(BADGE / 2.0)
        .fill(fill)
        .a11y_hidden()
        .child(canvas(mark).size(BADGE, BADGE))
}

/// A check that draws itself on as the paste lands.
fn check_badge(p: Paint, since: f64) -> El {
    let drawn = ((since as f32 - 0.04) / 0.3).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - drawn).powi(3);
    let ink = p.success();
    let mark = Shape::new()
        .stroke_path(
            &Path::new()
                .move_to([6.5, 11.5])
                .line_to([9.8, 14.6])
                .line_to([15.5, 7.8]),
            2.0,
            LineCap::Round,
            ink,
        )
        .drawn(eased);
    badge("check", ink.alpha(0.18), mark)
}

fn alert_badge(p: Paint) -> El {
    let ink = p.danger();
    let mark = Shape::new()
        .line([11.0, 6.5], [11.0, 12.2], 2.0, LineCap::Round, ink)
        .line([11.0, 15.6], [11.0, 15.6], 2.4, LineCap::Round, ink);
    badge("alert", ink.alpha(0.2), mark)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::osd::placement::Placement;

    #[test]
    fn clock_reads_minutes_and_padded_seconds() {
        for (milliseconds, expected) in
            [(0, "0:00"), (7_900, "0:07"), (61_000, "1:01"), (-5, "0:00")]
        {
            assert_eq!(clock(milliseconds), expected);
        }
    }

    const PARAGRAPH: &str = "Okay, so the plan for tomorrow is to finish the provider switcher. ";

    #[test]
    fn a_long_transcript_fits_the_surface_at_two_lines() {
        let p = Paint::new(true, 1.0);
        let paragraph = PARAGRAPH.repeat(12);
        let short = fit(
            &Content::Failed {
                message: "Transcription failed".into(),
            },
            p,
            0,
        )
        .size
        .1;
        for content in [
            Content::Pasted {
                transcript: Some(paragraph.clone()),
            },
            Content::Failed {
                message: paragraph.clone(),
            },
        ] {
            let (_, height) = fit(&content, p, 0).size;
            assert!(height > short, "two lines should be taller than one");
            assert_eq!(height, TALLEST_PILL);
        }
    }

    /// What a shadow and a spring's overshoot need past a component's edge.
    const SHADOW_ROOM: f32 = 32.0;
    /// A pasted or failed island at its two lines.
    const TALLEST_PILL: f32 = LINE_H * MAX_LINES as f32 + TALL_PAD_Y * 2.0;

    #[test]
    fn the_island_and_the_slate_fit_the_surface_with_room_for_their_shadows() {
        let slate = slate_size(ROWS_MAX);
        assert!(slate.0 + SHADOW_ROOM * 2.0 <= SURFACE.0);
        assert!(SURFACE.0 <= 720.0 && SURFACE.1 <= 260.0);
        for placement in [Placement::Floating, Placement::Bottom, Placement::Top] {
            // The slate is still docking as a paste grows the island.
            let stack = placement.gap() + TALLEST_PILL + SLATE_GAP + slate.1;
            assert!(
                stack + SHADOW_ROOM <= SURFACE.1,
                "{placement:?}: {stack} leaves no room"
            );
        }
        assert_eq!(
            slate_size(1.0).1,
            PILL_H,
            "one row stands as tall as the pill"
        );
    }

    fn written(stable: &str, tentative: &str, truncated: bool) -> Slate {
        let p = Paint::new(true, 1.0);
        let advance = |text: &str| slate_advance(p, text);
        let column = Column {
            width: SLATE_TEXT_W,
            advance: &advance,
        };
        let preview = PreviewText {
            seq: 1,
            stable: stable.into(),
            tentative: tentative.into(),
            truncated,
        };
        Slate::settled(&preview, &column)
    }

    #[test]
    fn a_preview_never_changes_how_the_island_lays_out() {
        let p = Paint::new(true, 1.0);
        let recording = fit(&Content::Recording { provider: None }, p, 4_000);
        assert_eq!(recording.size.1, PILL_H);
        assert!(
            recording.size.0 < SLATE_W / 2.0 + 40.0,
            "{:?}",
            recording.size
        );
        let transcribing = fit(&Content::Transcribing { duration_ms: 9_000 }, p, 0);
        assert_eq!(transcribing.size.1, PILL_H);
    }

    #[test]
    fn the_slate_keeps_every_line_inside_its_column() {
        let p = Paint::new(true, 1.0);
        let unbroken = "https://example.com/".to_owned() + &"path-segment/".repeat(14);
        let wide = "W".repeat(90);
        let cjk = "今日は良い天気ですね。明日の予定を確認して、チームに送ります。".repeat(3);
        let mixed = format!("see {unbroken} and {cjk}");
        for words in [PARAGRAPH.repeat(4), unbroken, wide, cjk, mixed] {
            for (stable, tentative) in [(words.as_str(), ""), ("", words.as_str())] {
                let slate = written(stable, tentative, false);
                assert_eq!(slate.lines.len(), slate::ROWS, "{words}");
                for line in &slate.lines {
                    let (width, height) = measure(&line.text, slate_style(p), None);
                    assert!(width <= SLATE_TEXT_W + 1.0, "{} is {width} wide", line.text);
                    assert_eq!(height, SLATE_ROW, "{} is not one row", line.text);
                    assert!(line.tentative_x <= line.width);
                }
                assert_eq!(slate.rolled.x, 1.0, "the start rolled out: {words}");
                let newest = &slate.lines[slate::ROWS - 1];
                assert!(
                    words.trim_end().ends_with(newest.text.trim_end()),
                    "the newest words show: {}",
                    newest.text
                );
            }
        }
    }

    #[test]
    fn the_slate_shows_a_short_preview_whole_on_one_row() {
        let slate = written("Okay, so the plan for", "tomorrow is", false);
        assert_eq!(slate.lines.len(), 1);
        let line = &slate.lines[0];
        assert_eq!(line.text, "Okay, so the plan for tomorrow is");
        assert_eq!(&line.text[line.tentative..], "tomorrow is");
        assert_eq!((slate.rows.x, slate.rolled.x), (1.0, 0.0));
        assert!(slate.caret_x.x + CARET_GAP + CARET_W <= SLATE_TEXT_W + CARET_ROOM);
        assert_eq!(written("the notes", "and send", true).rolled.x, 1.0);
    }

    #[test]
    fn the_caret_breathes_with_the_record_light() {
        assert!((breath(0.0) - 1.0).abs() < 1e-6);
        assert!(breath(BREATH / 2.0) < 1e-6);
        assert!((breath(BREATH * 3.0) - 1.0).abs() < 1e-5);
    }
}
