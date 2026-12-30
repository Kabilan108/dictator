//! Everything the overlay shows during one recording, and what happens to it:
//! input from the service and the input slice, the overlay's own pointer and
//! keyboard while drawing, and time.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rune::{
    Color, Cx, Drag, El, Key, KeyEvent, LineCap, Phase as Touch, PhysicalKeyCode, PointerEvent,
    Shape, Tx, canvas, el,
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
use super::opening::{Opened, Opening};
use super::spring::MAX_STEP;
use super::{Input, Link, Output, Setup};

const NS: f64 = 1e9;
/// How many polls input that already arrived may take to come through: Rune
/// hands it out in the frame after an update, between that frame's polls.
const SETTLE_POLLS: u8 = 3;

/// Who waits for the strokes of a finished recording.
pub(super) type Reply = std::sync::mpsc::Sender<Vec<Stroke>>;

/// Something the overlay asks of its host surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    TakeKeys,
    ReleaseKeys,
    Show,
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
    setup: Setup,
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

/// One recording's strokes in the data, where any thread can read them: a UI
/// that hangs cannot be asked for them.
pub(super) type Ledger = Arc<Mutex<Vec<(u64, Stroke)>>>;

/// A recording that is over, once the last input has come through.
#[derive(Default)]
struct Finishing {
    polls: u8,
    replies: Vec<Reply>,
}

#[derive(Default)]
pub struct Stage {
    pub(super) link: Option<Link>,
    opening: Opening,
    /// The recording whose overlay never opened. How it ended can still be
    /// shown, on a surface of its own.
    unseen: Option<Setup>,
    pub(super) ledger: Ledger,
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
    /// The overlay's own button is down, so its pointer cannot leave.
    button_down: bool,
    /// The overlay got the keyboard since it began to draw.
    focused: bool,
    finishing: Option<Finishing>,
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

/// The draw key is a modifier and may be down, so only undo looks at modifiers.
/// With AltGr as the draw key, or digits in the shifted row, a key types
/// something that is neither a letter nor a digit, and `physical` says which
/// one it is.
fn key_command(event: &KeyEvent, physical: Option<PhysicalKeyCode>) -> Option<KeyCommand> {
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
    let plain = typed.is_some_and(|key| key.is_ascii_alphanumeric());
    typed.and_then(command).or_else(|| {
        physical
            .filter(|_| !plain)
            .and_then(us_key)
            .and_then(command)
    })
}

/// What a drawing key types on a US layout.
fn us_key(key: PhysicalKeyCode) -> Option<char> {
    Some(match key {
        PhysicalKeyCode::KeyP => 'p',
        PhysicalKeyCode::KeyA => 'a',
        PhysicalKeyCode::KeyR => 'r',
        PhysicalKeyCode::KeyN => 'n',
        PhysicalKeyCode::KeyC => 'c',
        PhysicalKeyCode::KeyZ => 'z',
        PhysicalKeyCode::Digit1 => '1',
        PhysicalKeyCode::Digit2 => '2',
        PhysicalKeyCode::Digit3 => '3',
        PhysicalKeyCode::Digit4 => '4',
        PhysicalKeyCode::Digit5 => '5',
        _ => return None,
    })
}

impl Stage {
    pub(super) fn new(dark: Option<bool>) -> Self {
        Self {
            dark,
            ..Self::default()
        }
    }

    /// Starts a recording's overlay from nothing. Returns the number that
    /// [`Self::presented`] and [`Self::unopened`] know this show by.
    /// Its strokes go to `ledger`, which is this recording's alone.
    pub(super) fn open(&mut self, setup: &Setup, opened: Opened, ledger: Ledger) -> u64 {
        // The end of the last recording is not news of this one, so it comes
        // before anyone listens for this one.
        if self.finishing.is_some() {
            self.finish((self.now * NS) as u64);
        }
        let show = self.opening.begin(opened);
        if self.told != (false, false) {
            self.surface.push(Surface::ReleaseKeys);
            self.out.push(Output::Drawing {
                active: false,
                pen: false,
            });
        }
        // What an earlier show still asked of the surface is not for this one.
        self.surface
            .retain(|request| !matches!(request, Surface::Show | Surface::Hide));
        *self = Self {
            session: Some(Session::new(setup)),
            ledger,
            link: self.link.take(),
            opening: std::mem::take(&mut self.opening),
            dark: self.dark,
            backdrop: self.backdrop,
            out: std::mem::take(&mut self.out),
            surface: std::mem::take(&mut self.surface),
            now: self.now,
            ..Self::default()
        };
        show
    }

    pub(super) fn waits_for(&self, show: u64) -> bool {
        self.opening.waits_for(show)
    }

    /// The surface has shown this show's first frame.
    pub(super) fn presented(&mut self, show: u64) {
        if self.opening.waits_for(show) {
            self.opening.end(Ok(()));
        }
    }

    /// This show will not come to anything, so nothing of it stays to appear
    /// later. Says whether it was still waited for.
    pub(super) fn unopened(&mut self, show: u64, why: String, now_ns: u64) -> bool {
        if !self.opening.waits_for(show) {
            return false;
        }
        self.disarm(now_ns);
        self.end_opening(why);
        self.finish(now_ns);
        true
    }

    /// If the overlay is not up yet, it will not come up any more.
    fn end_opening(&mut self, why: String) {
        if !self.opening.pending() {
            return;
        }
        self.unseen = self.session.take().map(|session| session.setup);
        self.wipe();
        self.surface.push(Surface::Hide);
        self.opening.end(Err(why));
    }

    /// Takes everything off the recorded area. The strokes stay in the data.
    fn wipe(&mut self) {
        self.board.wipe();
        self.clicks.wipe();
        self.keys = Keys::default();
    }

    /// Nothing more of a recording whose overlay never opened is to be shown.
    pub(super) fn forget(&mut self) {
        self.unseen = None;
    }

    /// Leaves nothing to draw.
    pub(super) fn clear(&mut self, now_ns: u64) {
        self.finish(now_ns);
        self.forget();
        self.session = None;
        self.surface.retain(|request| *request != Surface::Show);
        self.surface.push(Surface::Hide);
    }

    /// Shows how a recording ended whose overlay never opened. Nobody waits to
    /// hear whether this comes up.
    fn show_ending(&mut self, state: &State, now_ns: u64) {
        match state.phase {
            Phase::Processing | Phase::Done | Phase::Error => {
                let Some(setup) = self.unseen.take() else {
                    return;
                };
                let mut session = Session::new(&setup);
                session.finished = true;
                self.session = Some(session);
                self.surface.push(Surface::Show);
                self.state(state, now_ns);
            }
            Phase::Idle | Phase::Selecting => self.forget(),
            Phase::Recording | Phase::Paused => {}
        }
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Vec<(u64, Stroke)>> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies one input and says whether the picture may have changed.
    pub(super) fn input(&mut self, input: Input, now_ns: u64) -> bool {
        let now = seconds(now_ns);
        if let Input::State(state) = &input {
            self.state(state, now_ns);
            return true;
        }
        let Some(session) = &mut self.session else {
            if matches!(input, Input::Hide) {
                self.forget();
            }
            return false;
        };
        match input {
            Input::State(_) => {}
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
                self.forget();
                if let Some(session) = &mut self.session {
                    session.capsule.leave();
                }
            }
        }
        true
    }

    fn state(&mut self, state: &State, now_ns: u64) {
        if self.opening.pending() && !matches!(state.phase, Phase::Recording | Phase::Paused) {
            self.finish(now_ns);
        }
        let Some(session) = &mut self.session else {
            return self.show_ending(state, now_ns);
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
            Phase::Idle | Phase::Selecting => {
                session.capsule.leave();
                self.finish(now_ns);
                return;
            }
            Phase::Processing => {}
        }
        if !session.finished {
            self.finishing.get_or_insert_default();
        }
    }

