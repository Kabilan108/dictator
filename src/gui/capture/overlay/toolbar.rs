//! The toolbar: the recording's controls, its progress and the card at the
//! end, centred above the bottom edge of the recorded output in the dictation
//! island's look.
//!
//! It is a surface of its own, so that niri can leave it out of recordings.
//! That surface has one size and is click-through except over the toolbar.

use rune::{Color, El, Icon, Spring, TextStyle, Tx, el, icon, row, text};

use crate::capture::drawing_keys::{DrawingAction, DrawingKeys};
use crate::capture::model::{InkColor, Tool};
use crate::capture::protocol::KeyDisplay;

use super::super::super::controls::Paint;
use super::super::super::icons::{PAUSE, PLAY, TRASH};
use super::board::seconds;
use super::card::{CHECK_DRAWN, Card};
use super::marks::ink_color;
use super::spring::{MAX_STEP, OPACITY, Track};
use super::stage::{Shared, Stage};
use super::strip::{
    ARROW, Act, BUTTON, Click, GAP, GLYPH, KEYBOARD, KEYBOARD_OFF, Look, NUMBER, PAD_BUTTON,
    PAD_TEXT, PEN, POINTER, Press, RECTANGLE, STOP, Strip, clock, icon_button, label_button,
    label_style, ring, rule, warning_ink,
};

/// The layer-shell namespace that niri's layer rule names.
pub(super) const NAMESPACE: &str = "dictator-capture-toolbar";
/// Between the toolbar and the screen's bottom edge. The dictation island
/// moves out of the way by this contract, so neither number changes alone.
pub(super) const EDGE_GAP: f32 = 28.0;
pub(super) const TALLEST: f32 = 64.0;
/// Room for the widest toolbar and its shadow.
pub(super) const SURFACE: (f32, f32) = (1040.0, EDGE_GAP + TALLEST + 28.0);
/// Kept free of the toolbar at both sides of a narrow screen.
const MARGIN: f32 = 12.0;

const HEIGHT: f32 = 52.0;
const SEED: f32 = 24.0;
const RADIUS: f32 = 22.0;
const DOT: f32 = 9.0;
const TOOL_W: f32 = 36.0;
const SWATCH_W: f32 = 26.0;
const SWATCH_DOT: f32 = 13.0;
const TOOL_RADIUS: f32 = 11.0;
const TOOL_GLYPH: f32 = 16.0;
const LETTER: f32 = 9.5;
const LETTER_H: f32 = 11.0;

const SHAPE: Spring = Spring::new(0.42, 0.2);
const CONTENT_IN: Spring = Spring::new(0.36, 0.1);
const CONTENT_OUT: Spring = Spring::new(0.22, 0.0);
const SHOW: Spring = Spring::new(0.32, 0.12);
const HIDE: Spring = Spring::new(0.26, 0.0);
/// How far it rises into place.
const SINK: f32 = 8.0;

/// How long "Discard?" waits for the second press.
const ASKS: f64 = 3.0;
/// How long the card stays after the last thing that happened to it.
const STAYS: f64 = 10.0;
/// How long it stays at least once the pointer has left it.
const LINGERS: f64 = 2.0;
/// A pointer that has not moved for this long is only parked on the toolbar.
const PARKED: f64 = 1.5;

const TOOLS: [(Tool, &str, &Icon); 4] = [
    (Tool::Pen, "Pen", &PEN),
    (Tool::Pin, "Numbered pin", &NUMBER),
    (Tool::Arrow, "Arrow", &ARROW),
    (Tool::Rectangle, "Rectangle", &RECTANGLE),
];

pub(super) const COLORS: [(InkColor, &str); 5] = [
    (InkColor::Red, "Red"),
    (InkColor::Yellow, "Yellow"),
    (InkColor::Green, "Green"),
    (InkColor::Blue, "Blue"),
    (InkColor::White, "White"),
];

/// What gives way on a narrow output, more with each. Stop, the bin and the
/// warning that typing is shown go last.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Squeeze {
    Nothing,
    Colors,
    Tools,
    Words,
}

