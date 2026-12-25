//! The capsule: the recording's small control, in the dictation island's look.
//! Outside the recorded area it shows everything. Tucked inside, where it is
//! in the movie, it is a dot until the pointer is on it. After the recording
//! it says how that went and leaves.

use rune::{
    Color, El, Icon, LineCap, Path, Shape, Spring, TextStyle, Tx, canvas, el, icon, row, text,
};

use crate::capture::model::{InkColor, Tool};

use super::super::super::controls::Paint;
use super::super::super::icons::{PAUSE, PLAY};
use super::geometry::{Area, Dock};
use super::marks::ink_color;
use super::spring::{OPACITY, Track};
use super::stage::Stage;

pub(super) const HEIGHT: f32 = 40.0;
const TINY: f32 = 24.0;
const PAD: f32 = 14.0;
/// Around the buttons at the end, so their round ends sit in the capsule's.
const PAD_END: f32 = 6.0;
const GAP: f32 = 10.0;
const DOT: f32 = 9.0;
const BUTTON: f32 = 28.0;
const BUTTON_GAP: f32 = 2.0;
const GLYPH: f32 = 16.0;
const SWATCH: f32 = 22.0;
const SWATCH_DOT: f32 = 13.0;
const RULE_H: f32 = 16.0;
const TINY_GLYPH: f32 = 13.0;
const TINY_STEP: f32 = 18.0;
const BADGE: f32 = 22.0;
const LINE_H: f32 = 18.0;
const MESSAGE_MAX: f32 = 340.0;
const TALL_PAD: f32 = 12.0;
const RADIUS_MAX: f32 = 22.0;

const SHAPE: Spring = Spring::new(0.42, 0.2);
const CONTENT_IN: Spring = Spring::new(0.36, 0.1);
const CONTENT_OUT: Spring = Spring::new(0.22, 0.0);
const SHOW: Spring = Spring::new(0.32, 0.12);
const HIDE: Spring = Spring::new(0.26, 0.0);
/// How far it rises into place.
const SINK: f32 = 8.0;

/// How long each ending stays before the capsule leaves.
const DONE_STAY: f64 = 1.9;
const WARNING_STAY: f64 = 4.0;
const ERROR_STAY: f64 = 6.0;

const TOOLS: [(Tool, &str, &Icon); 4] = [
    (Tool::Pen, "Pen (P)", &PEN),
    (Tool::Arrow, "Arrow (A)", &ARROW),
    (Tool::Rectangle, "Rectangle (R)", &RECTANGLE),
    (Tool::Pin, "Numbered pin (N)", &NUMBER),
];

pub(super) const COLORS: [(InkColor, &str); 5] = [
    (InkColor::Red, "Red (1)"),
    (InkColor::Yellow, "Yellow (2)"),
    (InkColor::Green, "Green (3)"),
    (InkColor::Blue, "Blue (4)"),
    (InkColor::White, "White (5)"),
];

