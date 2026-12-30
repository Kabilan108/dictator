//! The toolbar: the recording's controls, its progress and the card at the
//! end, centred above the bottom edge of the recorded output in the dictation
//! island's look.
//!
//! It is a surface of its own, so that niri can leave it out of recordings.
//! That surface has one size and is click-through except over the toolbar.
//!
//! Once a bar is there no button in it moves or changes its size, whatever is
//! pressed or happens. What depends on words has room for the longest of them.

use rune::{Color, El, Icon, Spring, Tx, el, icon, row, text};

use crate::capture::drawing_keys::{DrawingAction, DrawingKeys};
use crate::capture::model::{InkColor, Tool};
use crate::capture::protocol::KeyDisplay;

use super::super::super::controls::Paint;
use super::super::super::icons::{PAUSE, PLAY, TRASH};
use super::card::{CHECK_DRAWN, Card};
use super::marks::ink_color;
use super::spring::{MAX_STEP, OPACITY, Track};
use super::stage::{Shared, Stage};
use super::strip::{
    ARROW, Act, BUTTON, BUTTON_GAP, CHECK, GAP, GLYPH, KEYBOARD, KEYBOARD_OFF, Look, NUMBER, PAD,
    PAD_END, PEN, Press, RECTANGLE, SKIP, STOP, Strip, UNAVAILABLE, clock, icon_button,
    label_style, pressable, ring, widest,
};

/// The layer-shell namespace that niri's layer rule names.
pub(super) const NAMESPACE: &str = "dictator-capture-toolbar";
/// Between the toolbar and the screen's bottom edge. The dictation island
/// moves out of the way by this contract, so neither number changes alone.
pub(super) const EDGE_GAP: f32 = 28.0;
pub(super) const TALLEST: f32 = 64.0;
/// Room for the widest toolbar, its shadow and a hover label above it.
pub(super) const SURFACE: (f32, f32) = (1040.0, EDGE_GAP + TALLEST + 48.0);
/// Kept free of the toolbar at both sides of a narrow screen.
const MARGIN: f32 = 12.0;

pub(super) const HEIGHT: f32 = 40.0;
const SEED: f32 = 24.0;
const RADIUS: f32 = HEIGHT / 2.0;
/// Between the bar and the tools beside it.
const PART_GAP: f32 = 8.0;
const DOT: f32 = 9.0;
const DOT_GAP: f32 = 8.0;
const SWATCH_W: f32 = 22.0;
const SWATCH_DOT: f32 = 13.0;

const SHAPE: Spring = Spring::new(0.42, 0.2);
const CONTENT_IN: Spring = Spring::new(0.36, 0.1);
const CONTENT_OUT: Spring = Spring::new(0.22, 0.0);
const SHOW: Spring = Spring::new(0.32, 0.12);
const HIDE: Spring = Spring::new(0.26, 0.0);
/// How far it rises into place.
const SINK: f32 = 8.0;

/// How long a question waits for the second press.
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

/// Every step the service and the analysis name. A longer one is cut.
const STEPS: [&str; 6] = [
    "Saving the recording",
    "Reading the recording",
    "Transcribing",
    "Choosing frames",
    "Rendering frames",
    "Saving",
];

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
    pub(super) can_draw: bool,
    pub(super) tool: Tool,
    pub(super) color: InkColor,
    pub(super) keys: DrawingKeys,
    /// The draw key as it is called on a keyboard.
    pub(super) draw_key: String,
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

/// A face laid out: its row, which stands on the bar's bottom, what is over
/// that, and how tall both are.
pub(super) struct Content {
    pub(super) strip: Strip,
    pub(super) above: Option<El>,
    pub(super) height: f32,
}

impl From<Strip> for Content {
    fn from(strip: Strip) -> Self {
        Self {
            strip,
            above: None,
            height: HEIGHT,
        }
    }
}

pub(super) struct Toolbar {
    /// The recording it belongs to for as long as it is there.
    run: u64,
    layers: Vec<Layer>,
    width: Track,
    height: Track,
    /// How far the tools are out beside the bar.
    tools: Track,
    /// 0 gone, 1 in place.
    show: Track,
    now: Option<f64>,
    /// When "Discard?" or "Skip?" was asked, while it is.
    asked: Option<f64>,
    /// The recording's bar is this wide. Its progress is no narrower, so the
    /// first button stays where it was.
    bar: f32,
    /// There was an annotation to give up on.
    skips: bool,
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
            tools: Track::new(0.0, tools_width(true)),
            show,
            now: None,
            asked: None,
            bar: 0.0,
            skips: false,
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

