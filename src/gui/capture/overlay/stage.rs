//! Everything the overlay shows during one recording, and what happens to it:
//! input from the service and the input slice, the overlay's own pointer and
//! keyboard while drawing, and time.

use std::time::Duration;

use rune::{
    Color, Cx, Drag, El, Key, KeyEvent, LineCap, Phase as Touch, PointerEvent, Shape, Tx, canvas,
    el,
};

use crate::capture::clock::CaptureClock;
use crate::capture::model::{Button, InkColor, Stroke, Tool};
use crate::capture::protocol::{KeyDisplay, Phase, State};

use super::super::super::controls::Paint;
use super::board::{Board, Change, seconds};
use super::capsule::{COLORS, Capsule, Face, Reading};
use super::clicks::Clicks;
use super::drawing::Drawing;
use super::geometry::Area;
use super::keys::{Fit, Keys};
use super::marks;
use super::spring::MAX_STEP;
use super::{Input, Link, Output, Setup};

const NS: f64 = 1e9;

/// Something the overlay asks of its host surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    TakeKeys,
    ReleaseKeys,
    Hide,
}

/// What stands behind the overlay in a headless scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backdrop {
    Dark,
    Light,
    Busy,
}

struct Session {
    area: Area,
    clock: CaptureClock,
    keys_shown: KeyDisplay,
    can_draw: bool,
    capsule: Capsule,
    phase: Phase,
    /// The service took the strokes; what is on screen no longer changes them.
    finished: bool,
    progress: Option<(String, Option<f32>)>,
    ending: Option<Face>,
}

/// What one step came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Step {
    /// The picture is not the one of the last step.
    pub(super) changed: bool,
    /// When to step again; `None` when nothing will change by itself.
    pub(super) wake: Option<Duration>,
}

#[derive(Default)]
pub struct Stage {
    pub(super) link: Option<Link>,
    session: Option<Session>,
    drawing: Drawing,
    pub(super) board: Board,
    clicks: Clicks,
    keys: Keys,
    /// Where the overlay's own pointer is while drawing.
    pen_at: Option<[f32; 2]>,
    /// A pin was already dropped by clicking during this hold of the key, so
    /// letting go drops no other.
    stamped: bool,
    /// The last [`Output::Drawing`] sent.
    told: (bool, bool),
    pub(super) out: Vec<Output>,
    pub(super) surface: Vec<Surface>,
    /// Dark or light; `None` follows the system appearance.
    pub(super) dark: Option<bool>,
    pub(super) backdrop: Option<Backdrop>,
    /// Seconds of `CLOCK_MONOTONIC` at the last step.
    pub(super) now: f64,
    /// Whether the last step left something moving, and when something at rest
    /// was to change.
    moved: bool,
    due: Option<f64>,
}

/// What drawing takes from the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyCommand {
    Stop,
    Undo,
    Clear,
    Tool(Tool),
    Color(InkColor),
}

/// `base` is what the key types with nothing held. The draw key is a modifier
/// and may be down, so only undo looks at modifiers.
fn key_command(event: &KeyEvent, base: Option<char>) -> Option<KeyCommand> {
    let typed = match &event.key {
        Key::Escape => return Some(KeyCommand::Stop),
        Key::Command(c) => Some(*c),
        Key::Text(text) => {
            let mut chars = text.chars();
            chars.next().filter(|_| chars.next().is_none())
        }
        _ => return None,
    };
    let command = |key: char| {
        Some(match key.to_ascii_lowercase() {
            'p' => KeyCommand::Tool(Tool::Pen),
            'a' => KeyCommand::Tool(Tool::Arrow),
            'r' => KeyCommand::Tool(Tool::Rectangle),
            'n' => KeyCommand::Tool(Tool::Pin),
            'c' => KeyCommand::Clear,
            'z' if event.mods.ctrl || event.mods.cmd => KeyCommand::Undo,
            digit @ '1'..='5' => {
                let index = usize::from(digit as u8 - b'1');
                KeyCommand::Color(COLORS[index].0)
            }
            _ => return None,
        })
    };
    typed.and_then(command).or_else(|| base.and_then(command))
}