macro_rules! line_icon {
    ($static:ident, $name:literal, $body:literal) => {
        static $static: Icon = Icon {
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
static STOP: Icon = Icon {
    name: "capture-stop",
    view: 24.0,
    body: "<path d=\"M8 6h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z\" fill=\"currentColor\"/>",
};

/// What the capsule is about.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Face {
    /// Tucked in the movie: a dot.
    Tiny,
    Recording,
    Processing,
    Done {
        message: String,
        warned: bool,
    },
    Failed {
        message: String,
    },
}

impl Face {
    fn stay(&self) -> Option<f64> {
        match self {
            Self::Done { warned: false, .. } => Some(DONE_STAY),
            Self::Done { warned: true, .. } => Some(WARNING_STAY),
            Self::Failed { .. } => Some(ERROR_STAY),
            _ => None,
        }
    }
}

/// What the capsule's faces show now.
#[derive(Clone, Debug, Default)]
pub(super) struct Reading {
    pub(super) elapsed_ms: u64,
    pub(super) paused: bool,
    /// The overlay has the pointer, by the pen or the held key.
    pub(super) drawing: bool,
    pub(super) pen: bool,
    pub(super) can_draw: bool,
    pub(super) tool: Tool,
    pub(super) color: InkColor,
    /// Typed text is on screen and in the movie.
    pub(super) typing: bool,
    pub(super) step: String,
    pub(super) fraction: Option<f32>,
}

struct Layer {
    face: Face,
    presence: Track,
    since: f64,
}

impl Layer {
    fn leaving(&self) -> bool {
        self.presence.target == 0.0
    }
}

pub(super) struct Capsule {
    pub(super) dock: Dock,
    pub(super) hovered: bool,
    layers: Vec<Layer>,
    width: Track,
    height: Track,
    /// How far the drawing tools are open.
    tools: Track,
    /// 0 gone, 1 in place.
    show: Track,
    leave_at: Option<f64>,
}

fn time_style(p: Paint) -> TextStyle {
    p.numeric(p.k.ty.ui_medium)
}

fn label_style(p: Paint) -> TextStyle {
    p.k.ty.ui
}

fn line_style(p: Paint) -> TextStyle {
    p.k.ty.ui.lh(LINE_H)
}

fn measure(value: &str, style: TextStyle, max: Option<f32>) -> (f32, f32) {
    rune::text::measure(value, &[], style, max)
}

const TYPING: &str = "Typing is shown";

/// `m:ss`, with hours once there are any.
fn clock(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{:02}", seconds % 60)
    } else {
        format!("{minutes}:{:02}", seconds % 60)
    }
}

const TOOLS_W: f32 = GAP
    + 1.0
    + GAP
    + TOOLS.len() as f32 * (BUTTON + BUTTON_GAP)
    + GAP
    + COLORS.len() as f32 * SWATCH;

fn buttons_width(can_draw: bool) -> f32 {
    let count = if can_draw { 3.0 } else { 2.0 };
    count * BUTTON + (count - 1.0) * BUTTON_GAP
}

fn recording_width(p: Paint, reading: &Reading, tools: f32) -> f32 {
    let time = measure(&clock(reading.elapsed_ms), time_style(p), None).0;
    let typing = if reading.typing {
        GAP + GLYPH + 6.0 + measure(TYPING, label_style(p), None).0
    } else {
        0.0
    };
    let buttons = GAP + buttons_width(reading.can_draw) + PAD_END;
    PAD + DOT + 8.0 + time + typing + TOOLS_W * tools + buttons
}

/// A face's size, with the drawing tools `tools` of the way open.
fn fit(p: Paint, face: &Face, reading: &Reading, tools: f32) -> [f32; 2] {
    match face {
        Face::Tiny => {
            let glyphs = u8::from(reading.drawing) + u8::from(reading.typing);
            [TINY + f32::from(glyphs) * TINY_STEP, TINY]
        }
        Face::Recording => [recording_width(p, reading, tools).ceil(), HEIGHT],
        Face::Processing => {
            let label = measure(&reading.step, label_style(p), None).0;
            [(PAD * 2.0 + GLYPH + GAP + label).ceil(), HEIGHT]
        }
        Face::Done { message, .. } | Face::Failed { message } => {
            let (width, height) = measure(message, line_style(p), Some(MESSAGE_MAX));
            let height = height.min(LINE_H * 2.0) + TALL_PAD * 2.0;
            [
                (PAD + BADGE + GAP + width + PAD + 2.0).ceil(),
                height.max(HEIGHT).ceil(),
            ]
        }
    }
}

impl Capsule {
    /// Picks the side it stays on for the whole recording, by its widest.
    pub(super) fn new(area: &Area, reading: &Reading) -> Self {
        let p = Paint::new(true, 1.0);
        let widest = Reading {
            elapsed_ms: 3_600_000,
            ..reading.clone()
        };
        let tools = if reading.can_draw { 1.0 } else { 0.0 };
        let size = [recording_width(p, &widest, tools), HEIGHT];
        let mut show = Track::new(0.0, OPACITY);
        show.target = 1.0;
        Self {
            dock: Dock::choose(area, size),
            hovered: false,
            layers: Vec::new(),
            width: Track::new(TINY, 1.0),
            height: Track::new(TINY, 1.0),
            tools: Track::new(0.0, TOOLS_W),
            show,
            leave_at: None,
        }
    }

    /// The face while recording: a dot in the movie, unless it is pointed at.
    pub(super) fn recording_face(&self) -> Face {
        if self.dock.recorded() && !self.hovered {
            Face::Tiny
        } else {
            Face::Recording
        }
    }

    pub(super) fn face(&self) -> Option<&Face> {
        let layer = self.layers.last().filter(|layer| !layer.leaving())?;
        Some(&layer.face)
    }

    pub(super) fn leave(&mut self) {
        self.show.target = 0.0;
    }

    pub(super) fn leaving(&self) -> bool {
        self.show.target == 0.0
    }

    pub(super) fn gone(&self) -> bool {
        self.leaving() && self.show.x < 0.01
    }

    /// Moves on and says whether anything still moves.
    pub(super) fn step(&mut self, wanted: Face, reading: &Reading, now: f64, dt: f32) -> bool {
        let p = Paint::new(true, 1.0);
        self.tools.target = if reading.drawing { 1.0 } else { 0.0 };
        let size = fit(p, &wanted, reading, self.tools.target);
        [self.width.target, self.height.target] = size;
        if self.face() != Some(&wanted) {
            let first = self.layers.is_empty();
            for layer in &mut self.layers {
                layer.presence.target = 0.0;
            }
            self.leave_at = wanted.stay().map(|stay| now + stay);
            let mut presence = Track::new(if first { 1.0 } else { 0.0 }, OPACITY);
            presence.target = 1.0;
            self.layers.push(Layer {
                face: wanted,
                presence,
                since: now,
            });
            if first {
                self.width.settle();
                self.height.settle();
                self.tools.settle();
            }
        }
        if self.leave_at.is_some_and(|at| now >= at) {
            self.leave();
        }
        let show = if self.leaving() { HIDE } else { SHOW };
        let mut moving = self.show.step(show, dt);
        moving |= self.width.step(SHAPE, dt);
        moving |= self.height.step(SHAPE, dt);
        moving |= self.tools.step(SHAPE, dt);
        for layer in &mut self.layers {
            let spring = if layer.leaving() {
                CONTENT_OUT
            } else {
                CONTENT_IN
            };
            moving |= layer.presence.step(spring, dt);
            moving |= matches!(layer.face, Face::Done { .. }) && now - layer.since < CHECK;
        }
        self.layers
            .retain(|layer| !layer.leaving() || layer.presence.x > 0.01);
        let turning = self.face() == Some(&Face::Processing) && reading.fraction.is_none();
        moving || turning
    }

    pub(super) fn deadline(&self) -> Option<f64> {
        self.leave_at.filter(|_| !self.leaving())
    }

    /// Whether the elapsed time is on show.
    pub(super) fn tells_time(&self) -> bool {
        self.face() == Some(&Face::Recording)
    }

    /// `[x, y, width, height]` in the overlay's points.
    pub(super) fn rect(&self, area: &Area) -> [f32; 4] {
        let height = self.height.x.max(1.0);
        let size = [self.width.x.max(height), height];
        let [x, y] = self.dock.place(area, size);
        [x, y, size[0], size[1]]
    }

    /// `live` lets it take the pointer; while the held key draws, the capsule
    /// is only a picture.
    pub(super) fn view(
        &self,
        p: Paint,
        area: &Area,
        reading: &Reading,
        now: f64,
        live: bool,
    ) -> Option<El> {
        let shown = self.show.x.clamp(0.0, 1.0);
        if shown < 0.005 {
            return None;
        }
        let [x, y, width, height] = self.rect(area);
        let radius = (height / 2.0).min(RADIUS_MAX);
        let fill = surface(p, self.face());
        let mut body = el()
            .key("capsule")
            .pin(Some(x), Some(y + (1.0 - self.show.x) * SINK), None, None)
            .size(width, height)
            .radius(radius)
            .clip_corners([radius; 4])
            .fill(fill)
            .border(p.hair, edge(p, self.face()))
            .role("toolbar")
            .label("Screen recording");
        for shadow in &p.k.elevation.floating {
            body = body.box_shadow(*shadow);
        }
        if shown < 1.0 {
            body = body.opacity(shown);
        }
        if live && !self.leaving() {
            body = body
                .hit()
                .on_hover_change(|stage: &mut Stage, over: bool, tx: &mut Tx| {
                    stage.hover(over);
                    tx.instant();
                });
        }
        let tucked = self.dock.recorded();
        Some(body.children(self.layers.iter().map(|layer| {
            let size = fit(p, &layer.face, reading, self.tools.x);
            // Tucked in its corner the capsule grows to the left, so what is
            // in it keeps to the right.
            let left = if tucked {
                width - size[0]
            } else {
                (width - size[0]) / 2.0
            };
            let content = self
                .content(p, layer, reading, now, live && !layer.leaving())
                .pin(Some(left), Some((height - size[1]) / 2.0), None, None)
                .size(size[0], size[1]);
            let presence = layer.presence.x.clamp(0.0, 1.0);
            if presence < 1.0 {
                content.opacity(presence)
            } else {
                content
            }
        })))
    }

    fn content(&self, p: Paint, layer: &Layer, reading: &Reading, now: f64, live: bool) -> El {
        match &layer.face {
            Face::Tiny => tiny(p, reading),
            Face::Recording => recording(p, reading, self.tools.x, live, self.dock.recorded()),
            Face::Processing => row()
                .key("processing")
                .px(PAD)
                .gap(GAP)
                .center_y()
                .child(progress(p, reading.fraction, now))
                .child(text(&reading.step).font(label_style(p)).color(p.text())),
            Face::Done { message, warned } => {
                let badge = check(p, now - layer.since);
                let ink = if *warned { p.text() } else { p.strong() };
                ending(p, "done", badge, message, ink)
            }
            Face::Failed { message } => ending(p, "failed", alert(p), message, p.strong()),
        }
    }
}

fn surface(p: Paint, face: Option<&Face>) -> Color {
    let base = if p.k.dark { p.k.c.black } else { p.k.c.bg_base };
    match face {
        Some(Face::Failed { .. }) => base.mix(p.danger(), 0.15),
        _ => base,
    }
}

fn edge(p: Paint, face: Option<&Face>) -> Color {
    match face {
        Some(Face::Failed { .. }) => p.k.c.danger.border,
        _ if p.k.dark => p.k.c.white.alpha(0.16),
        _ => p.k.c.border_weak,
    }
}

/// Steady: a light that breathes would redraw the screen all through a
/// recording, and tucked inside it would do so in the movie.
fn light(p: Paint, reading: &Reading) -> El {
    let mark = if reading.paused {
        icon(&PAUSE, DOT + 2.0).color(p.muted())
    } else {
        el().size(DOT, DOT).radius(DOT / 2.0).fill(p.danger())
    };
    el().size(DOT, DOT).center().a11y_hidden().child(mark)
}

fn tool_icon(tool: Tool) -> &'static Icon {
    match tool {
        Tool::Pen => &PEN,
        Tool::Arrow => &ARROW,
        Tool::Rectangle => &RECTANGLE,
        Tool::Pin => &NUMBER,
    }
}