    pub(super) fn ask(&mut self, now: f64) {
        self.asked = Some(now);
    }

    /// Whether the question was still there to be answered.
    pub(super) fn answer(&mut self, now: f64) -> bool {
        self.asked.take().is_some_and(|at| now < at + ASKS)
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
        let same = self.face().is_some_and(|face| face.is_like(&wanted));
        let over = self.asked.is_some_and(|at| now >= at + ASKS);
        let answered = wanted == Face::Processing && !reading.can_give_up;
        if !same || over || answered {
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
        moving |= self.tools.step(SHAPE, dt);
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

    fn turn_to(&mut self, mut wanted: Face, reading: &Reading, now: f64) {
        self.skips |= reading.can_give_up;
        let last = self.layers.last_mut().filter(|layer| !layer.leaving());
        let last = last.filter(|layer| layer.face.is_like(&wanted));
        if let (Some(layer), Face::Ended(card)) = (&last, &mut wanted)
            && let Face::Ended(before) = &layer.face
        {
            card.keep_buttons(before);
        }
        let turns = last.is_none();
        if let Some(layer) = last {
            layer.face = wanted.clone();
        }
        [self.width.target, self.height.target] = self.fit(&wanted, reading);
        if wanted == Face::Recording {
            self.bar = self.width.target;
        }
        let out = wanted == Face::Recording && reading.drawing && self.tools_fit(reading).is_some();
        self.tools.target = if out { 1.0 } else { 0.0 };
        if !turns {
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

    /// `[x, y, width, height]` of the bar on something `size` large whose bottom
    /// edge is the screen's: its own surface, or the whole screen.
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

    /// Whether the bar or the tools beside it are at this point of it.
    pub(super) fn covers(&self, size: [f32; 2], reading: &Reading, [x, y]: [f32; 2]) -> bool {
        let [left, top, width, height] = self.rect(size);
        let tools = self.tools_fit(reading).map_or(0.0, tools_width) * self.tools.x;
        let right = left + width + if tools > 0.0 { PART_GAP + tools } else { 0.0 };
        (left..=right).contains(&x) && (top..=top + height).contains(&y)
    }

    /// Whether there is room for the tools to the right of the bar, and for the
    /// colours as well.
    fn tools_fit(&self, reading: &Reading) -> Option<bool> {
        let room = (reading.room() - self.bar) / 2.0 - PART_GAP;
        [true, false]
            .into_iter()
            .find(|colors| tools_width(*colors) <= room)
    }

    fn fit(&self, face: &Face, reading: &Reading) -> [f32; 2] {
        // Measuring reads only the type scale, which both appearances share.
        let p = Paint::new(true, 1.0);
        let content = self.content(p, face, reading, 0.0, 0.0, None);
        let width = content.strip.width.min(reading.room());
        [width.ceil(), content.height.ceil()]
    }

    fn content(
        &self,
        p: Paint,
        face: &Face,
        reading: &Reading,
        now: f64,
        since: f64,
        live: Option<u64>,
    ) -> Content {
        match face {
            Face::Recording => recording(p, reading, self.asks(), live).into(),
            Face::Processing => self.processing(p, reading, now, live).into(),
            Face::Ended(card) => {
                let full = card.content(p, now, since, false, live);
                if full.strip.width <= reading.room() {
                    full
                } else {
                    card.content(p, now, since, true, live)
                }
            }
        }
    }

    pub(super) fn view(&self, p: Paint, size: [f32; 2], reading: &Reading, now: f64) -> Option<El> {
        let shown = self.show.x.clamp(0.0, 1.0);
        if shown < 0.005 || self.layers.is_empty() {
            return None;
        }
        let [x, y, width, height] = self.rect(size);
        let live = (!self.leaving()).then_some(self.run);
        let failed = matches!(self.face(), Some(Face::Ended(card)) if card.failed());
        let bar = part(p, "bar", [0.0, 0.0, width, height], failed, live)
            .role("toolbar")
            .label("Screen recording")
            .children(
                self.layers
                    .iter()
                    .map(|layer| self.layer(p, layer, reading, now, [width, height], live)),
            );
        let colors = self.tools_fit(reading).unwrap_or_default();
        let wide = tools_width(colors);
        let out = self.tools.x.clamp(0.0, 1.0);
        let beside = (out > 0.01).then(|| {
            let rect = [width + PART_GAP, 0.0, wide * self.tools.x, HEIGHT];
            let live = live.filter(|_| self.tools.target > 0.0);
            part(p, "tools", rect, false, live)
                .role("toolbar")
                .label("Drawing tools")
                .opacity(out)
                .child(
                    tools(p, reading, colors, live)
                        .view()
                        .pin(Some(0.0), Some(0.0), None, None)
                        .size(wide, HEIGHT),
                )
        });
        let reach = beside
            .as_ref()
            .map_or(0.0, |_| PART_GAP + wide * self.tools.x);
        let mut both = el()
            .key("both")
            .pin(Some(x), Some(y + (1.0 - self.show.x) * SINK), None, None)
            .size(width + reach, height)
            .child(bar)
            .children(beside);
        if shown < 1.0 {
            both = both.opacity(shown);
        }
        if live.is_none() {
            return Some(both);
        }
        Some(
            both.on_hover_change(|shared: &mut Shared, over: bool, tx: &mut Tx| {
                shared.act(|stage, now| stage.hover_toolbar(over, now));
                tx.instant();
            })
            .on_pointer_move_local(|shared: &mut Shared, _, tx: &mut Tx| {
                shared.act(Stage::pointer_on_toolbar);
                tx.instant();
            }),
        )
    }

    fn layer(
        &self,
        p: Paint,
        layer: &Layer,
        reading: &Reading,
        now: f64,
        [width, height]: [f32; 2],
        live: Option<u64>,
    ) -> El {
        let live = live.filter(|_| !layer.leaving());
        let content = self.content(p, &layer.face, reading, now, now - layer.since, live);
        let wide = content.strip.width;
        // Stop is at the end, so that is what stays on the screen.
        let room = reading.room();
        let left = if wide > room {
            room - wide
        } else {
            (width - wide) / 2.0
        };
        let line = content.height - HEIGHT;
        let above = content
            .above
            .map(|above| above.pin(Some(0.0), Some(0.0), None, None).size(wide, line));
        // A card without a second line has its words in the middle of its row.
        let row = if above.is_some() {
            HEIGHT
        } else {
            content.height
        };
        let presence = layer.presence.x.clamp(0.0, 1.0);
        el().key(name(&layer.face))
            .pin(Some(left), Some(height - content.height), None, None)
            .size(wide, content.height)
            .opacity(presence)
            .children(above)
            .child(
                content
                    .strip
                    .view()
                    .key("row")
                    .pin(Some(0.0), Some(content.height - row), None, None)
                    .size(wide, row),
            )
    }

    /// The way out is where the bin was, asks the same way and stays there once
    /// it was taken.
    fn processing(&self, p: Paint, reading: &Reading, now: f64, live: Option<u64>) -> Strip {
        let style = label_style(p);
        let around = PAD_END + BUTTON + GAP + GLYPH + DOT_GAP + PAD;
        let words = widest(&STEPS, style).max(self.bar - around);
        let strip = if self.skips {
            let look = Look {
                key: "bin",
                glyph: &SKIP,
                label: "Skip annotation, keep the movie",
                ink: p.muted(),
                fill: None,
            };
            let live = live.filter(|_| reading.can_give_up);
            Strip::default()
                .gap(PAD_END)
                .part(asking(
                    p,
                    look,
                    self.asks(),
                    ("Press again to skip", Stage::skip_confirmed),
                    live,
                ))
                .gap(GAP)
        } else {
            Strip::default().gap(PAD)
        };
        let (step, ink) = if self.asks() {
            ("Skip?", p.danger())
        } else {
            (&*reading.step, p.text())
        };
        strip
            .add(GLYPH, row().center().child(ring(p, reading.fraction, now)))
            .gap(DOT_GAP)
            .add(
                words,
                text(step.to_owned())
                    .font(style)
                    .color(ink)
                    .role("status")
                    .truncate(),
            )
            .gap(PAD)
    }
}

fn name(face: &Face) -> &'static str {
    match face {
        Face::Recording => "recording",
        Face::Processing => "processing",
        Face::Ended(_) => "ended",
    }
}

/// One of the two pieces the toolbar is made of.
fn part(p: Paint, key: &str, rect: [f32; 4], failed: bool, live: Option<u64>) -> El {
    let [x, y, width, height] = rect;
    let radius = (height / 2.0).min(RADIUS);
    let mut part = el()
        .key(key.to_owned())
        .pin(Some(x), Some(y), None, None)
        .size(width, height)
        .radius(radius)
        .clip_corners([radius; 4])
        .fill(surface(p, failed))
        .border(p.hair, edge(p, failed));
    for shadow in &p.k.elevation.floating {
        part = part.box_shadow(*shadow);
    }
    if live.is_some() { part.hit() } else { part }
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
    row().w(DOT).center().a11y_hidden().child(mark)
}

/// An ink colour as it reads on the toolbar.
fn readable(p: Paint, color: InkColor) -> Color {
    match color {
        InkColor::White if !p.k.dark => p.muted(),
        InkColor::Yellow if !p.k.dark => ink_color(color).mix(p.k.c.black, 0.3),
        _ => ink_color(color),
    }
}

/// A button that asks before it does something for good: the first press turns
/// it into a red check in the same place.
fn asking(
    p: Paint,
    look: Look,
    asks: bool,
    (again, confirm): (&str, Act),
    live: Option<u64>,
) -> (f32, El) {
    let press = |act: Act| live.map(|run| Press::new(run, act));
    if !asks {
        return icon_button(p, look, press(Stage::bin_pressed));
    }
    let look = Look {
        glyph: &CHECK,
        label: again,
        ink: p.danger(),
        fill: Some(p.danger().alpha(0.22)),
        ..look
    };
    // The press that asked would hide the label for as long as the pointer
    // stays, which is when it is needed.
    let (width, button) = icon_button(p, look, press(confirm));
    (width, button.help_open(live.is_some()))
}

fn recording(p: Paint, reading: &Reading, asks: bool, live: Option<u64>) -> Strip {
    let act = |act: Act| live.map(|run| Press::new(run, act));
    let plain = |key, glyph, label| Look {
        key,
        glyph,
        label,
        ink: p.text(),
        fill: None,
    };
    let bin = Look {
        ink: p.muted(),
        ..plain("bin", &TRASH, "Discard recording")
    };
    let (pause, turn): (_, Act) = if reading.paused {
        (plain("pause", &PLAY, "Resume"), Stage::resume_pressed)
    } else {
        (plain("pause", &PAUSE, "Pause"), Stage::pause_pressed)
    };
    let stop = Look {
        ink: p.danger(),
        fill: Some(p.danger().alpha(0.16)),
        ..plain("stop", &STOP, "Stop recording")
    };
    let words = p.numeric(label_style(p));
    let time = DOT + DOT_GAP + widest(&["0:00:00"], words);
    let time_w = time.max(widest(&["Discard?"], words));
    let time = if asks {
        row().center_y().child(
            text("Discard?")
                .font(words)
                .color(p.danger())
                .role("status")
                .max_lines(1),
        )
    } else {
        let ink = if reading.paused {
            p.muted()
        } else {
            p.strong()
        };
        let elapsed = text(clock(reading.elapsed_ms));
        row()
            .center_y()
            .gap(DOT_GAP)
            .child(light(p, reading))
            .child(elapsed.font(words).color(ink).max_lines(1))
    };
    Strip::default()
        .gap(PAD_END)
        .part(asking(
            p,
            bin,
            asks,
            ("Press again to discard", Stage::discard_confirmed),
            live,
        ))
        .gap(GAP)
        .add(time_w, time.key("time"))
        .gap(GAP)
        .then(|strip| {
            if !reading.can_draw {
                return strip;
            }
            strip
                .part(pen(p, reading, live))
                .gap(BUTTON_GAP)
                .part(shown_keys(p, reading, live))
                .gap(BUTTON_GAP)
        })
        .part(icon_button(p, pause, act(turn)))
        .gap(BUTTON_GAP)
        .part(icon_button(p, stop, act(Stage::stop_pressed)))
        .gap(PAD_END)
}

/// Lit in the ink's colour while drawing, which the tools beside the bar then
/// belong to.
fn pen(p: Paint, reading: &Reading, live: Option<u64>) -> (f32, El) {
    let ink = readable(p, reading.color);
    let (label, act): (_, Act) = if reading.drawing {
        ("Stop drawing (Esc)".to_owned(), Stage::stop_drawing_pressed)
    } else {
        (format!("Draw ({})", reading.draw_key), Stage::draw_pressed)
    };
    let look = Look {
        key: "pen",
        glyph: &PEN,
        label: &label,
        ink: if reading.drawing { ink } else { p.text() },
        fill: reading.drawing.then(|| ink.alpha(0.2)),
    };
    let live = live.filter(|_| !reading.paused);
    let (width, button) = icon_button(p, look, live.map(|run| Press::new(run, act)));
    let there = if reading.paused { UNAVAILABLE } else { 1.0 };
    (width, button.opacity(there))
}

/// Turns shown shortcuts on and off. Typed text can be a password, so while
/// that is shown the button has the warning's colour. It keeps its place while
/// the keyboard cannot be read.
fn shown_keys(p: Paint, reading: &Reading, live: Option<u64>) -> (f32, El) {
    let typing = reading.shows == KeyDisplay::All;
    let (glyph, label, ink, fill): (&'static Icon, _, _, _) = match reading.shows {
        _ if !reading.can_change_shows && !typing => {
            (&KEYBOARD_OFF, "Shortcuts cannot be shown", p.muted(), None)
        }
        KeyDisplay::Off => (&KEYBOARD_OFF, "Show shortcuts", p.muted(), None),
        KeyDisplay::Shortcuts => (&KEYBOARD, "Hide shortcuts", p.strong(), Some(p.k.c.pressed)),
        KeyDisplay::All => (
            &KEYBOARD,
            "Stop showing typing",
            p.warning(),
            Some(p.warning().alpha(0.2)),
        ),
    };
    let look = Look {
        key: "shown-keys",
        glyph,
        label,
        ink,
        fill,
    };
    let press = |run: u64| match reading.shows {
        KeyDisplay::Off => Press::new(run, Stage::show_shortcuts_pressed),
        // Whoever types on meanwhile wants none of it in the movie.
        KeyDisplay::Shortcuts | KeyDisplay::All => Press {
            at_once: true,
            ..Press::new(run, Stage::hide_keys_pressed)
        },
    };
    let live = live.filter(|_| reading.can_change_shows);
    let (width, button) = icon_button(p, look, live.map(press));
    let there = if reading.can_change_shows || typing {
        1.0
    } else {
        UNAVAILABLE
    };
    (width, button.opacity(there))
}

fn tools_width(colors: bool) -> f32 {
    let tools = TOOLS.len() as f32 * (BUTTON + BUTTON_GAP) - BUTTON_GAP;
    let colors = if colors {
        GAP + COLORS.len() as f32 * SWATCH_W
    } else {
        0.0
    };
    PAD_END * 2.0 + tools + colors
}

/// The tools and, where there is room, the colours.
fn tools(p: Paint, reading: &Reading, colors: bool, live: Option<u64>) -> Strip {
    let ink = readable(p, reading.color);
    let press = |act: Act| live.map(|run| Press::new(run, act));
    let named = |label: &str, action: DrawingAction| {
        format!(
            "{label} ({})",
            reading.keys.key(action).to_ascii_uppercase()
        )
    };
    let mut strip = Strip::default().gap(PAD_END);
    for (index, (kind, label, glyph)) in TOOLS.into_iter().enumerate() {
        let act: Act = match kind {
            Tool::Pen => |stage, _| stage.set_tool(Tool::Pen),
            Tool::Pin => |stage, _| stage.set_tool(Tool::Pin),
            Tool::Arrow => |stage, _| stage.set_tool(Tool::Arrow),
            Tool::Rectangle => |stage, _| stage.set_tool(Tool::Rectangle),
        };
        let on = kind == reading.tool;
        let look = Look {
            key: label,
            glyph,
            label: &named(label, DrawingAction::Tool(kind)),
            ink: if on { ink } else { p.text() },
            fill: on.then(|| ink.alpha(0.2)),
        };
        if index > 0 {
            strip = strip.gap(BUTTON_GAP);
        }
        strip = strip.part(icon_button(p, look, press(act)));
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
        let label = named(label, DrawingAction::Color(color));
        let on = color == reading.color;
        strip = strip.add(SWATCH_W, swatch(p, color, &label, on, press(act)));
    }
    strip
}

fn swatch(p: Paint, color: InkColor, label: &str, on: bool, press: Option<Press>) -> El {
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
    let swatch = row()
        .key(label.to_owned())
        .size(SWATCH_W, BUTTON)
        .center()
        .role("button")
        .label(label.to_owned())
        .help(label.to_owned())
        .help_above()
        .child(mark);
    pressable(swatch, label, press)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::labels::TOOLBAR;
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
            shows: KeyDisplay::All,
            screen: Some(1_280.0),
            ..reading()
        };
        let wide = width(&Face::Recording, &full);
        assert!(wide < 300.0, "{wide} of 1280");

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

    /// The key labels keep clear of it by these numbers.
    #[test]
    fn it_reaches_no_further_than_it_says() {
        let mut full = reading();
        full.drawing = true;
        let mut toolbar = Toolbar::new(1);
        run(&mut toolbar, &Face::Recording, &full, 0.0, 2.0);
        let size = [1_280.0, 720.0];
        let covers = |x: f32| toolbar.covers(size, &full, [640.0 + x, 670.0]);
        assert!(covers(10.0 - TOOLBAR.reach[0]) && covers(TOOLBAR.reach[1] - 10.0));
        assert!(!covers(-TOOLBAR.reach[0]) && !covers(TOOLBAR.reach[1]));
        assert_eq!(EDGE_GAP + HEIGHT, TOOLBAR.top);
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
