//! What the toolbar and its card are put together from: a row that knows how
//! wide it is, buttons and icons.

use std::rc::Rc;

use rune::{Color, El, Icon, Shape, TextStyle, Tx, canvas, el, icon, row, text};

use super::super::super::controls::Paint;
use super::stage::{Shared, Stage};

pub(super) const GAP: f32 = 10.0;
/// At an end with words.
pub(super) const PAD: f32 = 14.0;
/// At an end with a button, so its round end sits in the toolbar's.
pub(super) const PAD_END: f32 = 6.0;
pub(super) const BUTTON: f32 = 28.0;
pub(super) const BUTTON_GAP: f32 = 2.0;
pub(super) const GLYPH: f32 = 16.0;
const LABEL_PAD: f32 = 9.0;
const LABEL_GAP: f32 = 6.0;
const LABEL_GLYPH: f32 = 14.0;
/// How much is left of a button that keeps its place and can do nothing now.
pub(super) const UNAVAILABLE: f32 = 0.35;

/// What a button does.
pub(super) type Act = fn(&mut Stage, Click);

/// A button's work and the recording whose toolbar it is on. A press can arrive
/// when another recording's toolbar has taken that one's place.
#[derive(Clone, Copy)]
pub(super) struct Press {
    pub(super) run: u64,
    pub(super) act: Act,
    /// It cannot wait for the pointer to come up.
    pub(super) at_once: bool,
}

impl Press {
    pub(super) fn new(run: u64, act: Act) -> Self {
        Self {
            run,
            act,
            at_once: false,
        }
    }
}

/// One press of a button.
#[derive(Clone, Copy, Debug)]
pub(super) struct Click {
    /// Of `CLOCK_MONOTONIC`.
    pub(super) now_ns: u64,
    /// The second press of a double click.
    pub(super) double: bool,
}

impl Click {
    /// For pictures and tests, which press without a pointer.
    pub(super) fn single(now_ns: u64) -> Self {
        Self {
            now_ns,
            double: false,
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
    SKIP,
    "capture-skip",
    "<path d=\"M6 5.5v13l10-6.5z\"/><path d=\"M19 5.5v13\"/>"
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

    pub(super) fn part(self, (width, part): (f32, El)) -> Self {
        self.add(width, part)
    }

    pub(super) fn gap(self, width: f32) -> Self {
        self.add(width, el())
    }

    pub(super) fn text(self, value: &str, style: TextStyle, color: Color) -> Self {
        let words = text(value.to_owned()).font(style).color(color).max_lines(1);
        self.add(widest(&[value], style), words)
    }

    pub(super) fn then(self, more: impl FnOnce(Self) -> Self) -> Self {
        more(self)
    }

    pub(super) fn view(self) -> El {
        row().center_y().children(self.parts)
    }
}

/// Room for any one of these.
pub(super) fn widest(all: &[&str], style: TextStyle) -> f32 {
    let widths = all.iter().map(|words| measure(words, style, None).0);
    widths.fold(0.0, f32::max).ceil() + 1.0
}

/// How a button looks and what it is called.
#[derive(Clone, Copy)]
pub(super) struct Look<'a> {
    pub(super) key: &'a str,
    pub(super) glyph: &'static Icon,
    /// Says what a press does: over the button when the pointer rests on it,
    /// and to a screen reader.
    pub(super) label: &'a str,
    pub(super) ink: Color,
    pub(super) fill: Option<Color>,
}

/// Lets a press through to the stage. What the button does can be another thing
/// by the time the pointer is up, so its release says only that it is.
pub(super) fn pressable(button: El, name: &str, press: Option<Press>) -> El {
    let Some(press) = press else {
        return button;
    };
    let name: Rc<str> = name.into();
    let again = Rc::clone(&name);
    button
        .cursor(rune::Cursor::Pointer)
        .on_pressing_change(move |shared: &mut Shared, down, tx: &mut Tx| {
            if down {
                shared.press_down(&name, press, tx);
            }
            shared.act(Stage::pointer_on_toolbar);
            tx.instant();
        })
        .on_press(move |shared: &mut Shared, tx: &mut Tx| {
            let without_a_pointer = tx.press_clicks() == 0;
            if without_a_pointer {
                shared.press_down(&again, press, tx);
            }
            shared.press_up();
            tx.instant();
        })
}

fn button(p: Paint, look: Look, width: f32, press: Option<Press>) -> El {
    let mut button = row()
        .key(look.key.to_owned())
        .size(width, BUTTON)
        .radius(BUTTON / 2.0)
        .role("button")
        .label(look.label.to_owned());
    if let Some(fill) = look.fill {
        button = button.fill(fill);
    }
    if press.is_some() {
        let on =
            |plain: Color, more: f32| look.fill.map_or(plain, |fill| fill.mix(p.strong(), more));
        button = button
            .hover_fill(on(p.k.c.hover, 0.12))
            .press_fill(on(p.k.c.pressed, 0.2));
    }
    pressable(button, look.key, press)
}

/// A round button with only its icon. What it does is said over it.
pub(super) fn icon_button(p: Paint, look: Look, press: Option<Press>) -> (f32, El) {
    let button = button(p, look, BUTTON, press)
        .center()
        .help(look.label.to_owned())
        .help_above()
        .child(icon(look.glyph, GLYPH).color(look.ink));
    (BUTTON, button)
}

/// A button that says what it does, with room for everything it ever says.
/// `compact` leaves only its icon.
pub(super) fn label_button(
    p: Paint,
    look: Look,
    room: &[&str],
    compact: bool,
    press: Option<Press>,
) -> (f32, El) {
    if compact {
        return icon_button(p, look, press);
    }
    let mark = icon(look.glyph, LABEL_GLYPH).color(look.ink);
    labelled(
        button(p, look, label_width(p, room), press),
        p,
        mark,
        look,
        room,
    )
}

/// Work that goes on, in the place of the button that began it.
pub(super) fn status(p: Paint, look: Look, mark: El, room: &[&str], compact: bool) -> (f32, El) {
    if compact {
        let status = button(p, look, BUTTON, None);
        let status = status.role("status").help(look.label.to_owned());
        return (BUTTON, status.help_above().center().child(mark));
    }
    let status = button(p, look, label_width(p, room), None).role("status");
    labelled(status, p, mark, look, room)
}

fn label_width(p: Paint, room: &[&str]) -> f32 {
    LABEL_PAD * 2.0 + LABEL_GLYPH + LABEL_GAP + widest(room, label_style(p))
}

fn labelled(button: El, p: Paint, mark: El, look: Look, room: &[&str]) -> (f32, El) {
    let words = text(look.label.to_owned())
        .font(label_style(p))
        .color(look.ink)
        .max_lines(1);
    let button = button
        .pl(LABEL_PAD)
        .gap(LABEL_GAP)
        .center_y()
        .child(row().w(LABEL_GLYPH).center().child(mark))
        .child(words);
    (label_width(p, room), button)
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