/// An ink colour as it reads on the capsule's surface.
fn readable(p: Paint, color: InkColor) -> Color {
    match color {
        InkColor::White if !p.k.dark => p.muted(),
        InkColor::Yellow if !p.k.dark => ink_color(color).mix(p.k.c.black, 0.3),
        _ => ink_color(color),
    }
}

fn tiny(p: Paint, reading: &Reading) -> El {
    let glyph = |icon_of: &'static Icon, color: Color| {
        el().size(TINY_STEP, TINY)
            .center()
            .child(icon(icon_of, TINY_GLYPH).color(color))
    };
    row()
        .key("tiny")
        .center_y()
        .child(el().size(TINY, TINY).center().child(light(p, reading)))
        .children(
            reading
                .drawing
                .then(|| glyph(tool_icon(reading.tool), readable(p, reading.color))),
        )
        .children(reading.typing.then(|| glyph(&KEYBOARD, p.warning())))
}

fn button(
    p: Paint,
    key: &str,
    glyph: &'static Icon,
    label: &str,
    ink: Color,
    on: Option<Color>,
    press: Option<fn(&mut Stage)>,
) -> El {
    let mut button = el()
        .key(key)
        .size(BUTTON, BUTTON)
        .radius(BUTTON / 2.0)
        .center()
        .role("button")
        .label(label)
        .child(icon(glyph, GLYPH).color(ink));
    if let Some(fill) = on {
        button = button.fill(fill);
    }
    if let Some(press) = press {
        button = button
            .hover_fill(p.k.c.hover)
            .press_fill(p.k.c.pressed)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |stage: &mut Stage, tx: &mut Tx| {
                press(stage);
                tx.instant();
            });
    }
    button
}