/// What the toolbar is about.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Face {
    Recording,
    Processing,
    Ended(Card),
}

impl Face {
    fn is_like(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// Whether it goes by itself after a while.
    fn passes(&self) -> bool {
        matches!(self, Self::Ended(card) if !card.stays)
    }
}

/// What the toolbar's faces show now.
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
    pub(super) keys: DrawingKeys,
    /// Which pressed keys are on screen and in the movie.
    pub(super) shows: KeyDisplay,
    pub(super) can_change_shows: bool,
    pub(super) step: String,
    pub(super) fraction: Option<f32>,
    /// There is an annotation under way to give up on.
    pub(super) can_give_up: bool,
    /// When something last happened to the finished recording that could be
    /// seen; `None` while nothing can.
    pub(super) news_at: Option<f64>,
    /// The screen's width in points, once known.
    pub(super) screen: Option<f32>,
}

impl Reading {
    fn room(&self) -> f32 {
        self.screen
            .map_or(SURFACE.0, |screen| screen.min(SURFACE.0))
            - MARGIN * 2.0
    }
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

pub(super) struct Toolbar {
    /// The recording it belongs to for as long as it is there.
    run: u64,
    layers: Vec<Layer>,
    width: Track,
    height: Track,
    /// 0 gone, 1 in place.
    show: Track,
    now: Option<f64>,
    /// When "Discard?" was asked, while it is.
    asked: Option<f64>,
    /// When the bin was last pressed.
    binned: f64,
    over: bool,
    /// When the pointer last did something here, or left.
    stirred: f64,
}

impl Toolbar {
    pub(super) fn new(run: u64) -> Self {
        let mut show = Track::new(0.0, OPACITY);
        show.target = 1.0;
        Self {
            run,
            layers: Vec::new(),
            width: Track::new(SEED, 1.0),
            height: Track::new(SEED, 1.0),
            show,
            now: None,
            asked: None,
            binned: f64::NEG_INFINITY,
            over: false,
            stirred: f64::NEG_INFINITY,
        }
    }

    pub(super) fn run(&self) -> u64 {
        self.run
    }

    /// Seconds of `CLOCK_MONOTONIC` at the last step.
    pub(super) fn now(&self) -> Option<f64> {
        self.now
    }

    fn face(&self) -> Option<&Face> {
        let layer = self.layers.last().filter(|layer| !layer.leaving())?;
        Some(&layer.face)
    }

    pub(super) fn leave(&mut self) {
        self.show.target = 0.0;
        self.over = false;
    }

    pub(super) fn leaving(&self) -> bool {
        self.show.target == 0.0
    }

    pub(super) fn gone(&self) -> bool {
        self.leaving() && self.show.x < 0.01
    }

    pub(super) fn hover(&mut self, over: bool, now: f64) {
        self.over = over;
        self.stirred = now;
    }

    pub(super) fn stir(&mut self, now: f64) {
        self.stirred = now;
    }

    pub(super) fn is_pointed_at(&self) -> bool {
        self.over
    }

    /// Whether what the pointer does is meant for the toolbar.
    pub(super) fn has_pointer(&self, now: f64) -> bool {
        self.over && now < self.stirred + PARKED
    }

    /// A press on the bin. The second one is an answer if it comes in time and
    /// is not the rest of a double click. Rune does not count one as such when
    /// the pointer slipped in between, so the time alone is enough as well.
    pub(super) fn press_bin(&mut self, click: Click) -> bool {
        let now = seconds(click.now_ns);
        let repeats = click.count > 1 || now <= self.binned + click.double;
        self.binned = now;
        if self.asked.is_none_or(|at| now >= at + ASKS) {
            self.asked = Some(now);
            return false;
        }
        if !repeats {
            self.asked = None;
        }
        !repeats
    }

    fn asks(&self) -> bool {
        self.asked.is_some()
    }

    /// When the card goes by itself.
    pub(super) fn leaves_at(&self, reading: &Reading) -> Option<f64> {
        let passes = self.face().is_some_and(Face::passes) && !self.over && !self.leaving();
        let news_at = reading.news_at.filter(|_| passes)?;
        Some((news_at + STAYS).max(self.stirred + LINGERS))
    }

