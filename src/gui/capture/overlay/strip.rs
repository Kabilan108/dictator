//! What the toolbar and its card are put together from: a row that knows how
//! wide it is, buttons and icons.

use rune::{Color, El, Icon, Shape, TextStyle, Tx, canvas, el, icon, row, text};

use super::super::super::controls::Paint;
use super::stage::{Shared, Stage};

pub(super) const GAP: f32 = 10.0;
/// Around a button at either end, so its corners sit in the toolbar's.
pub(super) const PAD_BUTTON: f32 = 6.0;
pub(super) const PAD_TEXT: f32 = 16.0;
pub(super) const BUTTON: f32 = 40.0;
pub(super) const GLYPH: f32 = 17.0;
const RADIUS: f32 = 16.0;
const LABEL_PAD: f32 = 12.0;
const LABEL_GAP: f32 = 7.0;
const LABEL_GLYPH: f32 = 15.0;

/// What a button does.
pub(super) type Act = fn(&mut Stage, Click);

/// A button's work and the recording whose toolbar it is on. A press can arrive
/// when another recording's toolbar has taken that one's place.
#[derive(Clone, Copy)]
pub(super) struct Press {
    pub(super) run: u64,
    pub(super) act: Act,
}

/// One press of a button.
#[derive(Clone, Copy, Debug)]
pub(super) struct Click {
    /// Of `CLOCK_MONOTONIC`.
    pub(super) now_ns: u64,
    /// 2 for the second press of a double click.
    pub(super) count: u32,
    /// How far apart the presses of a double click may be, in seconds.
    pub(super) double: f64,
}

impl Click {
    /// For pictures and tests, which press without a pointer.
    pub(super) fn single(now_ns: u64) -> Self {
        Self {
            now_ns,
            count: 1,
            double: 0.5,
        }
    }
}

macro_rules! line_icon {
    ($static:ident, $name:literal, $body:literal) => {
        pub(super) static $static: Icon = Icon {
            name: $name,
            view: 24.0,
            body: concat!(
                "<g fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.9\" stroke-linecap=\"round\" stroke-linejoin=\"round\">",
                $body,
                "</g>"
            ),
        };
    };
}

line_icon!(
    PEN,
    "capture-pen",
    "<path d=\"M16.5 3.8a2.6 2.6 0 0 1 3.7 3.7L8 19.7l-5 1.3 1.3-5L16.5 3.8z\"/><path d=\"m14 6.3 3.7 3.7\"/>"
);
line_icon!(
    ARROW,
    "capture-arrow",
    "<path d=\"M5 19 19 5\"/><path d=\"M9 5h10v10\"/>"
);
line_icon!(
    RECTANGLE,
    "capture-rectangle",
    "<path d=\"M6 5h12a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z\"/>"
);
line_icon!(
    NUMBER,
    "capture-number",
    "<path d=\"M12 21a9 9 0 1 0 0-18a9 9 0 1 0 0 18z\"/><path d=\"M10 9.4 12.4 8v8\"/>"
);
line_icon!(
    POINTER,
    "capture-pointer",
    "<path d=\"M5 4l5.6 15.4 2.5-6.3 6.3-2.5z\"/>"
);
line_icon!(
    KEYBOARD,
    "capture-keyboard",
    "<path d=\"M4 6h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z\"/><path d=\"M6.5 10h.01M10.2 10h.01M13.8 10h.01M17.5 10h.01M8 14h8\"/>"
);
line_icon!(
    KEYBOARD_OFF,
    "capture-keyboard-off",
    "<path d=\"M8.5 6H20a2 2 0 0 1 2 2v8c0 .5-.2 1-.5 1.3M17.5 18H4a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h.5\"/><path d=\"M6.5 10h.01M13.8 10h.01M17.5 10h.01M8 14h5\"/><path d=\"m3.5 3 17.5 17.5\"/>"
);
line_icon!(
    FOLDER,
    "capture-folder",
    "<path d=\"M4 5h5l2.2 2.5H20a1.8 1.8 0 0 1 1.8 1.8v8.4a1.8 1.8 0 0 1-1.8 1.8H4a1.8 1.8 0 0 1-1.8-1.8V6.8A1.8 1.8 0 0 1 4 5z\"/>"
);
line_icon!(
    LINK,
    "capture-link",
    "<path d=\"M10 13.5a4.5 4.5 0 0 0 6.8.5l2.7-2.7a4.5 4.5 0 0 0-6.4-6.4L11.6 6.4\"/><path d=\"M14 10.5a4.5 4.5 0 0 0-6.8-.5l-2.7 2.7a4.5 4.5 0 0 0 6.4 6.4l1.5-1.5\"/>"
);
line_icon!(
    CHECK,
    "capture-check",
    "<path d=\"m5 12.8 4.6 4.6L19 7.4\"/>"
);
line_icon!(
    AGAIN,
    "capture-again",
    "<path d=\"M20 12a8 8 0 1 1-2.5-5.8\"/><path d=\"M20.4 3.4v4.4H16\"/>"
);
pub(super) static STOP: Icon = Icon {
    name: "capture-stop",
    view: 24.0,
    body: "<path d=\"M8 6h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z\" fill=\"currentColor\"/>",
};