impl Stage {
    pub(super) fn new(dark: Option<bool>) -> Self {
        Self {
            dark,
            ..Self::default()
        }
    }

    /// Starts a recording's overlay from nothing.
    pub(super) fn open(&mut self, setup: &Setup) {
        let area = Area::new(&setup.target, setup.output);
        let reading = Reading {
            can_draw: setup.can_draw,
            typing: setup.keys == KeyDisplay::All,
            ..Reading::default()
        };
        if self.told != (false, false) {
            self.surface.push(Surface::ReleaseKeys);
        }
        *self = Self {
            session: Some(Session {
                area,
                clock: setup.clock.clone(),
                keys_shown: setup.keys,
                can_draw: setup.can_draw,
                capsule: Capsule::new(&area, &reading),
                phase: Phase::Recording,
                finished: false,
                progress: None,
                ending: None,
            }),
            link: self.link.take(),
            dark: self.dark,
            backdrop: self.backdrop,
            out: std::mem::take(&mut self.out),
            surface: std::mem::take(&mut self.surface),
            now: self.now,
            ..Self::default()
        };
    }

    /// Applies one input and says whether the picture may have changed.
    pub(super) fn input(&mut self, input: Input, now_ns: u64) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        let now = seconds(now_ns);
        match input {
            Input::State(state) => self.state(&state, now_ns),
            Input::Pause { at_ns } => {
                session.clock.pause(at_ns);
                self.disarm(at_ns);
            }
            Input::Resume { at_ns } => session.clock.resume(at_ns),
            Input::Draw(on) => {
                if self.armed() {
                    self.drawing
                        .set_pen(on.unwrap_or(!self.drawing.pen_is_on()));
                    self.sync(now_ns);
                }
            }
            Input::DrawKey { pressed, at_ns } => {
                if self.armed() {
                    if pressed {
                        self.drawing.key_down(at_ns);
                    } else {
                        self.drawing.key_up(at_ns);
                    }
                    self.sync(at_ns);
                }
            }
            Input::DrawKeyCancelled { at_ns } => {
                self.drawing.key_cancelled(at_ns);
                self.sync(at_ns);
            }
            Input::Pointer(at) => {
                let at = session.area.local(at);
                return self.clicks.pointer(at);
            }
            Input::Button {
                button,
                pressed,
                at,
            } => return self.click(button, pressed, at, now_ns),
            Input::Key(label) => {
                if session.finished {
                    return false;
                }
                let fit = session.fit();
                self.keys.put(label, fit, now);
            }
            Input::Hide => {
                self.finish(now_ns);
                if let Some(session) = &mut self.session {
                    session.capsule.leave();
                }
            }
        }
        true
    }

    fn state(&mut self, state: &State, now_ns: u64) {
        let Some(session) = &mut self.session else {
            return;
        };
        if session.ending.is_some() {
            return;
        }
        session.phase = state.phase;
        session.progress = state
            .progress
            .as_ref()
            .map(|progress| (progress.step.clone(), progress.fraction));
        match state.phase {
            Phase::Recording => return,
            Phase::Paused => return self.disarm(now_ns),
            Phase::Done => {
                let result = state.result.as_ref();
                let warning = result.and_then(|result| result.warning.as_deref());
                let copied = result.is_some_and(|result| result.copied);
                let outcome = if copied { "Copied" } else { "Saved" };
                session.ending = Some(Face::Done {
                    message: match warning {
                        Some(warning) => format!("{outcome}. {warning}"),
                        None => outcome.to_owned(),
                    },
                    warned: warning.is_some(),
                });
            }
            Phase::Error => {
                let message = state.error.clone();
                session.ending = Some(Face::Failed {
                    message: message.unwrap_or_else(|| "The recording failed".to_owned()),
                });
            }
            Phase::Idle | Phase::Selecting => session.capsule.leave(),
            Phase::Processing => {}
        }
        self.finish(now_ns);
    }

    /// Ends drawing for good and gives back every stroke that still counts.
    pub(super) fn finish(&mut self, now_ns: u64) -> Vec<Stroke> {
        self.disarm(now_ns);
        if let Some(session) = &mut self.session
            && !session.finished
        {
            session.finished = true;
            if matches!(session.phase, Phase::Recording | Phase::Paused) {
                session.phase = Phase::Processing;
            }
            self.board.wipe();
            self.clicks.wipe();
            self.keys.wipe();
        }
        self.board.strokes()
    }

    /// Drawing and clicks belong to a running recording.
    fn armed(&self) -> bool {
        self.session.as_ref().is_some_and(|session| {
            session.can_draw
                && !session.finished
                && session.phase == Phase::Recording
                && !session.clock.is_paused()
        })
    }

    fn disarm(&mut self, now_ns: u64) {
        self.drawing.reset();
        self.sync(now_ns);
        self.clicks.release_all(seconds(now_ns));
    }

    fn click(&mut self, button: Button, pressed: bool, at: (f64, f64), now_ns: u64) -> bool {
        let now = seconds(now_ns);
        if !pressed {
            return self.clicks.release(button, now);
        }
        let Some(session) = &self.session else {
            return false;
        };
        let at = session.area.local(at);
        let running = session.phase == Phase::Recording && !session.finished;
        if !running || self.drawing.active(now_ns) || !session.area.contains(at) {
            return false;
        }
        let [x, y, width, height] = session.capsule.rect(&session.area);
        let on = [
            at[0] + session.area.origin[0],
            at[1] + session.area.origin[1],
        ];
        if (x..=x + width).contains(&on[0]) && (y..=y + height).contains(&on[1]) {
            return false;
        }
        self.clicks.press(button, at, now);
        true
    }

    // The overlay's own pointer and keyboard, while drawing.

    pub(super) fn pointer(&mut self, at: [f32; 2], now_ns: u64) {
        let Some(session) = &self.session else {
            return;
        };
        let at = session.area.clamp(at);
        self.pen_at = Some(at);
        if !self.drawing.inking(now_ns) {
            return;
        }
        let now = seconds(now_ns);
        if self.board.live().is_some() {
            self.board.drag(at, now);
        } else {
            let clicked = !self.drawing.held(now_ns);
            self.board.begin(at, now, clicked);
        }
    }

    pub(super) fn press(&mut self, at: [f32; 2], now_ns: u64) {
        self.drawing.button(true, now_ns);
        self.pointer(at, now_ns);
        if self.drawing.held(now_ns) && self.board.tool == Tool::Pin {
            self.stamped = false;
            self.lift(now_ns);
            self.stamped = true;
        }
    }

    pub(super) fn release(&mut self, at: [f32; 2], now_ns: u64) {
        self.pointer(at, now_ns);
        self.drawing.button(false, now_ns);
        self.sync(now_ns);
    }

    pub(super) fn hover(&mut self, over: bool) {
        if let Some(session) = &mut self.session {
            session.capsule.hovered = over;
        }
    }

    pub(super) fn pen_pressed(&mut self) {
        if self.armed() {
            self.drawing.set_pen(!self.drawing.pen_is_on());
        }
    }

    pub(super) fn pause_pressed(&mut self) {
        let paused = self
            .session
            .as_ref()
            .is_some_and(|session| session.phase == Phase::Paused);
        self.out.push(if paused {
            Output::Resume
        } else {
            Output::Pause
        });
    }

    pub(super) fn stop_pressed(&mut self) {
        self.out.push(Output::Stop);
    }

    /// Ends the stroke under way where it is, so the next one gets the new
    /// tool.
    pub(super) fn set_tool(&mut self, tool: Tool) {
        if tool != self.board.tool {
            self.stamped = false;
            if self.board.live().is_some_and(|live| live.tool == Tool::Pin) {
                self.board.abandon(self.now);
            } else {
                self.lift((self.now * NS) as u64);
            }
            self.board.tool = tool;
        }
    }

    pub(super) fn set_color(&mut self, color: InkColor) {
        if color == self.board.color {
            return;
        }
        // Ink already laid keeps its colour, and the line goes on in the new
        // one. A shape is not down yet, so it changes as a whole.
        if self.board.live().is_some_and(|live| live.tool == Tool::Pen) {
            self.lift((self.now * NS) as u64);
        }
        self.board.recolor(color);
    }

    pub(super) fn key(&mut self, event: &KeyEvent, base: Option<char>, now_ns: u64) -> bool {
        if !self.drawing.active(now_ns) {
            return false;
        }
        self.now = self.now.max(seconds(now_ns));
        match key_command(event, base) {
            Some(KeyCommand::Stop) => {
                self.drawing.reset();
                self.sync(now_ns);
            }
            Some(KeyCommand::Undo) => {
                let change = self.board.undo(self.now);
                self.tell(change);
            }
            Some(KeyCommand::Clear) => {
                let change = self.board.clear(self.now);
                self.tell(change);
            }
            Some(KeyCommand::Tool(tool)) => self.set_tool(tool),
            Some(KeyCommand::Color(color)) => self.set_color(color),
            None => {}
        }
        true
    }

    fn tell(&mut self, change: Option<Change>) {
        self.out.extend(change.map(|change| match change {
            Change::Added(id, stroke) => Output::Stroke { id, stroke },
            Change::Removed(ids) => Output::Removed(ids),
        }));
    }

    fn lift(&mut self, now_ns: u64) {
        let Some(session) = &self.session else {
            return;
        };
        let now = seconds(now_ns);
        let spare = |live: &super::board::Drawn| live.tool == Tool::Pin && self.stamped;
        if self.board.live().is_some_and(spare) {
            self.board.abandon(now);
            return;
        }
        let change = self.board.lift(now, &session.area, &session.clock);
        self.tell(change);
    }

    /// Brings the board, the surface and the listeners in line with whether
    /// the overlay draws.
    fn sync(&mut self, now_ns: u64) {
        if self.board.live().is_some() && !self.drawing.inking(now_ns) {
            self.lift(now_ns);
        }
        let telling = (self.drawing.active(now_ns), self.drawing.pen_is_on());
        if telling == self.told {
            return;
        }
        if telling.0 != self.told.0 {
            self.pen_at = None;
            self.stamped = false;
            if telling.0 {
                self.clicks.release_all(seconds(now_ns));
                self.surface.push(Surface::TakeKeys);
            } else {
                self.surface.push(Surface::ReleaseKeys);
            }
        }
        self.told = telling;
        self.out.push(Output::Drawing {
            active: telling.0,
            pen: telling.1,
        });
    }

    pub(super) fn step(&mut self, now_ns: u64) -> Step {
        let now = seconds(now_ns);
        let (moving, next) = self.advance(now_ns);
        let due = self.due.is_some_and(|due| now >= due);
        let changed = moving || self.moved || due;
        self.moved = moving;
        self.due = next;
        let wake = if moving {
            Some(Duration::ZERO)
        } else {
            next.map(|next| Duration::from_secs_f64((next - now).max(0.0)))
        };
        Step { changed, wake }
    }

    /// Moves everything on to `now_ns`. Returns whether something still moves
    /// and when something at rest will change.
    fn advance(&mut self, now_ns: u64) -> (bool, Option<f64>) {
        let now = seconds(now_ns);
        let dt = ((now - self.now) as f32).clamp(0.0, MAX_STEP);
        self.now = now;
        self.sync(now_ns);
        let reading = self.reading(now_ns);
        let Some(session) = &mut self.session else {
            return (false, None);
        };
        self.board.advance(now);
        self.clicks.advance(now);
        let mut moving = self.board.moving(now) | self.clicks.moving(now);
        moving |= self.keys.step(now, dt);
        let face = session.face();
        moving |= session.capsule.step(face, &reading, now, dt);
        if session.capsule.gone() {
            self.session = None;
            self.surface.push(Surface::Hide);
            return (false, None);
        }
        let second = (session.capsule.tells_time() && !reading.paused)
            .then(|| now + (1_000 - reading.elapsed_ms % 1_000) as f64 / 1e3 + 1e-3);
        let next = [
            self.board.deadline(),
            self.keys.deadline(),
            session.capsule.deadline(),
            self.drawing.deadline(now_ns).map(seconds),
            second,
        ];
        (moving, next.into_iter().flatten().reduce(f64::min))
    }

    fn reading(&self, now_ns: u64) -> Reading {
        let Some(session) = &self.session else {
            return Reading::default();
        };
        let (step, fraction) = session.progress.clone().unwrap_or_default();
        Reading {
            elapsed_ms: session.clock.elapsed_ms(now_ns),
            paused: session.phase == Phase::Paused || session.clock.is_paused(),
            drawing: self.drawing.active(now_ns),
            pen: self.drawing.pen_is_on(),
            can_draw: session.can_draw,
            tool: self.board.tool,
            color: self.board.color,
            typing: session.keys_shown == KeyDisplay::All,
            step: if step.is_empty() {
                "Processing".to_owned()
            } else {
                step
            },
            fraction,
        }
    }

    /// Global coordinates of a local point, for scenes.
    pub(super) fn to_global(&self, at: [f32; 2]) -> (f64, f64) {
        self.session
            .as_ref()
            .map_or((0.0, 0.0), |session| session.area.to_global(at))
    }

    #[cfg(test)]
    pub(super) fn capsule_rect(&self) -> Option<[f32; 4]> {
        let session = self.session.as_ref()?;
        Some(session.capsule.rect(&session.area))
    }
}