    /// Moves on and says whether anything still moves.
    pub(super) fn step(&mut self, wanted: Face, reading: &Reading, now: f64) -> bool {
        let dt = self.now.map_or(0.0, |last| (now - last) as f32);
        let dt = dt.clamp(0.0, MAX_STEP);
        self.now = Some(now);
        if wanted != Face::Recording || self.asked.is_some_and(|at| now >= at + ASKS) {
            self.asked = None;
        }
        // What it leaves with is what it showed.
        if !self.leaving() {
            self.turn_to(wanted, reading, now);
        }
        let show = if self.leaving() { HIDE } else { SHOW };
        let mut moving = self.show.step(show, dt);
        moving |= self.width.step(SHAPE, dt);
        moving |= self.height.step(SHAPE, dt);
        for layer in &mut self.layers {
            let spring = if layer.leaving() {
                CONTENT_OUT
            } else {
                CONTENT_IN
            };
            moving |= layer.presence.step(spring, dt);
            moving |= matches!(layer.face, Face::Ended(_)) && now - layer.since < CHECK_DRAWN;
        }
        self.layers
            .retain(|layer| !layer.leaving() || layer.presence.x > 0.01);
        let turning = match self.face() {
            Some(Face::Processing) => reading.fraction.is_none(),
            Some(Face::Ended(card)) => card.works(),
            _ => false,
        };
        moving || turning
    }

    fn turn_to(&mut self, wanted: Face, reading: &Reading, now: f64) {
        let size = self.fit(&wanted, reading);
        [self.width.target, self.height.target] = size;
        if let Some(layer) = self.layers.last_mut()
            && !layer.leaving()
            && layer.face.is_like(&wanted)
        {
            layer.face = wanted;
            return;
        }
        let first = self.layers.is_empty();
        for layer in &mut self.layers {
            layer.presence.target = 0.0;
        }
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
        }
    }

    /// When something changes although nothing moves.
    pub(super) fn deadline(&self, reading: &Reading) -> Option<f64> {
        let now = self.now?;
        let parked = self.has_pointer(now).then_some(self.stirred + PARKED);
        let ticking = self.face() == Some(&Face::Recording) && !reading.paused;
        let second =
            ticking.then(|| now + (1_000 - reading.elapsed_ms % 1_000) as f64 / 1e3 + 1e-3);
        let asked = self.asked.map(|at| at + ASKS);
        [parked, second, asked, self.leaves_at(reading)]
            .into_iter()
            .flatten()
            .reduce(f64::min)
    }

    /// `[x, y, width, height]` on something `size` large whose bottom edge is
    /// the screen's: its own surface, or the whole screen.
    pub(super) fn rect(&self, size: [f32; 2]) -> [f32; 4] {
        let height = self.height.x.clamp(1.0, TALLEST);
        let width = self.width.x.max(height);
        [
            (size[0] - width) / 2.0,
            size[1] - EDGE_GAP - height,
            width,
            height,
        ]
    }

    fn fit(&self, face: &Face, reading: &Reading) -> [f32; 2] {
        // Measuring reads only the type scale, which both appearances share.
        let p = Paint::new(true, 1.0);
        let (strip, height) = self.content(p, face, reading, 0.0, 0.0, None);
        let width = strip.width.min(reading.room());
        [width.ceil(), height.max(HEIGHT).ceil()]
    }

    fn content(
        &self,
        p: Paint,
        face: &Face,
        reading: &Reading,
        now: f64,
        since: f64,
        live: Option<u64>,
    ) -> (Strip, f32) {
        let build = |squeeze: Squeeze| match face {
            Face::Recording => (recording(p, reading, self.asks(), squeeze, live), HEIGHT),
            Face::Processing => (processing(p, reading, now, live), HEIGHT),
            Face::Ended(card) => card.strip(p, now, since, squeeze > Squeeze::Nothing, live),
        };
        let more = [Squeeze::Colors, Squeeze::Tools, Squeeze::Words];
        let mut content = build(Squeeze::Nothing);
        for squeeze in more {
            if content.0.width > reading.room() {
                content = build(squeeze);
            }
        }
        content
    }