/// The full capsule. Tucked in its corner it runs the other way round, so the
/// light stays where the dot was and the stop button is never what opens under
/// the pointer.
fn recording(p: Paint, reading: &Reading, tools: f32, live: bool, tucked: bool) -> El {
    let act = |press: fn(&mut Stage)| live.then_some(press);
    let ordered = |mut parts: Vec<El>| {
        if tucked {
            parts.reverse();
        }
        parts
    };
    let time_ink = if reading.paused {
        p.muted()
    } else {
        p.strong()
    };
    let time = text(clock(reading.elapsed_ms))
        .font(time_style(p))
        .color(time_ink);
    let time = row()
        .key("time")
        .gap(8.0)
        .center_y()
        .children(ordered(vec![light(p, reading), time]));
    let typing = reading.typing.then(|| {
        row()
            .key("typing")
            .gap(6.0)
            .center_y()
            .child(icon(&KEYBOARD, GLYPH).color(p.warning()))
            .child(text(TYPING).font(label_style(p)).color(p.warning()))
    });
    let pen = reading.can_draw.then(|| {
        button(
            p,
            "pen",
            // The open tools have a pen of their own.
            if reading.drawing { &POINTER } else { &PEN },
            if reading.pen { "Stop drawing" } else { "Draw" },
            p.text(),
            None,
            act(Stage::pen_pressed).filter(|_| !reading.paused),
        )
        .opacity(if reading.paused { 0.4 } else { 1.0 })
    });
    let (glyph, label): (&'static Icon, _) = if reading.paused {
        (&PLAY, "Resume")
    } else {
        (&PAUSE, "Pause")
    };
    let pause = button(
        p,
        "pause",
        glyph,
        label,
        p.text(),
        None,
        act(Stage::pause_pressed),
    );
    let stop = button(
        p,
        "stop",
        &STOP,
        "Stop recording",
        p.danger(),
        None,
        act(Stage::stop_pressed),
    );
    let buttons = row()
        .key("buttons")
        .gap(BUTTON_GAP)
        .children(ordered(pen.into_iter().chain([pause, stop]).collect()));
    // The tools bring their own gap, which opens with them.
    let tools = (tools > 0.01).then(|| tool_row(p, reading, tools, live, tucked));
    let gap = || el().w(GAP);
    let mut parts = vec![time];
    if let Some(typing) = typing {
        parts.extend([gap(), typing]);
    }
    parts.extend(tools);
    parts.extend([gap(), buttons]);
    let (start, end) = if tucked {
        (PAD_END, PAD)
    } else {
        (PAD, PAD_END)
    };
    row()
        .key("recording")
        .center_y()
        .pl(start)
        .pr(end)
        .children(ordered(parts))
}