    /// Ends drawing for good and gives back every stroke that still counts. An
    /// overlay that is not up yet does not come up.
    pub(super) fn finish(&mut self, now_ns: u64) -> Vec<Stroke> {
        self.disarm(now_ns);
        if let Some(session) = &mut self.session
            && !session.finished
        {
            session.finished = true;
            if matches!(session.phase, Phase::Recording | Phase::Paused) {
                session.phase = Phase::Processing;
            }
            self.wipe();
        }
        let strokes = self.board.strokes();
        for reply in self.finishing.take().unwrap_or_default().replies {
            // The caller may have stopped waiting.
            let _ = reply.send(strokes.clone());
        }
        self.end_opening("The recording ended before its overlay opened".to_owned());
        strokes
    }

    /// Finishes once input that already arrived has been handled: an update
    /// can overtake the pointer's last moves and the button's release.
    pub(super) fn finish_settled(&mut self, reply: Reply, now_ns: u64) {
        self.finishing.get_or_insert_default().replies.push(reply);
        // An overlay that is not up yet has had no input either.
        if self.opening.pending() || self.session.as_ref().is_none_or(|session| session.finished) {
            self.finish(now_ns);
        }
    }

    /// The pointer and the keyboard go together: without the keyboard there is
    /// no Escape. The compositor takes it for a lock screen, and Rune gives it
    /// back when the event loop stalls.
    pub(super) fn focus(&mut self, focused: bool, now_ns: u64) {
        if !focused && self.focused && self.drawing.active(now_ns) {
            self.stop_drawing(now_ns);
        }
        self.focused = focused;
    }

    /// Escape, by whichever way Rune reports it.
    pub(super) fn stop_drawing(&mut self, now_ns: u64) {
        self.button_down = false;
        self.drawing.reset();
        self.sync(now_ns);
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
        let running = session.phase == Phase::Recording && !session.paused() && !session.finished;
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
        self.lay(at, now_ns, false);
    }

    /// Takes the pen to `at`. Only a press may leave a dot: a stroke that
    /// starts under way has to go somewhere.
    fn lay(&mut self, at: [f32; 2], now_ns: u64, pressed: bool) {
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
            self.board.begin(at, now, pressed);
        }
    }

    pub(super) fn press(&mut self, at: [f32; 2], now_ns: u64) {
        self.button_down = true;
        self.drawing.button(true, now_ns);
        self.lay(at, now_ns, true);
        if self.drawing.held(now_ns) && self.board.tool == Tool::Pin {
            self.stamped = false;
            self.lift(now_ns);
            self.stamped = true;
        }
    }

    pub(super) fn release(&mut self, at: [f32; 2], now_ns: u64) {
        self.button_down = false;
        if self.board.live().is_some() {
            self.pointer(at, now_ns);
        }
        self.drawing.button(false, now_ns);
        self.sync(now_ns);
    }

    /// The pointer left the recorded area. Ink from a held key ends there and
    /// starts afresh where the pointer comes back; a pin was not dropped yet.
    /// With the button down the pointer stays the overlay's until it is up.
    pub(super) fn left(&mut self, now_ns: u64) {
        if self.button_down {
            return;
        }
        self.pen_at = None;
        if self.board.live().is_some_and(|live| live.tool == Tool::Pin) {
            self.board.abandon(seconds(now_ns));
        } else {
            self.lift(now_ns);
        }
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
        let paused = self.session.as_ref().is_some_and(Session::paused);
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

    pub(super) fn key(
        &mut self,
        event: &KeyEvent,
        physical: Option<PhysicalKeyCode>,
        now_ns: u64,
    ) -> bool {
        if !self.drawing.active(now_ns) {
            return false;
        }
        self.now = self.now.max(seconds(now_ns));
        match key_command(event, physical) {
            Some(KeyCommand::Stop) => self.stop_drawing(now_ns),
            Some(KeyCommand::Undo) => {
                let change = self.board.undo(self.now);
                self.tell(change);
                self.spend_button(now_ns);
            }
            Some(KeyCommand::Clear) => {
                let change = self.board.clear(self.now);
                self.tell(change);
                self.spend_button(now_ns);
            }
            Some(KeyCommand::Tool(tool)) => self.set_tool(tool),
            Some(KeyCommand::Color(color)) => self.set_color(color),
            None => {}
        }
        true
    }

    /// A stroke taken back under a held button is over: the hand's last
    /// movements before it lets go are not a new one.
    fn spend_button(&mut self, now_ns: u64) {
        if self.board.live().is_none() && !self.drawing.held(now_ns) {
            self.drawing.button(false, now_ns);
        }
    }

    fn tell(&mut self, change: Option<Change>) {
        match &change {
            Some(Change::Added(id, stroke)) => self.ledger().push((*id, stroke.clone())),
            Some(Change::Removed(ids)) => self.ledger().retain(|(id, _)| !ids.contains(id)),
            None => {}
        }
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
            self.button_down = false;
            self.focused = false;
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
        if let Some(finishing) = &mut self.finishing {
            finishing.polls += 1;
            if finishing.polls >= SETTLE_POLLS {
                self.finish(now_ns);
            }
        }
        let (moving, next) = self.advance(now_ns);
        let due = self.due.is_some_and(|due| now >= due);
        let changed = moving || self.moved || due;
        self.moved = moving;
        self.due = next;
        let wake = if moving || self.finishing.is_some() {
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
            paused: session.paused(),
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

    /// Where the next pin waits to be dropped with the pen on. It keeps clear of
    /// the pins on screen, so it never blurs the number just dropped.
    fn waiting_pin(&self, reading: &Reading) -> Option<[f32; 2]> {
        let at = self.pen_at?;
        let area = self.session.as_ref()?.area.size;
        let centre = marks::pin_centre(at, area);
        let wanted = reading.pen && reading.tool == Tool::Pin && self.board.live().is_none();
        let clear = self
            .board
            .visible(self.now)
            .filter(|(drawn, _)| drawn.tool == Tool::Pin)
            .map(|(pin, _)| marks::pin_centre(pin.to, area))
            .all(|pin| (pin[0] - centre[0]).hypot(pin[1] - centre[1]) > marks::PIN);
        (wanted && clear).then_some(at)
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
    fn new(setup: &Setup) -> Self {
        let area = Area::new(&setup.target, setup.output);
        let reading = Reading {
            can_draw: setup.can_draw,
            typing: setup.keys == KeyDisplay::All,
            ..Reading::default()
        };
        Self {
            setup: setup.clone(),
            area,
            clock: setup.clock.clone(),
            keys_shown: setup.keys,
            can_draw: setup.can_draw,
            capsule: Capsule::new(&area, &reading),
            // The session may have locked while the recording started.
            phase: if setup.clock.is_paused() {
                Phase::Paused
            } else {
                Phase::Recording
            },
            finished: false,
            progress: None,
            ending: None,
        }
    }

    fn paused(&self) -> bool {
        self.phase == Phase::Paused || self.clock.is_paused()
    }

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
        // Never beside an ending: what was typed or drawn belongs to the
        // recording, and to nothing after it.
        .children((!session.finished).then(|| recorded(stage, session, p, &reading)))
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
                    // Rune takes an Escape during a drag for itself, and this
                    // is all that is heard of it.
                    Touch::Up if drag.escaped() => stage.stop_drawing(now_ns()),
                    Touch::Up => stage.release(at, now_ns()),
                }
                tx.instant();
            })
            .on_hover_change(|stage: &mut Stage, over: bool, tx: &mut Tx| {
                if !over {
                    stage.left(now_ns());
                }
                tx.instant();
            });
    }
    let strokes = stage
        .board
        .visible(now)
        .filter_map(|(drawn, opacity)| marks::view(p, drawn, opacity, now, scale, area.size));
    let waiting = stage.waiting_pin(reading).map(|at| {
        let centre = marks::pin_centre(at, area.size);
        marks::pin(
            p,
            centre,
            stage.board.next_pin(),
            reading.color,
            None,
            area.size,
        )
        .key("waiting")
        .opacity(marks::PIN_WAITING)
        .a11y_hidden()
    });
    let marks: Vec<El> = strokes.chain(waiting).collect();
    // What crosses the edge would be drawn over the desktop and cut off in the
    // movie, so it ends at the edge on both.
    let marks = (!marks.is_empty()).then(|| {
        el().key("marks")
            .pin(Some(0.0), Some(0.0), None, None)
            .size(area.size[0], area.size[1])
            .clip_corners([0.0; 4])
            .children(marks)
    });
    let lift = lift(session);
    surface
        .children(marks)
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
        Backdrop::Dark => (0.004, 0.012, 0.035),
        Backdrop::Light => (0.8, 0.98, 0.86),
        Backdrop::Busy => (0.15, 0.25, 0.7),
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
    stage.key(event, tx.physical_key(), now_ns())
}