    pub(super) fn view(&self, p: Paint, size: [f32; 2], reading: &Reading, now: f64) -> Option<El> {
        let shown = self.show.x.clamp(0.0, 1.0);
        if shown < 0.005 || self.layers.is_empty() {
            return None;
        }
        let [x, y, width, height] = self.rect(size);
        let radius = (height / 2.0).min(RADIUS);
        let live = (!self.leaving()).then_some(self.run);
        let failed = matches!(self.face(), Some(Face::Ended(card)) if card.failed());
        let mut body = el()
            .key("toolbar")
            .pin(Some(x), Some(y + (1.0 - self.show.x) * SINK), None, None)
            .size(width, height)
            .radius(radius)
            .clip_corners([radius; 4])
            .fill(surface(p, failed))
            .border(p.hair, edge(p, failed))
            .role("toolbar")
            .label("Screen recording");
        for shadow in &p.k.elevation.floating {
            body = body.box_shadow(*shadow);
        }
        if shown < 1.0 {
            body = body.opacity(shown);
        }
        if live.is_some() {
            body = body
                .hit()
                .on_hover_change(|shared: &mut Shared, over: bool, tx: &mut Tx| {
                    shared.act(|stage, now| stage.hover_toolbar(over, now));
                    tx.instant();
                })
                .on_pointer_move_local(|shared: &mut Shared, _, tx: &mut Tx| {
                    shared.act(Stage::pointer_on_toolbar);
                    tx.instant();
                });
        }
        Some(body.children(self.layers.iter().map(|layer| {
            let live = live.filter(|_| !layer.leaving());
            let (strip, tall) = self.content(p, &layer.face, reading, now, now - layer.since, live);
            let (wide, tall) = (strip.width, tall.max(HEIGHT));
            // Stop is at the end, so that is what stays on the screen.
            let room = reading.room();
            let left = if wide > room {
                room - wide
            } else {
                (width - wide) / 2.0
            };
            let content = strip
                .view()
                .key(name(&layer.face))
                .pin(Some(left), Some((height - tall) / 2.0), None, None)
                .size(wide, tall);
            let presence = layer.presence.x.clamp(0.0, 1.0);
            if presence < 1.0 {
                content.opacity(presence)
            } else {
                content
            }
        })))
    }
}

fn name(face: &Face) -> &'static str {
    match face {
        Face::Recording => "recording",
        Face::Processing => "processing",
        Face::Ended(_) => "ended",
    }
}

fn surface(p: Paint, failed: bool) -> Color {
    let base = if p.k.dark { p.k.c.black } else { p.k.c.bg_base };
    if failed {
        base.mix(p.danger(), 0.15)
    } else {
        base
    }
}

fn edge(p: Paint, failed: bool) -> Color {
    if failed {
        p.k.c.danger.border
    } else if p.k.dark {
        p.k.c.white.alpha(0.16)
    } else {
        p.k.c.border_weak
    }
}

/// Steady: a light that breathes would redraw the screen all through a
/// recording.
fn light(p: Paint, reading: &Reading) -> El {
    let mark = if reading.paused {
        icon(&PAUSE, DOT + 2.0).color(p.muted())
    } else {
        el().size(DOT, DOT).radius(DOT / 2.0).fill(p.danger())
    };
    row().center().a11y_hidden().child(mark)
}

/// An ink colour as it reads on the toolbar.
fn readable(p: Paint, color: InkColor) -> Color {
    match color {
        InkColor::White if !p.k.dark => p.muted(),
        InkColor::Yellow if !p.k.dark => ink_color(color).mix(p.k.c.black, 0.3),
        _ => ink_color(color),
    }
}

fn time_style(p: Paint) -> TextStyle {
    p.numeric(label_style(p))
}