impl Session {
    fn fit(&self) -> Fit {
        Fit {
            area: self.area.size,
            scale: self.area.type_scale(),
        }
    }

    fn face(&self) -> Face {
        if let Some(ending) = &self.ending {
            return ending.clone();
        }
        if self.finished {
            return Face::Processing;
        }
        self.capsule.recording_face()
    }
}

// ─── View ────────────────────────────────────────────────────────────────────

fn now_ns() -> u64 {
    crate::capture::clock::monotonic_ns()
}

pub(super) fn view(stage: &Stage, cx: &mut Cx<Stage>) -> El {
    let root = el().key("capture").w_full().h_full().instant_changes();
    let dark = stage.dark.unwrap_or_else(|| cx.system_dark());
    let p = Paint::new(dark, cx.env().scale);
    let Some(session) = &stage.session else {
        return root;
    };
    let area = &session.area;
    let at = (stage.now * NS) as u64;
    let reading = stage.reading(at);
    let held = stage.drawing.held(at);
    let live = !session.finished && !held;
    root.children(stage.backdrop.map(|backdrop| backdrop_view(backdrop, area)))
        .children((!session.finished).then(|| border(p, area, &reading)))
        .child(recorded(stage, session, p, &reading))
        .children(session.capsule.view(p, area, &reading, stage.now, live))
}