pub(super) fn measure(value: &str, style: TextStyle, max: Option<f32>) -> (f32, f32) {
    rune::text::measure(value, &[], style, max)
}

pub(super) fn label_style(p: Paint) -> TextStyle {
    p.k.ty.ui_medium
}

/// The warning colour, dark or light enough for small words.
pub(super) fn warning_ink(p: Paint) -> Color {
    p.warning().mix(p.strong(), 0.3)
}

/// A row in the toolbar. Every part comes with its width, so the toolbar knows
/// how wide to be before anything is laid out.
#[derive(Default)]
pub(super) struct Strip {
    pub(super) width: f32,
    parts: Vec<El>,
}

impl Strip {
    pub(super) fn add(mut self, width: f32, part: El) -> Self {
        self.width += width;
        self.parts.push(part.w(width));
        self
    }

    pub(super) fn gap(self, width: f32) -> Self {
        self.add(width, el())
    }

    pub(super) fn text(self, value: &str, style: TextStyle, color: Color) -> Self {
        let width = measure(value, style, None).0.ceil() + 1.0;
        self.add(
            width,
            text(value.to_owned()).font(style).color(color).max_lines(1),
        )
    }

    pub(super) fn then(self, more: impl FnOnce(Self) -> Self) -> Self {
        more(self)
    }

    pub(super) fn view(self) -> El {
        row().center_y().children(self.parts)
    }
}

/// How a button looks and what it is called.
#[derive(Clone, Copy)]
pub(super) struct Look<'a> {
    pub(super) key: &'a str,
    pub(super) glyph: Option<&'static Icon>,
    /// Read out, and shown on a button with a label.
    pub(super) label: &'a str,
    pub(super) ink: Color,
    pub(super) fill: Option<Color>,
}

fn button(p: Paint, look: Look, width: f32, press: Option<Press>) -> El {
    let mut button = row()
        .key(look.key.to_owned())
        .size(width, BUTTON)
        .radius(RADIUS)
        .center()
        .role("button")
        .label(look.label.to_owned());
    if let Some(fill) = look.fill {
        button = button.fill(fill);
    }
    let Some(press) = press else {
        return button;
    };
    button
        .hover_fill(
            look.fill
                .map_or(p.k.c.hover, |fill| fill.mix(p.strong(), 0.12)),
        )
        .press_fill(
            look.fill
                .map_or(p.k.c.pressed, |fill| fill.mix(p.strong(), 0.2)),
        )
        .cursor(rune::Cursor::Pointer)
        .on_pressing_change(|shared: &mut Shared, _, tx: &mut Tx| {
            shared.act(Stage::pointer_on_toolbar);
            tx.instant();
        })
        .on_press(move |shared: &mut Shared, tx: &mut Tx| {
            shared.press(press, tx);
            tx.instant();
        })
}