fn recording(
    p: Paint,
    reading: &Reading,
    asks: bool,
    squeeze: Squeeze,
    live: Option<u64>,
) -> Strip {
    let act = |act: Act| live.map(|run| Press { run, act });
    let bin = if asks {
        let look = Look {
            key: "bin",
            glyph: None,
            label: "Discard?",
            ink: p.danger(),
            fill: Some(p.danger().alpha(0.2)),
        };
        label_button(p, look, false, act(Stage::bin_pressed))
    } else {
        let look = Look {
            key: "bin",
            glyph: Some(&TRASH),
            label: "Discard the recording",
            ink: p.muted(),
            fill: None,
        };
        icon_button(p, look, act(Stage::bin_pressed))
    };
    let ink = if reading.paused {
        p.muted()
    } else {
        p.strong()
    };
    let (glyph, label): (&'static Icon, _) = if reading.paused {
        (&PLAY, "Resume")
    } else {
        (&PAUSE, "Pause")
    };
    let pause = Look {
        key: "pause",
        glyph: Some(glyph),
        label,
        ink: p.text(),
        fill: None,
    };
    let stop = Look {
        key: "stop",
        glyph: Some(&STOP),
        label: "Stop recording",
        ink: p.danger(),
        fill: Some(p.danger().alpha(0.16)),
    };
    let add = |strip: Strip, (width, part): (f32, El)| strip.add(width, part);
    Strip::default()
        .gap(PAD_BUTTON)
        .then(|strip| add(strip, bin))
        .gap(GAP)
        .add(DOT, light(p, reading))
        .gap(8.0)
        .text(&clock(reading.elapsed_ms), time_style(p), ink)
        .then(|strip| {
            if !reading.can_draw || squeeze >= Squeeze::Tools {
                return strip.gap(GAP);
            }
            let live = live.filter(|_| !reading.paused);
            let faded = if reading.paused { 0.4 } else { 1.0 };
            let colors = squeeze < Squeeze::Colors;
            let strip = tools(p, add(strip, rule(p)), reading, colors, live, faded);
            add(strip, rule(p))
        })
        .then(
            |strip| match shown_keys(p, reading, squeeze == Squeeze::Words, live) {
                Some(keys) => add(strip, keys).gap(4.0),
                None => strip,
            },
        )
        .then(|strip| add(strip, icon_button(p, pause, act(Stage::pause_pressed))))
        .gap(4.0)
        .then(|strip| add(strip, icon_button(p, stop, act(Stage::stop_pressed))))
        .gap(PAD_BUTTON)
}

/// Turns shown shortcuts on and off. Typed text can be a password, so while
/// that is shown the button says so in words, and is there even if it can do
/// nothing.
fn shown_keys(p: Paint, reading: &Reading, compact: bool, live: Option<u64>) -> Option<(f32, El)> {
    let typing = reading.shows == KeyDisplay::All;
    if !reading.can_change_shows && !typing {
        return None;
    }
    let (glyph, label, ink, fill): (&'static Icon, _, _, _) = match reading.shows {
        KeyDisplay::Off => (&KEYBOARD_OFF, "Show shortcuts", p.muted(), None),
        KeyDisplay::Shortcuts => (&KEYBOARD, "Hide shortcuts", p.strong(), Some(p.k.c.pressed)),
        KeyDisplay::All => (
            &KEYBOARD,
            "Stop showing typing",
            warning_ink(p),
            Some(p.warning().alpha(0.16)),
        ),
    };
    let look = Look {
        key: "shown-keys",
        glyph: Some(glyph),
        label,
        ink,
        fill,
    };
    let press = live.filter(|_| reading.can_change_shows).map(|run| Press {
        run,
        act: Stage::shown_keys_pressed,
    });
    Some(label_button(p, look, compact || !typing, press))
}