#[cfg(test)]
mod tests {
    use rune::{Env, Mods, PhysicalInput, Runtime};

    use super::super::CaptureOverlay;
    use super::super::drawing::DRAW_HOLD_NS;
    use super::super::keys::KeyLabel;
    use super::*;
    use crate::capture::drawing_keys::DrawingKeys;
    use crate::capture::model::{Rect, Target};
    use crate::capture::protocol::CaptureResult;

    const MS: u64 = 1_000_000;
    const START: u64 = 50_000 * MS;
    const REGION: [f64; 4] = [200.0, 100.0, 800.0, 400.0];
    const WHOLE: [f64; 4] = [0.0, 0.0, 1280.0, 720.0];

    /// A recording of `frame` on a monitor away from the origin at 150 %.
    fn recording(frame: [f64; 4]) -> Stage {
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup(frame), unheard(), Ledger::default());
        stage.presented(show);
        rest(&mut stage, 0, 1_000);
        stage
    }

    fn unheard() -> Opened {
        Opened::new(|_| {})
    }

    fn setup([x, y, width, height]: [f64; 4]) -> Setup {
        Setup {
            target: Target {
                frame: Rect {
                    x: 2560.0 + x,
                    y: 180.0 + y,
                    width,
                    height,
                },
                scale: 1.5,
                ..Target::default()
            },
            output: Rect {
                x: 2560.0,
                y: 180.0,
                width: 1280.0,
                height: 720.0,
            },
            clock: CaptureClock::new(START),
            keys: KeyDisplay::Shortcuts,
            can_draw: true,
            drawing_keys: DrawingKeys::default(),
        }
    }

    /// Steps from `from` to `to`, milliseconds into the recording.
    fn rest(stage: &mut Stage, from: u64, to: u64) -> Step {
        let mut step = stage.step(START + from * MS);
        for ms in (from..=to).step_by(8) {
            step = stage.step(START + ms * MS);
        }
        step
    }

    fn key(stage: &mut Stage, pressed: bool, ms: u64) {
        let at_ns = START + ms * MS;
        stage.input(Input::DrawKey { pressed, at_ns }, at_ns);
    }

    fn state(stage: &mut Stage, phase: Phase, ms: u64) {
        let state = State {
            phase,
            ..State::default()
        };
        stage.input(Input::State(Box::new(state)), START + ms * MS);
    }

    fn button(stage: &mut Stage, pressed: bool, at: (f64, f64), ms: u64) -> bool {
        let input = Input::Button {
            button: Button::Left,
            pressed,
            at,
        };
        stage.input(input, START + ms * MS)
    }

    fn strokes(stage: &mut Stage) -> Vec<Stroke> {
        let out = std::mem::take(&mut stage.out);
        out.into_iter()
            .filter_map(|output| match output {
                Output::Stroke { stroke, .. } => Some(stroke),
                _ => None,
            })
            .collect()
    }

    /// Moves the overlay's pointer from `a` to `b` over `ms`..`ms + 200`.
    fn glide(stage: &mut Stage, a: [f32; 2], b: [f32; 2], ms: u64) {
        for k in 0..=25 {
            let u = k as f32 / 25.0;
            let at = [a[0] + (b[0] - a[0]) * u, a[1] + (b[1] - a[1]) * u];
            stage.pointer(at, START + (ms + k * 8) * MS);
        }
    }

    fn typed(text: &str, ctrl: bool) -> KeyEvent {
        KeyEvent {
            key: Key::Text(text.to_owned()),
            mods: Mods {
                ctrl,
                cmd: ctrl,
                ..Mods::NONE
            },
        }
    }

    /// Where the overlay takes the pointer, as Rune tells the compositor.
    fn regions(stage: Stage) -> Vec<[f32; 4]> {
        let env = Env::new(true, 1.5);
        let mut runtime = Runtime::new(stage, view, (1280.0, 720.0), env);
        runtime.frame(0.0);
        runtime.hit_regions().to_vec()
    }

    fn takes(regions: &[[f32; 4]], [x, y]: [f32; 2]) -> bool {
        regions
            .iter()
            .any(|&[l, t, w, h]| x >= l && x < l + w && y >= t && y < t + h)
    }

    const MIDDLE: [f32; 2] = [600.0, 300.0];
    const OUTSIDE: [f32; 2] = [100.0, 300.0];

    fn capsule_middle(stage: &Stage) -> [f32; 2] {
        let [x, y, w, h] = stage.capsule_rect().unwrap();
        [x + w / 2.0, y + h / 2.0]
    }

    #[test]
    fn only_the_capsule_takes_the_pointer_until_the_overlay_draws() {
        let stage = recording(REGION);
        let capsule = capsule_middle(&stage);
        let regions = regions(stage);
        assert!(takes(&regions, capsule));
        assert!(!takes(&regions, MIDDLE) && !takes(&regions, OUTSIDE));
    }

    /// Presses the capsule where `at` is, through Rune, and says what came out.
    fn pressed(stage: Stage, at: [f32; 2]) -> Vec<Output> {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(stage, view, (1280.0, 720.0), env);
        runtime.frame(0.0);
        runtime.pointer_move(at[0], at[1]);
        runtime.frame(0.1);
        runtime.pointer_down(at[0], at[1]);
        runtime.frame(0.2);
        runtime.pointer_up(at[0], at[1]);
        runtime.frame(0.3);
        std::mem::take(&mut runtime.state.out)
    }

    #[test]
    fn clicking_the_dot_as_it_opens_never_stops_the_recording() {
        let mut stage = recording(WHOLE);
        let dot = capsule_middle(&stage);
        stage.hover(true);
        rest(&mut stage, 1_000, 2_000);
        let [left, top, _, height] = stage.capsule_rect().unwrap();
        assert!(pressed(stage, dot).is_empty());

        let mut stage = recording(WHOLE);
        stage.hover(true);
        rest(&mut stage, 1_000, 2_000);
        let far = [left + height / 2.0, top + height / 2.0];
        assert_eq!(pressed(stage, far), [Output::Stop]);
    }

    #[test]
    fn the_pen_takes_the_recorded_area_and_leaves_the_rest() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        rest(&mut stage, 1_000, 2_000);
        let capsule = capsule_middle(&stage);
        let regions = regions(stage);
        assert!(takes(&regions, MIDDLE) && takes(&regions, capsule));
        assert!(takes(&regions, [201.0, 101.0]) && takes(&regions, [999.0, 499.0]));
        assert!(!takes(&regions, OUTSIDE));
    }

    #[test]
    fn paused_and_finished_overlays_leave_the_recorded_area_alone() {
        for phase in [Phase::Paused, Phase::Processing] {
            let mut stage = recording(REGION);
            stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
            rest(&mut stage, 1_000, 1_500);
            state(&mut stage, phase, 1_500);
            rest(&mut stage, 1_500, 2_500);
            assert!(!takes(&regions(stage), MIDDLE), "{phase:?}");
        }
    }

    #[test]
    fn drawing_takes_the_keyboard_and_every_way_out_gives_it_back() {
        let exits: [fn(&mut Stage); 5] = [
            |stage| {
                stage.input(Input::Draw(Some(false)), START + 1_500 * MS);
            },
            |stage| {
                let escape = KeyEvent {
                    key: Key::Escape,
                    mods: Mods::NONE,
                };
                assert!(stage.key(&escape, None, START + 1_500 * MS));
            },
            |stage| {
                stage.input(
                    Input::Pause {
                        at_ns: START + 1_500 * MS,
                    },
                    START + 1_500 * MS,
                );
            },
            |stage| {
                stage.finish(START + 1_500 * MS);
            },
            |stage| {
                stage.input(Input::Hide, START + 1_500 * MS);
            },
        ];
        for (index, exit) in exits.into_iter().enumerate() {
            let mut stage = recording(REGION);
            assert!(stage.surface.is_empty());
            stage.input(Input::Draw(None), START + 1_000 * MS);
            assert_eq!(stage.surface, [Surface::TakeKeys]);
            rest(&mut stage, 1_000, 1_496);
            exit(&mut stage);
            stage.step(START + 1_500 * MS);
            let asked = [Surface::TakeKeys, Surface::ReleaseKeys];
            assert_eq!(stage.surface, asked, "exit {index}");
            let last = stage
                .out
                .iter()
                .rfind(|out| matches!(out, Output::Drawing { .. }));
            let off = Output::Drawing {
                active: false,
                pen: false,
            };
            assert_eq!(last, Some(&off), "exit {index}");
        }
    }

    #[test]
    fn a_held_key_draws_with_no_click_and_ends_when_let_go() {
        let mut stage = recording(REGION);
        key(&mut stage, true, 1_000);
        let step = stage.step(START + 1_000 * MS);
        assert!(
            step.wake
                .is_some_and(|wake| wake <= std::time::Duration::from_nanos(DRAW_HOLD_NS))
        );
        assert!(stage.surface.is_empty(), "a tap must not take the keyboard");
        rest(&mut stage, 1_000, 1_256);
        assert_eq!(stage.surface, [Surface::TakeKeys]);
        glide(&mut stage, [80.0, 200.0], [720.0, 200.0], 1_300);
        key(&mut stage, false, 1_600);
        let strokes = strokes(&mut stage);
        assert_eq!(strokes.len(), 1);
        let points = &strokes[0].points;
        assert!((points[0].x - 0.1).abs() < 1e-3 && (points[0].y - 0.5).abs() < 1e-3);
        assert!((points[points.len() - 1].x - 0.9).abs() < 1e-3);
        assert_eq!((strokes[0].t0, strokes[0].t1), (1_300, 1_500));
        assert_eq!(stage.surface.last(), Some(&Surface::ReleaseKeys));
        assert_eq!(stage.finish(START + 2_000 * MS), strokes);
    }

    /// The host stops logging clicks and keys while the overlay draws, so it
    /// has to hear of it before the overlay can take any, and after the last.
    #[test]
    fn drawing_is_reported_around_every_stroke() {
        let on = |out: &Output| matches!(out, Output::Drawing { active: true, .. });
        let off = |out: &Output| matches!(out, Output::Drawing { active: false, .. });
        for held in [true, false] {
            let mut stage = recording(REGION);
            if held {
                key(&mut stage, true, 1_000);
            } else {
                stage.pen_pressed();
            }
            rest(&mut stage, 1_000, 1_256);
            assert!(matches!(&stage.out[..], [first] if on(first)), "{held}");
            stage.press([10.0, 10.0], START + 1_300 * MS);
            glide(&mut stage, [10.0, 10.0], [300.0, 90.0], 1_300);
            if held {
                key(&mut stage, false, 1_600);
            } else {
                stage.input(Input::Draw(Some(false)), START + 1_600 * MS);
            }
            let [_, Output::Stroke { .. }, last] = &stage.out[..] else {
                panic!("{held}: {:?}", stage.out);
            };
            assert!(off(last), "{held}");
        }
    }

    #[test]
    fn the_pen_leaves_no_ink_between_strokes() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        glide(&mut stage, [0.0, 0.0], [100.0, 100.0], 1_100);
        assert_eq!(stage.board.visible(stage.now).count(), 0);
        stage.press([100.0, 100.0], START + 1_400 * MS);
        glide(&mut stage, [100.0, 100.0], [300.0, 100.0], 1_400);
        stage.release([300.0, 100.0], START + 1_610 * MS);
        glide(&mut stage, [300.0, 100.0], [500.0, 300.0], 1_620);
        assert_eq!(strokes(&mut stage).len(), 1);
    }

    #[test]
    fn a_held_key_drops_one_pin_where_it_is_let_go_or_one_per_click() {
        let mut stage = recording(REGION);
        stage.set_tool(Tool::Pin);
        key(&mut stage, true, 1_000);
        rest(&mut stage, 1_000, 1_300);
        glide(&mut stage, [10.0, 10.0], [400.0, 200.0], 1_300);
        key(&mut stage, false, 1_600);
        let pins = strokes(&mut stage);
        assert_eq!(pins.len(), 1);
        assert_eq!((pins[0].points[0].x, pins[0].points[0].y), (0.5, 0.5));

        key(&mut stage, true, 2_000);
        rest(&mut stage, 2_000, 2_300);
        for (k, x) in [100.0, 200.0].into_iter().enumerate() {
            let ms = 2_300 + k as u64 * 100;
            stage.pointer([x, 50.0], START + ms * MS);
            stage.press([x, 50.0], START + (ms + 10) * MS);
            stage.release([x, 50.0], START + (ms + 20) * MS);
        }
        stage.pointer([300.0, 50.0], START + 2_600 * MS);
        key(&mut stage, false, 2_700);
        let pins: Vec<_> = strokes(&mut stage).iter().map(|pin| pin.pin).collect();
        assert_eq!(pins, [Some(2), Some(3)]);
    }

    #[test]
    fn the_next_pin_waits_beside_the_last_one_never_on_it() {
        let mut stage = recording(REGION);
        stage.set_tool(Tool::Pin);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        let waits = |stage: &mut Stage, x: f32, ms: u64| {
            stage.pointer([x, 50.0], START + ms * MS);
            stage.step(START + ms * MS);
            stage.waiting_pin(&stage.reading(START + ms * MS))
        };
        assert_eq!(waits(&mut stage, 100.0, 1_100), Some([100.0, 50.0]));
        stage.press([100.0, 50.0], START + 1_200 * MS);
        stage.release([100.0, 50.0], START + 1_210 * MS);
        assert_eq!(waits(&mut stage, 104.0, 1_300), None);
        assert_eq!(waits(&mut stage, 160.0, 1_400), Some([160.0, 50.0]));
    }

    #[test]
    fn a_new_colour_in_the_middle_of_a_line_starts_a_new_stroke() {
        let mut stage = recording(REGION);
        key(&mut stage, true, 1_000);
        rest(&mut stage, 1_000, 1_300);
        glide(&mut stage, [0.0, 50.0], [200.0, 50.0], 1_300);
        assert!(stage.key(&typed("2", true), None, START + 1_510 * MS));
        glide(&mut stage, [200.0, 50.0], [400.0, 50.0], 1_520);
        key(&mut stage, false, 1_800);
        let colors: Vec<_> = strokes(&mut stage).iter().map(|s| s.color).collect();
        assert_eq!(colors, [InkColor::Red, InkColor::Yellow]);
    }

    #[test]
    fn drawing_keys_work_with_the_draw_key_down() {
        for (text, ctrl, wanted) in [
            ("a", false, Some(KeyCommand::Tool(Tool::Arrow))),
            ("A", true, Some(KeyCommand::Tool(Tool::Arrow))),
            ("n", true, Some(KeyCommand::Tool(Tool::Pin))),
            ("5", true, Some(KeyCommand::Color(InkColor::White))),
            ("6", false, None),
            ("c", true, Some(KeyCommand::Clear)),
            ("z", true, Some(KeyCommand::Undo)),
            ("z", false, None),
        ] {
            assert_eq!(key_command(&typed(text, ctrl), None), wanted, "{text}");
        }
        let chord = KeyEvent {
            key: Key::Command('z'),
            mods: typed("", true).mods,
        };
        assert_eq!(key_command(&chord, None), Some(KeyCommand::Undo));
    }

    #[test]
    fn undo_and_clear_report_what_they_took() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        for ms in [1_100, 1_400, 1_700] {
            stage.press([0.0, 0.0], START + ms * MS);
            glide(&mut stage, [0.0, 0.0], [90.0, 90.0], ms);
            stage.release([90.0, 90.0], START + (ms + 201) * MS);
        }
        stage.out.clear();
        stage.key(&typed("z", true), None, START + 1_950 * MS);
        stage.key(&typed("c", false), None, START + 1_960 * MS);
        assert_eq!(
            stage.out,
            [Output::Removed(vec![3]), Output::Removed(vec![1, 2])]
        );
        assert!(stage.finish(START + 2_000 * MS).is_empty());
    }

    #[test]
    fn clicks_ripple_only_where_the_app_got_them() {
        let mut stage = recording(REGION);
        assert!(button(&mut stage, true, (3000.0, 400.0), 1_000));
        assert!(button(&mut stage, false, (3000.0, 400.0), 1_050));
        assert!(!button(&mut stage, true, (2600.0, 400.0), 1_100), "outside");
        stage.input(Input::Draw(Some(true)), START + 1_200 * MS);
        assert!(!button(&mut stage, true, (3000.0, 400.0), 1_300), "drawing");

        let mut stage = recording(WHOLE);
        let [x, y] = capsule_middle(&stage);
        let on = (2560.0 + f64::from(x), 180.0 + f64::from(y));
        assert!(!button(&mut stage, true, on, 1_000), "on the capsule");
    }

    #[test]
    fn nothing_repaints_while_nothing_moves() {
        let mut stage = recording(WHOLE);
        let step = rest(&mut stage, 1_000, 3_000);
        assert_eq!(
            step,
            Step {
                changed: false,
                wake: None
            },
            "a tucked capsule at rest"
        );
        let wander = Input::Pointer((3000.0, 400.0));
        assert!(!stage.input(wander, START + 3_000 * MS));

        let mut stage = recording(REGION);
        let changes = (0..500)
            .filter(|k| stage.step(START + (3_004 + k * 8) * MS).changed)
            .count();
        assert!((3..=5).contains(&changes), "{changes} for 4 s of clock");

        button(&mut stage, true, (3000.0, 400.0), 8_000);
        rest(&mut stage, 8_000, 8_200);
        let held = (0..50)
            .filter(|k| stage.step(START + (8_208 + k * 8) * MS).changed)
            .count();
        assert!(held <= 1, "a held button rests, not {held}");
    }

    #[test]
    fn strokes_made_around_a_pause_keep_capture_time() {
        let mut stage = recording(REGION);
        let at = |ms: u64| START + ms * MS;
        stage.input(Input::Draw(Some(true)), at(1_000));
        stage.press([0.0, 0.0], at(1_100));
        glide(&mut stage, [0.0, 0.0], [90.0, 90.0], 1_100);
        stage.input(Input::Pause { at_ns: at(1_400) }, at(1_400));
        state(&mut stage, Phase::Paused, 1_401);
        stage.input(Input::Draw(Some(true)), at(2_000));
        assert!(!stage.drawing.active(at(2_000)), "no drawing in a pause");
        stage.input(Input::Resume { at_ns: at(5_400) }, at(5_400));
        state(&mut stage, Phase::Recording, 5_401);
        stage.input(Input::Draw(Some(true)), at(5_500));
        stage.press([0.0, 0.0], at(5_600));
        glide(&mut stage, [0.0, 0.0], [90.0, 90.0], 5_600);
        let strokes = stage.finish(at(5_900));
        let times: Vec<_> = strokes.iter().map(|s| (s.t0, s.t1)).collect();
        assert_eq!(times, [(1_100, 1_300), (1_600, 1_800)]);
    }

    #[test]
    fn an_ending_shows_then_hides_the_surface() {
        let mut stage = recording(REGION);
        stage.input(
            Input::Key(KeyLabel {
                id: 1,
                text: "Ctrl+K".into(),
                count: 1,
            }),
            START + 1_000 * MS,
        );
        stage.finish(START + 1_100 * MS);
        let done = State {
            phase: Phase::Done,
            result: Some(CaptureResult {
                copied: true,
                ..CaptureResult::default()
            }),
            ..State::default()
        };
        stage.input(Input::State(Box::new(done)), START + 1_200 * MS);
        rest(&mut stage, 1_200, 2_600);
        assert!(stage.capsule_rect().is_some());
        // A later export must not bring it back.
        state(&mut stage, Phase::Processing, 2_600);
        let step = rest(&mut stage, 2_600, 5_000);
        assert!(stage.capsule_rect().is_none());
        assert_eq!(stage.surface, [Surface::Hide]);
        assert_eq!(step.wake, None);
        assert!(stage.board.strokes().is_empty());
    }

    // Findings of the review of 8b934b270.

    /// The stage under Rune, with the host's poll and keys but no surface.
    fn hosted(stage: Stage) -> Runtime<Stage> {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(stage, view, (1280.0, 720.0), env);
        runtime.on_key = Some(on_key);
        runtime.poll = Some(|stage, _, tx| {
            let step = stage.step(now_ns());
            if let Some(wake) = step.wake {
                tx.wake_after(wake);
            }
            step.changed
        });
        runtime.frame(0.0);
        runtime
    }

    fn drawing_with_the_pen() -> Runtime<Stage> {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), now_ns());
        hosted(stage)
    }

    fn drag(runtime: &mut Runtime<Stage>, from: [f32; 2], to: [f32; 2]) {
        runtime.pointer_move(from[0], from[1]);
        runtime.frame(0.016);
        runtime.pointer_down(from[0], from[1]);
        runtime.frame(0.016);
        for k in 1..=10 {
            let u = k as f32 / 10.0;
            runtime.pointer_move(
                from[0] + (to[0] - from[0]) * u,
                from[1] + (to[1] - from[1]) * u,
            );
            runtime.frame(0.016);
        }
    }

    fn press_escape(runtime: &mut Runtime<Stage>) {
        let physical = PhysicalInput::Key {
            key: PhysicalKeyCode::Escape,
            mods: Mods::NONE,
            pressed: true,
            repeat: false,
            text: None,
            consumed_mods: Mods::NONE,
        };
        let logical = KeyEvent {
            key: Key::Escape,
            mods: Mods::NONE,
        };
        runtime.physical_key_input(physical, logical, None);
        runtime.frame(0.016);
    }

    #[test]
    fn escape_gives_everything_back_even_in_the_middle_of_a_drag() {
        for tool in [Tool::Pen, Tool::Arrow, Tool::Rectangle, Tool::Pin] {
            let mut runtime = drawing_with_the_pen();
            runtime.state.set_tool(tool);
            runtime.frame(0.016);
            drag(&mut runtime, [300.0, 200.0], [600.0, 300.0]);
            assert!(runtime.state.board.live().is_some(), "{tool:?}");
            press_escape(&mut runtime);
            assert!(!runtime.state.drawing.active(now_ns()), "{tool:?}");
            assert_eq!(runtime.state.surface.last(), Some(&Surface::ReleaseKeys));
            assert!(!takes(runtime.hit_regions(), MIDDLE), "{tool:?}");
            runtime.pointer_up(600.0, 300.0);
            runtime.frame(0.016);
            assert!(!runtime.state.drawing.active(now_ns()), "{tool:?}");
        }
    }

    #[test]
    fn losing_the_keyboard_gives_up_the_pointer_too() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.focus(false, START + 1_005 * MS);
        assert!(stage.drawing.active(START + 1_005 * MS), "not focused yet");
        stage.focus(true, START + 1_010 * MS);
        stage.focus(false, START + 1_500 * MS);
        assert!(!stage.drawing.active(START + 1_500 * MS));
        assert_eq!(stage.surface.last(), Some(&Surface::ReleaseKeys));
    }

    #[test]
    fn a_recording_that_replaces_a_drawing_one_reports_drawing_off() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.open(&setup(REGION), unheard(), Ledger::default());
        let off = Output::Drawing {
            active: false,
            pen: false,
        };
        assert_eq!(stage.out.last(), Some(&off));
    }

    #[test]
    fn undo_or_clear_with_the_button_down_leaves_nothing_behind() {
        for (text, ctrl) in [("z", true), ("c", false)] {
            let mut stage = recording(REGION);
            stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
            stage.press([100.0, 100.0], START + 1_100 * MS);
            glide(&mut stage, [100.0, 100.0], [300.0, 100.0], 1_100);
            stage.key(&typed(text, ctrl), None, START + 1_320 * MS);
            // The hand is not perfectly still before it lets go.
            stage.pointer([301.0, 100.0], START + 1_330 * MS);
            stage.release([301.0, 101.0], START + 1_340 * MS);
            assert!(stage.finish(START + 1_400 * MS).is_empty(), "{text}");
            assert!(strokes(&mut stage).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_new_colour_just_before_letting_go_leaves_no_dot() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.press([100.0, 100.0], START + 1_100 * MS);
        glide(&mut stage, [100.0, 100.0], [300.0, 100.0], 1_100);
        stage.key(&typed("2", false), None, START + 1_320 * MS);
        stage.release([300.0, 100.0], START + 1_330 * MS);
        assert_eq!(strokes(&mut stage).len(), 1);
    }

    #[test]
    fn held_ink_stops_at_the_edge_and_starts_again_where_it_comes_back() {
        let mut stage = recording(REGION);
        stage.input(
            Input::DrawKey {
                pressed: true,
                at_ns: now_ns() - 2 * DRAW_HOLD_NS,
            },
            now_ns(),
        );
        let mut runtime = hosted(stage);
        runtime.frame(0.016);
        // Along the left side, out, round, and back in on the right.
        for y in [150.0, 180.0, 210.0, 240.0] {
            runtime.pointer_move(230.0, y);
            runtime.frame(0.016);
        }
        runtime.pointer_move(150.0, 240.0);
        runtime.frame(0.016);
        runtime.pointer_move(1_100.0, 300.0);
        runtime.frame(0.016);
        for y in [300.0, 330.0, 360.0, 390.0] {
            runtime.pointer_move(960.0, y);
            runtime.frame(0.016);
        }
        let strokes = runtime.state.finish(now_ns());
        assert_eq!(strokes.len(), 2);
        for stroke in strokes {
            let xs = stroke.points.iter().map(|p| p.x);
            let width = xs.clone().fold(0.0, f32::max) - xs.fold(1.0, f32::min);
            assert!(width < 0.1, "a false line {width} wide");
        }
    }

    #[test]
    fn a_waiting_pin_is_not_dropped_at_the_edge() {
        let mut stage = recording(REGION);
        stage.set_tool(Tool::Pin);
        key(&mut stage, true, 1_000);
        rest(&mut stage, 1_000, 1_300);
        glide(&mut stage, [400.0, 200.0], [799.0, 200.0], 1_300);
        stage.left(START + 1_520 * MS);
        key(&mut stage, false, 1_600);
        assert!(strokes(&mut stage).is_empty());
    }

    #[test]
    fn finishing_waits_for_input_that_has_already_arrived() {
        let mut runtime = drawing_with_the_pen();
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_move(700.0, 200.0);
        runtime.pointer_up(700.0, 200.0);
        runtime.pointer_down(300.0, 300.0);
        runtime.pointer_move(400.0, 320.0);
        runtime.pointer_move(500.0, 300.0);
        runtime.pointer_up(500.0, 300.0);
        let (reply, strokes) = std::sync::mpsc::channel();
        runtime.state.finish_settled(reply, now_ns());
        for _ in 0..6 {
            runtime.frame(0.016);
        }
        let strokes = strokes.try_recv().unwrap();
        assert_eq!(strokes.len(), 2);
        let last = strokes[0].points[strokes[0].points.len() - 1];
        assert!((last.x - 0.625).abs() < 1e-3, "cut short at {}", last.x);
        assert!(!runtime.state.drawing.active(now_ns()));
    }

    /// The service publishes the new state before it asks for the strokes.
    #[test]
    fn the_processing_state_does_not_cut_the_last_stroke_either() {
        let mut runtime = drawing_with_the_pen();
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_move(700.0, 200.0);
        runtime.pointer_up(700.0, 200.0);
        let processing = State {
            phase: Phase::Processing,
            ..State::default()
        };
        runtime
            .state
            .input(Input::State(Box::new(processing)), now_ns());
        for _ in 0..6 {
            runtime.frame(0.016);
        }
        let strokes = runtime.state.finish(now_ns());
        let last = strokes[0].points[strokes[0].points.len() - 1];
        assert!((last.x - 0.625).abs() < 1e-3, "cut short at {}", last.x);
    }

    #[test]
    fn letters_and_digits_work_where_the_layout_types_something_else() {
        let alt_gr =
            |typed_as: &str, key: PhysicalKeyCode| key_command(&typed(typed_as, false), Some(key));
        assert_eq!(
            alt_gr("ö", PhysicalKeyCode::KeyP),
            Some(KeyCommand::Tool(Tool::Pen))
        );
        assert_eq!(
            alt_gr("²", PhysicalKeyCode::Digit2),
            Some(KeyCommand::Color(InkColor::Yellow))
        );
        // On Dvorak the key where P sits types L, and means L.
        assert_eq!(alt_gr("l", PhysicalKeyCode::KeyP), None);
        assert_eq!(alt_gr("ß", PhysicalKeyCode::KeyS), None);
    }

    #[test]
    fn an_overlay_shown_during_a_pause_opens_paused() {
        let mut setup = setup(REGION);
        setup.clock.pause(START + 500 * MS);
        let mut stage = Stage::new(Some(true));
        stage.open(&setup, unheard(), Ledger::default());
        rest(&mut stage, 1_000, 2_000);
        let reading = stage.reading(START + 2_000 * MS);
        assert!(reading.paused);
        assert_eq!(reading.elapsed_ms, 500);
        stage.input(Input::Draw(Some(true)), START + 2_000 * MS);
        assert!(!stage.drawing.active(START + 2_000 * MS));
        assert!(!button(&mut stage, true, (3000.0, 400.0), 2_000));
        stage.pause_pressed();
        assert_eq!(stage.out, [Output::Resume]);

        let at_ns = START + 3_000 * MS;
        stage.input(Input::Resume { at_ns }, at_ns);
        state(&mut stage, Phase::Recording, 3_001);
        stage.input(Input::Draw(Some(true)), at_ns);
        assert!(stage.drawing.active(at_ns));
        assert!(!stage.reading(at_ns).paused);
    }

    /// Runs `act` a second into a recording and what follows for another, at
    /// 240 Hz. Returns the most frames in a row that a step called changed and
    /// that drew the same.
    fn idle_run(frame: [f64; 4], act: impl FnOnce(&mut Stage, u64)) -> usize {
        const TICK: u64 = 1_000_000_000 / 240;
        let env = Env::new(true, 1.25);
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup(frame), unheard(), Ledger::default());
        stage.presented(show);
        let mut runtime = Runtime::new(stage, view, (1280.0, 720.0), env);
        let mut act = Some(act);
        let (mut run, mut most) = (0, 0);
        let mut drawn = String::new();
        for tick in 0..480 {
            let now = START + tick * TICK;
            if tick == 240
                && let Some(act) = act.take()
            {
                act(&mut runtime.state, now);
            }
            if !runtime.state.step(now).changed {
                run = 0;
                continue;
            }
            runtime.update(|_, _| {});
            runtime.frame(0.0);
            let picture = format!("{:?}", runtime.instances());
            run = if picture == drawn { run + 1 } else { 0 };
            most = most.max(run);
            drawn = picture;
        }
        most
    }

    /// Rune warns at 30. Some are fine: near its end a motion can stay within
    /// one pixel for a twelfth of a second.
    const FEW: usize = 20;

    #[test]
    fn nothing_asks_for_frames_that_look_the_same() {
        let global = (3000.0, 400.0);
        type Act = Box<dyn FnOnce(&mut Stage, u64)>;
        let click = |button: Button| -> Act {
            Box::new(move |stage, now| {
                for pressed in [true, false] {
                    let input = Input::Button {
                        button,
                        pressed,
                        at: global,
                    };
                    stage.input(input, now);
                }
            })
        };
        let cases: Vec<(&str, [f64; 4], Act)> = vec![
            ("opening", REGION, Box::new(|_, _| {})),
            ("opening tucked", WHOLE, Box::new(|_, _| {})),
            ("left click", REGION, click(Button::Left)),
            ("right click", REGION, click(Button::Right)),
            ("hover", WHOLE, Box::new(|stage, _| stage.hover(true))),
            (
                "tools",
                REGION,
                Box::new(|stage, now| {
                    stage.input(Input::Draw(Some(true)), now);
                }),
            ),
            (
                "keys",
                REGION,
                Box::new(|stage, now| {
                    for id in 1..=2 {
                        let label = KeyLabel {
                            id,
                            text: "Ctrl+K".into(),
                            count: 1,
                        };
                        stage.input(Input::Key(label), now);
                    }
                }),
            ),
            (
                "ink",
                REGION,
                Box::new(|stage, now| {
                    stage.input(Input::Draw(Some(true)), now);
                    stage.press([10.0, 10.0], now);
                    stage.pointer([200.0, 90.0], now + MS);
                    stage.release([300.0, 90.0], now + 2 * MS);
                }),
            ),
        ];
        let runs: Vec<_> = cases
            .into_iter()
            .map(|(name, frame, act)| (name, idle_run(frame, act)))
            .collect();
        assert!(runs.iter().all(|(_, run)| *run <= FEW), "{runs:?}");
    }

    /// Someone to tell, and everything they were told.
    fn listener() -> (Opened, std::sync::mpsc::Receiver<Result<(), String>>) {
        let (tell, told) = std::sync::mpsc::channel();
        let opened = Opened::new(move |answer| {
            // A test that fails drops its end first.
            let _ = tell.send(answer);
        });
        (opened, told)
    }

    #[test]
    fn a_show_is_answered_once_its_first_frame_is_up() {
        let mut stage = Stage::new(None);
        let (opened, told) = listener();
        let show = stage.open(&setup(REGION), opened, Ledger::default());
        rest(&mut stage, 0, 100);
        assert!(told.try_recv().is_err(), "nothing is on screen yet");
        stage.presented(show);
        assert_eq!(told.try_recv(), Ok(Ok(())));
        // Late news and the end of the recording say nothing more.
        assert!(!stage.unopened(show, "late".into(), START + 200 * MS));
        stage.input(Input::Hide, START + 300 * MS);
        rest(&mut stage, 300, 2_000);
        drop(stage);
        assert!(told.try_recv().is_err());
    }

    #[test]
    fn a_show_that_never_appears_says_why_and_leaves_nothing_behind() {
        let mut stage = Stage::new(None);
        let (opened, told) = listener();
        let show = stage.open(&setup(REGION), opened, Ledger::default());
        stage.input(Input::Draw(Some(true)), START + 50 * MS);
        assert!(stage.unopened(show, "asleep".into(), START + 100 * MS));
        assert_eq!(told.try_recv(), Ok(Err("asleep".to_owned())));
        assert!(stage.capsule_rect().is_none());
        assert_eq!(stage.surface.last(), Some(&Surface::Hide));
        assert!(!stage.drawing.active(START + 100 * MS));
        assert!(!takes(&regions(stage), MIDDLE));
    }

    #[test]
    fn replacing_hiding_or_ending_a_show_before_it_opened_answers_it() {
        let ends: [fn(&mut Stage); 3] = [
            |stage| {
                stage.input(Input::Hide, START + 50 * MS);
            },
            |stage| state(stage, Phase::Idle, 50),
            |stage| {
                stage.open(&setup(WHOLE), unheard(), Ledger::default());
            },
        ];
        for (index, end) in ends.into_iter().enumerate() {
            let mut stage = Stage::new(None);
            let (opened, told) = listener();
            let show = stage.open(&setup(REGION), opened, Ledger::default());
            end(&mut stage);
            assert!(matches!(told.try_recv(), Ok(Err(_))), "end {index}");
            stage.presented(show);
            assert!(told.try_recv().is_err(), "end {index}");
        }
    }

    #[test]
    fn an_earlier_shows_first_frame_does_not_answer_the_next() {
        let mut stage = Stage::new(None);
        let first = stage.open(&setup(REGION), unheard(), Ledger::default());
        let (opened, told) = listener();
        let second = stage.open(&setup(REGION), opened, Ledger::default());
        stage.presented(first);
        assert!(!stage.unopened(first, "late".into(), START));
        assert!(told.try_recv().is_err());
        stage.presented(second);
        assert_eq!(told.try_recv(), Ok(Ok(())));
    }

    #[test]
    fn an_app_that_ends_still_answers() {
        let mut stage = Stage::new(None);
        let (opened, told) = listener();
        stage.open(&setup(REGION), opened, Ledger::default());
        drop(stage);
        assert!(matches!(told.try_recv(), Ok(Err(_))));
    }

    #[test]
    fn clearing_leaves_nothing_on_screen_at_once() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.press([0.0, 0.0], START + 1_100 * MS);
        glide(&mut stage, [0.0, 0.0], [90.0, 90.0], 1_100);
        stage.clear(START + 1_400 * MS);
        assert!(stage.capsule_rect().is_none(), "no ending and no fade");
        assert_eq!(stage.finish(START + 1_500 * MS).len(), 1);
        let off = Output::Drawing {
            active: false,
            pen: false,
        };
        assert_eq!(stage.out.last(), Some(&off));
        let mut runtime = hosted(stage);
        runtime.frame(0.016);
        assert!(runtime.instances().is_empty());
        assert!(runtime.hit_regions().is_empty());
    }

    #[test]
    fn a_clear_during_an_ending_takes_the_message_away() {
        let mut stage = recording(REGION);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 1_500);
        assert!(stage.capsule_rect().is_some());
        stage.clear(START + 1_500 * MS);
        assert!(stage.capsule_rect().is_none());
        // Nothing is left that could still be waiting to hide the next show.
        stage.open(&setup(REGION), unheard(), Ledger::default());
        rest(&mut stage, 1_600, 6_000);
        assert!(stage.capsule_rect().is_some());
        assert!(!stage.surface.contains(&Surface::Hide));
    }

    // Findings of the review of 434df0823.

    fn ending(phase: Phase) -> Input {
        Input::State(Box::new(State {
            phase,
            ..State::default()
        }))
    }

    #[test]
    fn every_ending_before_the_first_frame_answers_at_once_and_for_good() {
        type End = fn(&mut Stage, u64);
        let ends: [(&str, End); 7] = [
            ("processing", |stage, now| {
                stage.input(ending(Phase::Processing), now);
            }),
            ("done", |stage, now| {
                stage.input(ending(Phase::Done), now);
            }),
            ("error", |stage, now| {
                stage.input(ending(Phase::Error), now);
            }),
            ("idle", |stage, now| {
                stage.input(ending(Phase::Idle), now);
            }),
            ("hide", |stage, now| {
                stage.input(Input::Hide, now);
            }),
            ("finish", |stage, now| {
                stage.finish(now);
            }),
            ("finish settled", |stage, now| {
                let (reply, strokes) = std::sync::mpsc::channel();
                stage.finish_settled(reply, now);
                assert!(strokes.try_recv().is_ok(), "nothing to settle");
            }),
        ];
        let answers: Vec<_> = ends
            .into_iter()
            .map(|(name, end)| {
                let mut stage = Stage::new(None);
                let (opened, told) = listener();
                let show = stage.open(&setup(REGION), opened, Ledger::default());
                rest(&mut stage, 0, 200);
                end(&mut stage, START + 200 * MS);
                let at_once = matches!(told.try_recv(), Ok(Err(_)));
                stage.presented(show);
                rest(&mut stage, 200, 400);
                stage.presented(show);
                (name, at_once, told.try_recv().is_err())
            })
            .collect();
        assert!(
            answers.iter().all(|(_, at_once, once)| *at_once && *once),
            "(ending, answered at once, and once only): {answers:?}"
        );
    }

    #[test]
    fn a_recording_hidden_before_its_first_frame_leaves_no_capsule_to_fade() {
        for input in [Input::Hide, ending(Phase::Idle)] {
            let mut stage = Stage::new(None);
            stage.open(&setup(REGION), unheard(), Ledger::default());
            rest(&mut stage, 0, 200);
            stage.input(input, START + 200 * MS);
            assert!(stage.capsule_rect().is_none());
            assert_eq!(stage.surface, [Surface::Hide]);
        }
    }

    /// Stopped before its overlay was up, or without one: the result is still
    /// shown, on a surface of its own, and nobody is told that it opened.
    #[test]
    fn a_recording_without_an_overlay_still_shows_how_it_ended() {
        for failed in [false, true] {
            for phase in [Phase::Done, Phase::Error] {
                let mut stage = Stage::new(None);
                let (opened, told) = listener();
                let show = stage.open(&setup(REGION), opened, Ledger::default());
                rest(&mut stage, 0, 200);
                if failed {
                    stage.unopened(show, "asleep".into(), START + 200 * MS);
                    stage.input(ending(Phase::Paused), START + 210 * MS);
                    assert!(stage.capsule_rect().is_none(), "still recording");
                }
                stage.input(ending(Phase::Processing), START + 220 * MS);
                stage.finish(START + 230 * MS);
                assert_eq!(stage.surface.last(), Some(&Surface::Show), "{phase:?}");
                rest(&mut stage, 230, 600);
                stage.input(ending(phase), START + 600 * MS);
                rest(&mut stage, 600, 1_600);
                assert!(stage.capsule_rect().is_some(), "{phase:?}");
                stage.presented(show);
                assert!(matches!(told.try_recv(), Ok(Err(_))));
                assert!(told.try_recv().is_err());

                rest(&mut stage, 1_600, 9_000);
                assert!(stage.capsule_rect().is_none());
                assert_eq!(stage.surface.last(), Some(&Surface::Hide));
                // Later work on the same recording does not bring it back.
                stage.input(ending(Phase::Done), START + 9_100 * MS);
                assert!(stage.capsule_rect().is_none());
            }
        }
    }

    #[test]
    fn a_failed_show_does_not_hide_the_one_after_it() {
        let mut stage = Stage::new(None);
        let failed = stage.open(&setup(REGION), unheard(), Ledger::default());
        stage.unopened(failed, "not connected".into(), START);
        stage.open(&setup(REGION), unheard(), Ledger::default());
        assert!(!stage.surface.contains(&Surface::Hide));
        rest(&mut stage, 0, 200);
        assert!(!stage.surface.contains(&Surface::Hide));
    }

    fn overlay_of(handle: rune::OverlayHandle<Stage>, stage: &Stage) -> CaptureOverlay {
        CaptureOverlay {
            handle,
            ledger: Arc::new(Mutex::new(Arc::clone(&stage.ledger))),
            installed: std::time::Instant::now(),
        }
    }

    /// The UI hangs with the button's release waiting, for longer than any
    /// impatience in `finish`, and then handles everything in one go.
    #[test]
    fn a_stalled_ui_still_gives_the_last_stroke_whole() {
        let (shared, handle) = rune::OverlayHandle::<Stage>::pending();
        let mut runtime = drawing_with_the_pen();
        let overlay = overlay_of(handle, &runtime.state);
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_move(700.0, 200.0);
        runtime.pointer_up(700.0, 200.0);
        let asked = std::thread::spawn(move || overlay.finish());
        std::thread::sleep(Duration::from_millis(700));
        for _ in 0..6 {
            let updates = shared.updates.lock().unwrap().take();
            for update in updates {
                runtime.update_if(update);
            }
            runtime.frame(0.016);
        }
        let strokes = asked.join().unwrap().unwrap();
        let last = strokes[0].points[strokes[0].points.len() - 1];
        assert!((last.x - 0.625).abs() < 1e-3, "cut short at {}", last.x);
    }

    #[test]
    fn a_ui_that_never_answers_does_not_lose_the_ink_on_the_board() {
        let (_shared, handle) = rune::OverlayHandle::<Stage>::pending();
        let mut runtime = drawing_with_the_pen();
        let overlay = overlay_of(handle, &runtime.state);
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_up(500.0, 200.0);
        runtime.frame(0.016);
        assert_eq!(runtime.state.board.strokes().len(), 1);
        assert_eq!(overlay.finish(), Some(runtime.state.board.strokes()));
    }

    #[test]
    fn the_waiting_pin_keeps_clear_of_a_number_on_the_other_side_of_an_edge() {
        let mut stage = recording(REGION);
        stage.set_tool(Tool::Pin);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.press([10.0, 5.0], START + 1_100 * MS);
        stage.release([10.0, 5.0], START + 1_110 * MS);
        stage.pointer([34.0, 26.0], START + 1_200 * MS);
        stage.step(START + 1_200 * MS);
        let reading = stage.reading(START + 1_200 * MS);
        assert_eq!(stage.waiting_pin(&reading), None);
    }

    // Findings of the review of f67f1310.

    #[test]
    fn a_show_that_replaces_a_finishing_recording_is_not_told_of_its_end() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        stage.press([0.0, 0.0], START + 1_100 * MS);
        glide(&mut stage, [0.0, 0.0], [90.0, 90.0], 1_100);
        let (reply, strokes) = std::sync::mpsc::channel();
        stage.finish_settled(reply, START + 1_400 * MS);
        stage.step(START + 1_400 * MS);
        assert!(strokes.try_recv().is_err(), "still settling");

        let (opened, told) = listener();
        let show = stage.open(&setup(REGION), opened, Ledger::default());
        assert_eq!(strokes.try_recv().unwrap().len(), 1, "the old one's ink");
        assert!(told.try_recv().is_err(), "nothing happened to the new one");
        stage.presented(show);
        assert_eq!(told.try_recv(), Ok(Ok(())));
        assert!(stage.capsule_rect().is_some());
        assert!(!stage.surface.contains(&Surface::Hide));
    }

    /// The UI hangs before it has even begun the second recording.
    #[test]
    fn a_stalled_ui_never_gives_one_recording_anothers_ink() {
        let (_shared, handle) = rune::OverlayHandle::<Stage>::pending();
        let mut runtime = drawing_with_the_pen();
        let overlay = overlay_of(handle, &runtime.state);
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_up(500.0, 200.0);
        runtime.frame(0.016);
        assert_eq!(runtime.state.board.strokes().len(), 1);
        overlay.show(setup(REGION), |_| {});
        assert_eq!(overlay.finish(), Some(Vec::new()));
    }

    fn picture(stage: Stage) -> String {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(stage, view, (1280.0, 720.0), env);
        runtime.frame(0.0);
        format!("{:?}", runtime.instances())
    }

    /// Typed text in a label can be a password. None of what was to be drawn
    /// over the recorded area may turn up beside the message that it failed.
    #[test]
    fn an_ending_shows_nothing_that_was_typed_clicked_or_drawn() {
        type End = fn(&mut Stage, u64, u64);
        let ends: [(&str, End); 3] = [
            ("the surface failed", |stage, show, now| {
                stage.unopened(show, "asleep".into(), now);
            }),
            ("finished early", |stage, _, now| {
                stage.finish(now);
            }),
            ("ended while open", |stage, show, now| {
                stage.presented(show);
                stage.finish(now);
            }),
        ];
        for (name, end) in ends {
            for phase in [Phase::Processing, Phase::Done, Phase::Error] {
                let ending_after = |busy: bool| {
                    let mut stage = Stage::new(Some(true));
                    let show = stage.open(&setup(REGION), unheard(), Ledger::default());
                    rest(&mut stage, 0, 100);
                    if busy {
                        let label = KeyLabel {
                            id: 1,
                            text: "hunter2".into(),
                            count: 1,
                        };
                        stage.input(Input::Key(label), START + 100 * MS);
                        button(&mut stage, true, (3000.0, 400.0), 100);
                        stage.input(Input::Draw(Some(true)), START + 100 * MS);
                        stage.press([10.0, 10.0], START + 100 * MS);
                        stage.pointer([90.0, 90.0], START + 104 * MS);
                        stage.release([90.0, 90.0], START + 108 * MS);
                    }
                    rest(&mut stage, 112, 200);
                    end(&mut stage, show, START + 200 * MS);
                    stage.input(ending(phase), START + 208 * MS);
                    assert!(stage.keys.deadline().is_none(), "{name}, {phase:?}");
                    assert_eq!(stage.board.visible(stage.now).count(), 0);
                    assert_eq!(stage.clicks.view(stage.now).count(), 0);
                    // The capsule has folded its tools away by then, and a
                    // label would still be up.
                    rest(&mut stage, 216, 1_400);
                    assert!(stage.capsule_rect().is_some(), "{name}, {phase:?}");
                    picture(stage)
                };
                assert!(
                    ending_after(true) == ending_after(false),
                    "{name}, {phase:?}: more than the message is drawn"
                );
            }
        }
    }
}