/// A square button with only its icon.
pub(super) fn icon_button(p: Paint, look: Look, press: Option<Press>) -> (f32, El) {
    let glyph = look.glyph.map(|glyph| icon(glyph, GLYPH).color(look.ink));
    (BUTTON, button(p, look, BUTTON, press).children(glyph))
}

/// A button that says what it does. `compact` leaves only its icon.
pub(super) fn label_button(p: Paint, look: Look, compact: bool, press: Option<Press>) -> (f32, El) {
    if compact && look.glyph.is_some() {
        return icon_button(p, look, press);
    }
    let style = label_style(p);
    let words = measure(look.label, style, None).0.ceil() + 1.0;
    let glyph = look.glyph.map_or(0.0, |_| LABEL_GLYPH + LABEL_GAP);
    let width = LABEL_PAD * 2.0 + glyph + words;
    let content = button(p, look, width, press)
        .gap(LABEL_GAP)
        .children(
            look.glyph
                .map(|glyph| icon(glyph, LABEL_GLYPH).color(look.ink)),
        )
        .child(
            text(look.label.to_owned())
                .font(style)
                .color(look.ink)
                .max_lines(1),
        );
    (width, content)
}

/// Work that goes on, or that is done: a label beside what stands for it.
pub(super) fn status(p: Paint, key: &str, mark: El, label: &str, ink: Color) -> (f32, El) {
    let style = label_style(p);
    let words = measure(label, style, None).0.ceil() + 1.0;
    let width = LABEL_PAD * 2.0 + GLYPH + LABEL_GAP + words;
    let content = row()
        .key(key.to_owned())
        .size(width, BUTTON)
        .center()
        .gap(LABEL_GAP)
        .role("status")
        .label(label.to_owned())
        .child(mark)
        .child(text(label.to_owned()).font(style).color(ink).max_lines(1));
    (width, content)
}

/// A hairline between groups, with its room on both sides.
pub(super) fn rule(p: Paint) -> (f32, El) {
    const TALL: f32 = 20.0;
    let line = el().size(1.0, TALL).fill(p.k.c.border_base).a11y_hidden();
    (GAP * 2.0 + 1.0, row().center().child(line))
}

/// A ring filled as far as the work has come, or an arc that turns while
/// nobody knows.
pub(super) fn ring(p: Paint, fraction: Option<f32>, now: f64) -> El {
    const WIDTH: f32 = 2.2;
    let middle = GLYPH / 2.0;
    let radius = middle - WIDTH / 2.0;
    let arc = |from: f32, turn: f32| -> Vec<[f32; 2]> {
        let steps = ((turn * 40.0).ceil() as usize).max(2);
        (0..=steps)
            .map(|k| {
                let angle = (from + turn * k as f32 / steps as f32 - 0.25) * std::f32::consts::TAU;
                [middle + radius * angle.cos(), middle + radius * angle.sin()]
            })
            .collect()
    };
    let (from, turn) = match fraction {
        Some(fraction) => (0.0, fraction.clamp(0.02, 1.0)),
        None => ((now / 0.9).fract() as f32, 0.28),
    };
    let shape = Shape::new()
        .stroke(arc(0.0, 1.0), WIDTH, p.k.c.border_base)
        .stroke(arc(from, turn), WIDTH, p.strong());
    canvas(shape)
        .key("progress")
        .size(GLYPH, GLYPH)
        .a11y_hidden()
}

/// `m:ss`, with hours once there are any.
pub(super) fn clock(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{:02}", seconds % 60)
    } else {
        format!("{minutes}:{:02}", seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_reads_like_a_stopwatch() {
        for (ms, shown) in [(0, "0:00"), (61_999, "1:01"), (3_723_000, "1:02:03")] {
            assert_eq!(clock(ms), shown);
        }
    }
}