/// The pointer, the tools and the colours, each with its key under it.
fn tools(
    p: Paint,
    strip: Strip,
    reading: &Reading,
    colors: bool,
    live: Option<u64>,
    faded: f32,
) -> Strip {
    let ink = readable(p, reading.color);
    let press = |act: Act| live.map(|run| Press { run, act });
    let pointer = tool(
        p,
        &POINTER,
        ("Stop drawing", "Esc"),
        (!reading.drawing).then_some(p.strong()),
        press(Stage::pointer_pressed),
    );
    let mut strip = strip.add(TOOL_W, pointer.opacity(faded));
    for (kind, label, glyph) in TOOLS {
        let act: Act = match kind {
            Tool::Pen => |stage, click| stage.tool_pressed(Tool::Pen, click),
            Tool::Pin => |stage, click| stage.tool_pressed(Tool::Pin, click),
            Tool::Arrow => |stage, click| stage.tool_pressed(Tool::Arrow, click),
            Tool::Rectangle => |stage, click| stage.tool_pressed(Tool::Rectangle, click),
        };
        let key = reading.keys.key(DrawingAction::Tool(kind));
        let on = reading.drawing && kind == reading.tool;
        let button = tool(
            p,
            glyph,
            (label, &shown(key)),
            on.then_some(ink),
            press(act),
        );
        strip = strip.add(TOOL_W, button.opacity(faded));
    }
    if !colors {
        return strip;
    }
    strip = strip.gap(GAP);
    for (color, label) in COLORS {
        let act: Act = match color {
            InkColor::Red => |stage, _| stage.set_color(InkColor::Red),
            InkColor::Yellow => |stage, _| stage.set_color(InkColor::Yellow),
            InkColor::Green => |stage, _| stage.set_color(InkColor::Green),
            InkColor::Blue => |stage, _| stage.set_color(InkColor::Blue),
            InkColor::White => |stage, _| stage.set_color(InkColor::White),
        };
        let key = reading.keys.key(DrawingAction::Color(color));
        let on = color == reading.color;
        let button = swatch(p, color, (label, &shown(key)), on, press(act));
        strip = strip.add(SWATCH_W, button.opacity(faded));
    }
    strip
}

fn shown(key: char) -> String {
    key.to_ascii_uppercase().to_string()
}