/// Everything over the recorded area, in its own points.
fn recorded(stage: &Stage, session: &Session, p: Paint, reading: &Reading) -> El {
    let area = &session.area;
    let now = stage.now;
    let scale = 1.0 / p.hair;
    let mut surface = el()
        .key("recorded")
        .pin(Some(area.origin[0]), Some(area.origin[1]), None, None)
        .size(area.size[0], area.size[1]);
    if reading.drawing {
        surface = surface
            .hit()
            .cursor(marks::cursor(stage.board.color))
            .on_pointer_move_local(|stage: &mut Stage, at: PointerEvent, tx: &mut Tx| {
                if !at.pressing {
                    stage.pointer([at.x, at.y], now_ns());
                }
                tx.instant();
            })
            .on_drag(|stage: &mut Stage, drag: &mut Drag, tx: &mut Tx| {
                let at = [drag.x, drag.y];
                match drag.phase {
                    Touch::Down => stage.press(at, now_ns()),
                    Touch::Move => stage.pointer(at, now_ns()),
                    Touch::Up => stage.release(at, now_ns()),
                }
                tx.instant();
            });
    }
    let strokes = stage
        .board
        .visible(now)
        .filter_map(|(drawn, opacity)| marks::view(p, drawn, opacity, now, scale));
    // The next pin waits at the pointer until it is dropped.
    let waiting = (reading.pen && reading.tool == Tool::Pin && stage.board.live().is_none())
        .then_some(stage.pen_at)
        .flatten()
        .map(|at| {
            marks::pin(p, at, stage.board.next_pin(), reading.color, None)
                .key("waiting")
                .opacity(marks::PIN_WAITING)
                .a11y_hidden()
        });
    let lift = lift(session);
    surface
        .children(strokes)
        .children(waiting)
        .children(stage.clicks.view(now))
        .children(stage.keys.view(p, session.fit(), lift))
}