/// The tools and colours, `open` of the way out from behind the time.
fn tool_row(p: Paint, reading: &Reading, open: f32, live: bool, tucked: bool) -> El {
    let ink = readable(p, reading.color);
    let tools = TOOLS.iter().map(|&(tool, label, glyph)| {
        let on = tool == reading.tool;
        let press: fn(&mut Stage) = match tool {
            Tool::Pen => |stage| stage.set_tool(Tool::Pen),
            Tool::Arrow => |stage| stage.set_tool(Tool::Arrow),
            Tool::Rectangle => |stage| stage.set_tool(Tool::Rectangle),
            Tool::Pin => |stage| stage.set_tool(Tool::Pin),
        };
        button(
            p,
            glyph.name,
            glyph,
            label,
            if on { ink } else { p.muted() },
            on.then(|| ink.alpha(0.2)),
            live.then_some(press),
        )
        .mr(BUTTON_GAP)
    });
    let swatches = COLORS.iter().map(|&(color, label)| {
        let on = color == reading.color;
        let press: fn(&mut Stage) = match color {
            InkColor::Red => |stage| stage.set_color(InkColor::Red),
            InkColor::Yellow => |stage| stage.set_color(InkColor::Yellow),
            InkColor::Green => |stage| stage.set_color(InkColor::Green),
            InkColor::Blue => |stage| stage.set_color(InkColor::Blue),
            InkColor::White => |stage| stage.set_color(InkColor::White),
        };
        swatch(p, color, label, on, live.then_some(press))
    });
    let shown = open.clamp(0.0, 1.0);
    let rule = row().center_y().child(el().w(GAP)).child(
        el().size(1.0, RULE_H)
            .mr(GAP)
            .fill(p.k.c.border_base)
            .a11y_hidden(),
    );
    let choices = row()
        .center_y()
        .children(tools)
        .child(el().w(GAP))
        .children(swatches);
    let parts = if tucked {
        [choices, rule]
    } else {
        [rule, choices]
    };
    el().key("tools")
        .size(TOOLS_W * open, HEIGHT)
        .clip_corners([0.0; 4])
        .child(
            row()
                .pin(Some(0.0), Some(0.0), None, None)
                .size(TOOLS_W, HEIGHT)
                .center_y()
                .opacity(shown * shown)
                .children(parts),
        )
}