/// Something to choose, over the key that chooses it.
fn choice(
    p: Paint,
    width: f32,
    (label, key): (&str, &str),
    ink: Color,
    mark: El,
    press: Option<Press>,
) -> El {
    let mut letter = p.k.ty.small_medium.lh(LETTER_H);
    letter.size = LETTER;
    let mark_h = BUTTON - LETTER_H - 7.0;
    let choice = el()
        .key(label.to_owned())
        .size(width, BUTTON)
        .radius(TOOL_RADIUS)
        .role("button")
        .label(format!("{label} ({key})"))
        .child(
            row()
                .pin(Some(0.0), Some(3.0), None, None)
                .size(width, mark_h)
                .center()
                .child(mark),
        )
        .child(
            row()
                .pin(Some(0.0), Some(3.0 + mark_h), None, None)
                .size(width, LETTER_H)
                .center()
                .child(text(key.to_owned()).font(letter).color(ink).max_lines(1)),
        );
    let Some(press) = press else {
        return choice;
    };
    choice
        .hover_fill(p.k.c.hover)
        .press_fill(p.k.c.pressed)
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

/// `on` is the colour it lights up in while it is the one in use.
fn tool(
    p: Paint,
    glyph: &'static Icon,
    label: (&str, &str),
    on: Option<Color>,
    press: Option<Press>,
) -> El {
    let mark = icon(glyph, TOOL_GLYPH).color(on.unwrap_or(p.text()));
    let button = choice(p, TOOL_W, label, on.unwrap_or(p.muted()), mark, press);
    match on {
        Some(ink) => button
            .fill(ink.alpha(0.2))
            .hover_fill(ink.alpha(0.28))
            .press_fill(ink.alpha(0.34)),
        None => button,
    }
}

fn swatch(p: Paint, color: InkColor, label: (&str, &str), on: bool, press: Option<Press>) -> El {
    let mut dot = el()
        .size(SWATCH_DOT, SWATCH_DOT)
        .radius(SWATCH_DOT / 2.0)
        .fill(ink_color(color));
    if color == InkColor::White && !p.k.dark {
        dot = dot.border(1.0, p.k.c.border_strong);
    }
    let ring = SWATCH_DOT + 7.0;
    let mark = if on {
        row()
            .size(ring, ring)
            .radius(ring / 2.0)
            .center()
            .border(1.5, readable(p, color))
            .child(dot)
    } else {
        dot
    };
    let ink = if on { p.text() } else { p.muted() };
    choice(p, SWATCH_W, label, ink, mark, press)
}

/// The way out is where the bin was, and says what is left after it.
fn processing(p: Paint, reading: &Reading, now: f64, live: Option<u64>) -> Strip {
    let strip = if reading.can_give_up {
        let look = Look {
            key: "give-up",
            glyph: None,
            label: "Skip annotation, keep the movie",
            ink: p.text(),
            fill: Some(p.k.c.hover),
        };
        let (width, button) = label_button(
            p,
            look,
            false,
            live.map(|run| Press {
                run,
                act: Stage::give_up_pressed,
            }),
        );
        let (rule_w, line) = rule(p);
        Strip::default()
            .gap(PAD_BUTTON)
            .add(width, button)
            .add(rule_w, line)
    } else {
        Strip::default().gap(PAD_TEXT)
    };
    strip
        .add(GLYPH, row().center().child(ring(p, reading.fraction, now)))
        .gap(GAP)
        .text(&reading.step, label_style(p), p.text())
        .gap(PAD_TEXT + 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::protocol::{Action, Job, Phase, State};

    fn reading() -> Reading {
        Reading {
            can_draw: true,
            can_change_shows: true,
            step: "Transcribing".into(),
            ..Reading::default()
        }
    }

    fn run(toolbar: &mut Toolbar, face: &Face, reading: &Reading, from: f64, to: f64) -> bool {
        let (mut now, mut moving) = (from, false);
        while now < to {
            moving = toolbar.step(face.clone(), reading, now);
            now += 1.0 / 60.0;
        }
        moving
    }

    fn width(face: &Face, reading: &Reading) -> f32 {
        let mut toolbar = Toolbar::new(1);
        run(&mut toolbar, face, reading, 0.0, 2.0);
        let [x, y, width, height] = toolbar.rect([1280.0, 720.0]);
        assert!(height <= TALLEST && (y + height - (720.0 - EDGE_GAP)).abs() < 0.01);
        assert!((x + width / 2.0 - 640.0).abs() < 0.01, "centred");
        width
    }

    #[test]
    fn everything_fits_across_the_screen() {
        let mut full = Reading {
            elapsed_ms: 35_999_000,
            drawing: true,
            pen: true,
            shows: KeyDisplay::All,
            screen: Some(1_280.0),
            ..reading()
        };
        let wide = width(&Face::Recording, &full);
        assert!(wide < 860.0, "{wide} of 1280");

        let job =
            serde_json::json!({"kind": "meeting", "phase": "error", "error": "no ".repeat(90)});
        let state = State {
            phase: Phase::Done,
            job: Some(serde_json::from_value::<Job>(job).unwrap()),
            actions: vec![
                Action::Copy,
                Action::Open,
                Action::OpenFolder,
                Action::Publish,
                Action::Meeting,
                Action::Dismiss,
            ],
            ..State::default()
        };
        let card = Face::Ended(Card::new(&state));
        for screen in [640.0, 1_280.0] {
            full.screen = Some(screen);
            let card = width(&card, &full);
            assert!(card <= screen - MARGIN * 2.0, "{card} of {screen}");
        }
    }

    #[test]
    fn unknown_progress_turns_and_known_progress_rests() {
        let mut toolbar = Toolbar::new(1);
        let mut work = reading();
        assert!(run(&mut toolbar, &Face::Processing, &work, 0.0, 2.0));
        work.fraction = Some(0.4);
        assert!(!run(&mut toolbar, &Face::Processing, &work, 2.0, 4.0));
    }

    /// A card that turned into "Processing" on its way out would look as if
    /// something had started.
    #[test]
    fn it_leaves_with_what_it_showed() {
        let mut toolbar = Toolbar::new(1);
        run(&mut toolbar, &Face::Recording, &reading(), 0.0, 1.0);
        toolbar.leave();
        toolbar.step(Face::Processing, &reading(), 1.0);
        assert_eq!(toolbar.face(), Some(&Face::Recording));
        run(&mut toolbar, &Face::Processing, &reading(), 1.0, 2.0);
        assert!(toolbar.gone());
    }
}