/// How far the key labels move up so an open capsule does not cover them.
fn lift(session: &Session) -> f32 {
    let area = &session.area;
    if !session.capsule.dock.recorded() {
        return 0.0;
    }
    let [x, _, _, height] = session.capsule.rect(area);
    let widest = session.fit().widest();
    let edge = area.origin[0] + (area.size[0] + widest) / 2.0;
    if x < edge { height } else { 0.0 }
}

fn border(p: Paint, area: &Area, reading: &Reading) -> El {
    let sides = area.border();
    let layer = el()
        .key("border")
        .pin(Some(0.0), Some(0.0), None, None)
        .size(area.screen[0], area.screen[1])
        .a11y_hidden();
    if reading.paused {
        return layer.children(
            sides
                .iter()
                .enumerate()
                .map(|(index, side)| dashes(*side, p.muted()).key(format!("side{index}"))),
        );
    }
    let color = if reading.drawing {
        p.warning()
    } else {
        p.danger()
    };
    layer.children(sides.iter().enumerate().map(|(index, &[x, y, w, h])| {
        el().key(format!("side{index}"))
            .pin(Some(x), Some(y), None, None)
            .size(w, h)
            .fill(color)
    }))
}

fn dashes([x, y, w, h]: [f32; 4], color: Color) -> El {
    const DASH: f32 = 8.0;
    const REST: f32 = 6.0;
    let across = w > h;
    let (length, thick) = if across { (w, h) } else { (h, w) };
    let mut shape = Shape::new();
    let mut from = 0.0;
    while from < length {
        let to = (from + DASH).min(length);
        let point = |along: f32| {
            if across {
                [along, thick / 2.0]
            } else {
                [thick / 2.0, along]
            }
        };
        shape = shape.segment(point(from), point(to), thick, LineCap::Butt, color);
        from += DASH + REST;
    }
    canvas(shape).pin(Some(x), Some(y), None, None).size(w, h)
}