fn swatch(p: Paint, color: InkColor, label: &str, on: bool, press: Option<fn(&mut Stage)>) -> El {
    let ink = ink_color(color);
    let mut dot = el()
        .size(SWATCH_DOT, SWATCH_DOT)
        .radius(SWATCH_DOT / 2.0)
        .fill(ink);
    if color == InkColor::White && !p.k.dark {
        dot = dot.border(1.0, p.k.c.border_strong);
    }
    let ring = SWATCH_DOT + 7.0;
    let mut swatch = el()
        .key(label)
        .size(SWATCH, SWATCH)
        .center()
        .role("button")
        .label(label)
        .child(if on {
            el().size(ring, ring)
                .radius(ring / 2.0)
                .center()
                .border(1.5, readable(p, color))
                .child(dot)
        } else {
            dot
        });
    if let Some(press) = press {
        swatch =
            swatch
                .cursor(rune::Cursor::Pointer)
                .on_press(move |stage: &mut Stage, tx: &mut Tx| {
                    press(stage);
                    tx.instant();
                });
    }
    swatch
}

/// A ring filled as far as the work has come, or an arc that turns while
/// nobody knows.
fn progress(p: Paint, fraction: Option<f32>, now: f64) -> El {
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

fn ending(p: Paint, key: &str, badge: El, message: &str, ink: Color) -> El {
    let (width, _) = measure(message, line_style(p), Some(MESSAGE_MAX));
    row()
        .key(key)
        .pl(PAD)
        .gap(GAP)
        .center_y()
        .child(badge)
        .child(
            text(message)
                .font(line_style(p))
                .color(ink)
                .max_lines(2)
                .w(width.ceil() + 1.0)
                .role("status"),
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

/// How long the check takes to draw itself.
const CHECK: f64 = 0.36;

fn check(p: Paint, since: f64) -> El {
    let drawn = ((since - 0.04) / (CHECK - 0.06)).clamp(0.0, 1.0) as f32;
    let ink = p.success();
    let path = Path::new()
        .move_to([6.5, 11.5])
        .line_to([9.8, 14.6])
        .line_to([15.5, 7.8]);
    let mark = Shape::new()
        .stroke_path(&path, 2.0, LineCap::Round, ink)
        .drawn(1.0 - (1.0 - drawn).powi(3));
    badge("check", ink.alpha(0.18), mark)
}

fn alert(p: Paint) -> El {
    let ink = p.danger();
    let mark = Shape::new()
        .segment([11.0, 6.5], [11.0, 12.2], 2.0, LineCap::Round, ink)
        .segment([11.0, 15.6], [11.01, 15.6], 2.4, LineCap::Round, ink);
    badge("alert", ink.alpha(0.2), mark)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::model::{Rect, Target};

    fn area(frame: [f64; 4]) -> Area {
        let rect = |[x, y, width, height]: [f64; 4]| Rect {
            x,
            y,
            width,
            height,
        };
        let target = Target {
            frame: rect(frame),
            scale: 1.0,
            ..Target::default()
        };
        Area::new(&target, rect([0.0, 0.0, 1920.0, 1080.0]))
    }

    fn reading() -> Reading {
        Reading {
            can_draw: true,
            ..Reading::default()
        }
    }

    fn run(capsule: &mut Capsule, face: &Face, reading: &Reading, from: f64, to: f64) -> bool {
        let (mut now, mut moving) = (from, false);
        while now < to {
            moving = capsule.step(face.clone(), reading, now, 1.0 / 60.0);
            now += 1.0 / 60.0;
        }
        moving
    }

    #[test]
    fn time_reads_like_a_stopwatch() {
        for (ms, shown) in [(0, "0:00"), (61_999, "1:01"), (3_723_000, "1:02:03")] {
            assert_eq!(clock(ms), shown);
        }
    }

    #[test]
    fn in_the_movie_it_is_a_dot_until_it_is_pointed_at() {
        let area = area([0.0, 0.0, 1920.0, 1080.0]);
        let mut capsule = Capsule::new(&area, &reading());
        assert_eq!(capsule.recording_face(), Face::Tiny);
        let face = capsule.recording_face();
        assert!(!run(&mut capsule, &face, &reading(), 0.0, 2.0));
        let [x, y, width, height] = capsule.rect(&area);
        assert_eq!((width, height), (TINY, TINY));
        assert!(!capsule.tells_time(), "nothing to repaint each second");

        capsule.hovered = true;
        let face = capsule.recording_face();
        run(&mut capsule, &face, &reading(), 2.0, 4.0);
        let wide = capsule.rect(&area);
        assert!(wide[2] > 100.0);
        assert!((wide[0] + wide[2] - (x + width)).abs() < 0.01);
        assert!((wide[1] + wide[3] - (y + height)).abs() < 0.01);
    }

    #[test]
    fn outside_the_movie_it_shows_everything_at_rest() {
        let area = area([400.0, 200.0, 800.0, 600.0]);
        let mut capsule = Capsule::new(&area, &reading());
        let face = capsule.recording_face();
        assert_eq!(face, Face::Recording);
        assert!(!run(&mut capsule, &face, &reading(), 0.0, 2.0));
        assert!(capsule.tells_time());
    }

    /// The side is chosen for the widest capsule, so opening the tools late
    /// in a long recording never pushes it over the recorded area.
    #[test]
    fn it_never_grows_into_the_recorded_area() {
        let full = Reading {
            drawing: true,
            pen: true,
            typing: true,
            elapsed_ms: 35_999_000,
            ..reading()
        };
        for frame in [
            [400.0, 200.0, 800.0, 600.0],
            [400.0, 200.0, 800.0, 870.0],
            [0.0, 0.0, 1300.0, 1080.0],
        ] {
            let area = area(frame);
            let start = Reading {
                typing: true,
                ..reading()
            };
            let mut capsule = Capsule::new(&area, &start);
            assert!(!capsule.dock.recorded());
            let face = capsule.recording_face();
            run(&mut capsule, &face, &full, 0.0, 2.0);
            let [x, y, width, height] = capsule.rect(&area);
            let inside = area.contains([x - area.origin[0], y - area.origin[1]])
                || area.contains([x + width - area.origin[0], y + height - area.origin[1]]);
            assert!(!inside, "{frame:?}");
            assert!(x >= 0.0 && x + width <= 1920.0);
        }
    }

    #[test]
    fn an_ending_is_read_and_then_leaves() {
        let area = area([400.0, 200.0, 800.0, 600.0]);
        let mut capsule = Capsule::new(&area, &reading());
        run(&mut capsule, &Face::Recording, &reading(), 0.0, 1.0);
        let done = Face::Done {
            message: "Copied".into(),
            warned: false,
        };
        run(&mut capsule, &done, &reading(), 1.0, 2.5);
        assert!(!capsule.leaving());
        assert!(capsule.deadline().is_some());
        run(&mut capsule, &done, &reading(), 2.5, 4.0);
        assert!(capsule.gone());
    }

    #[test]
    fn unknown_progress_turns_and_known_progress_rests() {
        let area = area([400.0, 200.0, 800.0, 600.0]);
        let mut capsule = Capsule::new(&area, &reading());
        let mut work = Reading {
            step: "Transcribing".into(),
            ..reading()
        };
        assert!(run(&mut capsule, &Face::Processing, &work, 0.0, 2.0));
        work.fraction = Some(0.4);
        assert!(!run(&mut capsule, &Face::Processing, &work, 2.0, 4.0));
    }
}