/// Stands in for a desktop with something in the recorded area.
fn backdrop_view(backdrop: Backdrop, area: &Area) -> El {
    let grey = |v: f32| Color {
        r: v,
        g: v,
        b: v,
        a: 1.0,
    };
    let (desk, page, line) = match backdrop {
        Backdrop::Dark => (0.03, 0.09, 0.2),
        Backdrop::Light => (0.8, 0.98, 0.86),
        Backdrop::Busy => (0.4, 0.5, 0.7),
    };
    let mut shape = Shape::new();
    let rows = (area.size[1] / 28.0) as usize;
    for k in 1..rows {
        let share = 0.35 + 0.5 * ((k * 37 % 17) as f32 / 17.0);
        let color = match backdrop {
            Backdrop::Busy => marks::ink_color(COLORS[k % COLORS.len()].0),
            _ => grey(line),
        };
        let rect = [24.0, k as f32 * 28.0, area.size[0] * share, 10.0];
        shape = shape.rect(rect, color);
    }
    el().key("backdrop")
        .pin(Some(0.0), Some(0.0), None, None)
        .size(area.screen[0], area.screen[1])
        .fill(grey(desk))
        .child(
            canvas(shape)
                .pin(Some(area.origin[0]), Some(area.origin[1]), None, None)
                .size(area.size[0], area.size[1])
                .fill(grey(page)),
        )
}

pub(super) fn on_key(stage: &mut Stage, event: &KeyEvent, tx: &mut Tx) -> bool {
    tx.instant();
    let base = tx.key_base();
    stage.key(event, base, now_ns())
}
