//! Everything the overlay shows during one recording, and what happens to it:
//! input from the service and the input slice, the overlay's own pointer and
//! keyboard while drawing, the toolbar's buttons, and time.
//!
//! There is one [`Stage`] and two surfaces that show parts of it, both on the
//! UI thread. Each steps and draws only its own part.

use std::cell::{RefCell, RefMut};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rune::{
    Color, Cx, Drag, El, HelpLook, Key, KeyEvent, LineCap, Phase as Touch, PhysicalKeyCode,
    PointerEvent, Shape, Tx, canvas, el,
};
use rune_kit::{TooltipAppearance, TooltipStyle};

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::drawing_keys::{DrawingAction, DrawingKeys};
use crate::capture::labels::Place;
use crate::capture::model::{Button, InkColor, Stroke, Tool};
use crate::capture::protocol::{Action, Command, KeyDisplay, Phase, State};

use super::super::super::controls::Paint;
use super::board::{Board, Change, seconds};
use super::card::Card;
use super::clicks::Clicks;
use super::drawing::Drawing;
use super::geometry::Area;
use super::keys::Keys;
use super::marks;
use super::opening::{Opened, Opening};
use super::raised::Raised;
use super::spring::MAX_STEP;
use super::strip::{Click, Press};
use super::toolbar::{COLORS, Face, Reading, Toolbar};
use super::{Input, Link, Output, Setup};

const NS: f64 = 1e9;
/// How many polls input that already arrived may take to come through: Rune
/// hands it out in the frame after an update, between that frame's polls.
const SETTLE_POLLS: u8 = 3;

/// The last time the pointer went down on one of the toolbar's buttons.
struct Down {
    name: Rc<str>,
    /// In seconds of `CLOCK_MONOTONIC`.
    at: f64,
    /// The time before was a moment ago.
    double: bool,
    /// What the button showed, until it was done.
    press: Option<Press>,
}

/// Who waits for the strokes of a finished recording.
pub(super) type Reply = std::sync::mpsc::Sender<Vec<Stroke>>;

/// Something the overlay asks of its host surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    TakeKeys,
    ReleaseKeys,
    Show,
    Hide,
    ShowToolbar,
    HideToolbar,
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
    phase: Phase,
    /// The service took the strokes; what is on screen no longer changes them.
    finished: bool,
}

/// What one step came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Step {
    /// The picture is not the one of the last step.
    pub(super) changed: bool,
    /// When to step again; `None` when nothing will change by itself.
    pub(super) wake: Option<Duration>,
}

impl Step {
    fn at(changed: bool, moving: bool, next: Option<f64>, now: f64) -> Self {
        let wake = if moving {
            Some(Duration::ZERO)
        } else {
            next.map(|next| Duration::from_secs_f64((next - now).max(0.0)))
        };
        Self { changed, wake }
    }
}

/// What the toolbar shows apart from time. When it is not what the toolbar has
/// drawn, the toolbar's surface has to look again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Told {
    up: bool,
    news: u64,
    finished: bool,
    paused: bool,
    drawing: bool,
    pen: bool,
    tool: Tool,
    color: InkColor,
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
    pub(super) ledger: Ledger,
    session: Option<Session>,
    /// The ink's surface was asked for.
    ink_up: bool,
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
    /// Drawing has the pointer and the keyboard, as of the last sync.
    took: bool,
    /// The last [`Output::Drawing`] sent.
    told: (bool, bool),
    /// The last [`Output::PointerTaken`] sent.
    pointer_taken: bool,
    /// What the service last said, whatever is on screen.
    state: Option<State>,
    /// Counts the states that said something new, and when the last one did.
    news: u64,
    news_at: f64,
    pub(super) toolbar: Option<Toolbar>,
    pub(super) raised: Raised,
    /// The connector name of the output the toolbar goes on. Any output will
    /// do when it is not one.
    pub(super) shown_on: String,
    /// This recording's card is closed, so later news does not bring it back.
    closed: bool,
    /// Polls since the card's time was up.
    overdue: u8,
    /// The news as of which the card's time was up. The service knows if there
    /// is newer, and only its answer takes the card away.
    expired: Option<u64>,
    down: Option<Down>,
    toolbar_drew: Told,
    toolbar_moved: bool,
    toolbar_due: Option<f64>,
    /// A press on the toolbar may have changed what the ink shows.
    pub(super) stir_ink: bool,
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

/// The stage as each surface holds it. Rune keeps both on the UI thread.
#[derive(Clone, Default)]
pub struct Shared(Rc<RefCell<Stage>>);

impl Shared {
    pub(super) fn new(stage: Stage) -> Self {
        Self(Rc::new(RefCell::new(stage)))
    }

    pub(super) fn borrow_mut(&self) -> RefMut<'_, Stage> {
        self.0.borrow_mut()
    }

    /// Does `f` with the stage at this moment. It must not come back here.
    pub(super) fn act<R>(&self, f: impl FnOnce(&mut Stage, u64) -> R) -> R {
        f(&mut self.0.borrow_mut(), monotonic_ns())
    }

    /// The pointer went down on the button called `name`, which does `press`.
    /// Whether that is the rest of a double click is told by when it went down
    /// both times: Rune's own count starts again when the pointer slips.
    pub(super) fn press_down(&self, name: &Rc<str>, press: Press, tx: &Tx) {
        self.act(|stage, now_ns| {
            let waited = tx.input_time().map_or(0.0, |at| at.elapsed().as_secs_f64());
            let at = seconds(now_ns) - waited;
            let again =
                |last: &Down| last.name == *name && at <= last.at + tx.double_click_interval();
            stage.down = Some(Down {
                name: Rc::clone(name),
                at,
                double: stage.down.as_ref().is_some_and(again),
                press: Some(press),
            });
        });
        if press.at_once {
            self.press_up();
        }
    }

    /// The press does what the button showed when the pointer went down, once,
    /// or nothing.
    pub(super) fn press_up(&self) {
        self.act(|stage, now_ns| {
            let Some(down) = &mut stage.down else {
                return;
            };
            let double = down.double;
            let mine = |press: &Press| {
                let toolbar = stage.toolbar.as_ref();
                toolbar.is_some_and(|toolbar| toolbar.run() == press.run && !toolbar.leaving())
            };
            let Some(press) = down.press.take().filter(mine) else {
                return;
            };
            (press.act)(stage, Click { now_ns, double });
            stage.sync(now_ns);
            stage.stir_ink = true;
        });
    }
}

/// What drawing takes from the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyCommand {
    Stop,
    Do(DrawingAction),
}

/// Modifiers never matter: the draw key is one and may be down, and undo works
/// with and without Ctrl. With AltGr as the draw key, or digits in the shifted
/// row, a key types something that is neither a letter nor a digit, and
/// `physical` says which one it is.
fn key_command(
    event: &KeyEvent,
    physical: Option<PhysicalKeyCode>,
    keys: &DrawingKeys,
) -> Option<KeyCommand> {
    let typed = match &event.key {
        Key::Escape => return Some(KeyCommand::Stop),
        Key::Command(c) => Some(*c),
        Key::Text(text) => {
            let mut chars = text.chars();
            chars.next().filter(|_| chars.next().is_none())
        }
        _ => return None,
    };
    let key = typed
        .filter(char::is_ascii_alphanumeric)
        .or_else(|| physical.and_then(us_key))?;
    keys.action(key).map(KeyCommand::Do)
}

/// The letter or digit a key types on a US layout.
fn us_key(key: PhysicalKeyCode) -> Option<char> {
    use PhysicalKeyCode as K;
    const KEYS: [K; 36] = [
        K::KeyA,
        K::KeyB,
        K::KeyC,
        K::KeyD,
        K::KeyE,
        K::KeyF,
        K::KeyG,
        K::KeyH,
        K::KeyI,
        K::KeyJ,
        K::KeyK,
        K::KeyL,
        K::KeyM,
        K::KeyN,
        K::KeyO,
        K::KeyP,
        K::KeyQ,
        K::KeyR,
        K::KeyS,
        K::KeyT,
        K::KeyU,
        K::KeyV,
        K::KeyW,
        K::KeyX,
        K::KeyY,
        K::KeyZ,
        K::Digit0,
        K::Digit1,
        K::Digit2,
        K::Digit3,
        K::Digit4,
        K::Digit5,
        K::Digit6,
        K::Digit7,
        K::Digit8,
        K::Digit9,
    ];
    let place = KEYS.iter().position(|known| *known == key)?;
    ('a'..='z').chain('0'..='9').nth(place)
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
    ///
    /// The toolbar waits until the ink is on screen, which puts it on top: niri
    /// stacks the surfaces of a layer in the order they were made.
    pub(super) fn open(&mut self, setup: &Setup, opened: Opened, ledger: Ledger) -> u64 {
        // The end of the last recording is not news of this one, so it comes
        // before anyone listens for this one.
        if self.finishing.is_some() {
            self.finish((self.now * NS) as u64);
        }
        let show = self.opening.begin(opened);
        if self.took {
            self.surface.push(Surface::ReleaseKeys);
        }
        if self.told != (false, false) {
            self.out.push(Output::Drawing {
                active: false,
                pen: false,
            });
        }
        if self.pointer_taken {
            self.out.push(Output::PointerTaken(false));
        }
        // What an earlier show still asked of the surfaces is not for this one.
        self.surface
            .retain(|request| matches!(request, Surface::TakeKeys | Surface::ReleaseKeys));
        if self.toolbar.is_some() {
            self.surface.push(Surface::HideToolbar);
        }
        *self = Self {
            session: Some(Session::new(setup)),
            board: Board::new(setup.ink_hold_ms as f64 / 1_000.0),
            ink_up: true,
            shown_on: setup.target.output.clone(),
            state: self.state.take(),
            news: self.news,
            news_at: self.news_at,
            raised: std::mem::take(&mut self.raised),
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
            self.follow_toolbar();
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

    /// If the overlay is not up yet, it will not come up any more. How the
    /// recording ends is still shown.
    fn end_opening(&mut self, why: String) {
        if !self.opening.pending() {
            return;
        }
        self.session = None;
        self.wipe();
        self.lower_ink();
        self.opening.end(Err(why));
    }

    /// Has the toolbar on screen while the service says that there is one.
    fn follow_toolbar(&mut self) {
        let Some(state) = &self.state else {
            return;
        };
        let up = self
            .toolbar
            .as_ref()
            .is_some_and(|toolbar| !toolbar.leaving() && toolbar.run() == state.run);
        if !state.toolbar {
            self.leave();
            return;
        }
        // The state of a recording can come before its ink.
        let running = matches!(state.phase, Phase::Recording | Phase::Paused);
        let ready = !self.opening.pending() && (!running || self.is_recording());
        if up || self.closed || !ready {
            return;
        }
        if !state.output.is_empty() {
            self.shown_on.clone_from(&state.output);
        }
        self.toolbar = Some(Toolbar::new(state.run));
        self.raise_toolbar();
    }

    fn raise_toolbar(&mut self) {
        self.raised.ask();
        self.surface.push(Surface::ShowToolbar);
    }

    /// The toolbar's surface is on screen, as asked for the `ask`th time.
    pub(super) fn toolbar_seen(&mut self, ask: u64, now_ns: u64) {
        self.raised.seen(ask, seconds(now_ns));
    }

    /// The toolbar's surface is not on screen. Says whether it is not asked for
    /// again.
    pub(super) fn toolbar_lost(&mut self, ask: u64, now_ns: u64) -> bool {
        let wanted = |toolbar: &Toolbar| !toolbar.leaving();
        if !self.toolbar.as_ref().is_some_and(wanted) {
            return false;
        }
        self.hover_toolbar(false, now_ns);
        self.raised.lost(ask, seconds(now_ns))
    }

    /// Outputs came or went. `gone` is whether the toolbar's is among them.
    pub(super) fn displays_changed(&mut self, gone: bool, now_ns: u64) {
        if gone {
            self.toolbar_lost(self.raised.asks(), now_ns);
        }
        self.raised.hope(seconds(now_ns));
    }

    fn is_recording(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| !session.finished)
    }

    fn lower_ink(&mut self) {
        if std::mem::take(&mut self.ink_up) {
            self.surface.push(Surface::Hide);
        }
    }

    /// Takes everything off the recorded area. The strokes stay in the data.
    fn wipe(&mut self) {
        self.board.wipe();
        self.clicks.wipe();
        self.keys = Keys::default();
    }

    /// Leaves nothing on screen, at once.
    pub(super) fn clear(&mut self, now_ns: u64) {
        self.finish(now_ns);
        self.session = None;
        self.toolbar = None;
        self.ink_up = false;
        self.surface
            .retain(|request| !matches!(request, Surface::Show | Surface::ShowToolbar));
        self.surface.extend([Surface::Hide, Surface::HideToolbar]);
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Vec<(u64, Stroke)>> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies one input and says whether the ink's picture may have changed.
    pub(super) fn input(&mut self, input: Input, now_ns: u64) -> bool {
        let now = seconds(now_ns);
        match &input {
            Input::State(state) => return self.state(state, now_ns),
            Input::Hide => {
                self.finish(now_ns);
                self.leave();
                return true;
            }
            _ => {}
        }
        let Some(session) = &mut self.session else {
            return false;
        };
        match input {
            Input::State(_) | Input::Hide => {}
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
                let fit = session.labels();
                self.keys.put(label, fit, now);
            }
        }
        true
    }

    /// Takes in what the service says and tells whether the ink changes.
    fn state(&mut self, state: &State, now_ns: u64) -> bool {
        let said = |last: &State| {
            let timeless = State {
                elapsed_ms: last.elapsed_ms,
                ..state.clone()
            };
            timeless == *last
        };
        let was = self.state.as_ref().map(|last| last.phase);
        if !self.state.as_ref().is_some_and(said) {
            self.news += 1;
            self.news_at = seconds(now_ns);
        }
        self.state = Some(state.clone());
        if was != Some(state.phase) {
            self.raised.hope(seconds(now_ns));
        }
        if self.opening.pending() && !matches!(state.phase, Phase::Recording | Phase::Paused) {
            self.finish(now_ns);
        }
        let running = self.session.as_mut().filter(|session| !session.finished);
        match state.phase {
            Phase::Recording | Phase::Paused => {
                self.closed = false;
                if let Some(session) = running {
                    session.phase = state.phase;
                }
                if state.phase == Phase::Paused {
                    self.disarm(now_ns);
                }
            }
            Phase::Idle | Phase::Selecting => {
                self.closed = false;
                self.shown_on.clear();
                self.finish(now_ns);
            }
            Phase::Processing | Phase::Done | Phase::Error => {
                if let Some(session) = running {
                    session.phase = Phase::Processing;
                    self.finishing.get_or_insert_default();
                }
            }
        }
        self.follow_toolbar();
        was != Some(state.phase)
    }

    fn leave(&mut self) {
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.leave();
        }
    }

    /// Closes the card for good.
    fn close(&mut self) {
        self.closed = true;
        self.command(Command::Dismiss);
        self.leave();
    }

    /// Asks for `command` for the recording whose toolbar this is.
    pub(super) fn command(&mut self, command: Command) {
        if let Some(toolbar) = &self.toolbar {
            let run = toolbar.run();
            self.out.push(Output::Command { run, command });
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
            self.lower_ink();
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
            session.setup.can_draw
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
        let on = [
            at[0] + session.area.origin[0],
            at[1] + session.area.origin[1],
        ];
        // The press can come here before the toolbar hears of the pointer, and
        // something at the screen's edge can have moved the toolbar up.
        let screen = session.area.screen;
        if self.toolbar.as_ref().is_some_and(|toolbar| {
            toolbar.covers(screen, &self.reading(now_ns), on) || toolbar.is_pointed_at()
        }) {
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

    // The toolbar's own pointer.

    pub(super) fn hover_toolbar(&mut self, over: bool, now_ns: u64) {
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.hover(over, seconds(now_ns));
        }
        self.sync(now_ns);
    }

    /// It moved, went down or came up there.
    pub(super) fn pointer_on_toolbar(&mut self, now_ns: u64) {
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.stir(seconds(now_ns));
        }
        self.sync(now_ns);
    }

    /// Asks whether to discard the recording, or later to give up on its
    /// annotation.
    pub(super) fn bin_pressed(&mut self, click: Click) {
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.ask(seconds(click.now_ns));
        }
    }

    pub(super) fn discard_confirmed(&mut self, click: Click) {
        self.confirmed(click, Command::Discard);
    }

    pub(super) fn skip_confirmed(&mut self, click: Click) {
        self.confirmed(click, Command::SkipBundle);
    }

    fn confirmed(&mut self, click: Click, command: Command) {
        let answers = |toolbar: &mut Toolbar| toolbar.answer(seconds(click.now_ns));
        if !click.double && self.toolbar.as_mut().is_some_and(answers) {
            self.command(command);
        }
    }

    pub(super) fn close_pressed(&mut self, _: Click) {
        self.close();
    }

    pub(super) fn draw_pressed(&mut self, _: Click) {
        if self.armed() {
            self.drawing.set_pen(true);
        }
    }

    pub(super) fn stop_drawing_pressed(&mut self, click: Click) {
        self.stop_drawing(click.now_ns);
    }

    pub(super) fn pause_pressed(&mut self, _: Click) {
        self.command(Command::Pause);
    }

    pub(super) fn resume_pressed(&mut self, _: Click) {
        self.command(Command::Resume);
    }

    /// Typed text is only ever chosen at the start, so nothing here shows it.
    /// A double click that hides keys does not bring them back.
    pub(super) fn show_shortcuts_pressed(&mut self, click: Click) {
        if !click.double {
            self.command(Command::ShowKeys {
                keys: KeyDisplay::Shortcuts,
            });
        }
    }

    pub(super) fn hide_keys_pressed(&mut self, _: Click) {
        self.command(Command::ShowKeys {
            keys: KeyDisplay::Off,
        });
    }

    /// Which keys are shown now. Until the service has said, those the
    /// recording started with.
    fn shows(&self) -> KeyDisplay {
        let said = self
            .state
            .as_ref()
            .filter(|state| matches!(state.phase, Phase::Recording | Phase::Paused));
        let session = self.session.as_ref();
        said.map(|state| state.keys)
            .or(session.map(|session| session.setup.keys))
            .unwrap_or_default()
    }

    pub(super) fn stop_pressed(&mut self, _: Click) {
        self.command(Command::Stop { meeting: false });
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
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        if !self.drawing.active(now_ns) {
            return false;
        }
        let command = key_command(event, physical, &session.setup.drawing_keys);
        self.now = self.now.max(seconds(now_ns));
        match command {
            Some(KeyCommand::Stop) => self.stop_drawing(now_ns),
            Some(KeyCommand::Do(DrawingAction::Undo)) => {
                let change = self.board.undo(self.now);
                self.tell(change);
                self.spend_button(now_ns);
            }
            Some(KeyCommand::Do(DrawingAction::Clear)) => {
                let change = self.board.clear(self.now);
                self.tell(change);
                self.spend_button(now_ns);
            }
            Some(KeyCommand::Do(DrawingAction::Tool(tool))) => self.set_tool(tool),
            Some(KeyCommand::Do(DrawingAction::Color(color))) => self.set_color(color),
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
    /// the overlay draws and whether the pointer is on the toolbar.
    fn sync(&mut self, now_ns: u64) {
        if self.board.live().is_some() && !self.drawing.inking(now_ns) {
            self.lift(now_ns);
        }
        let draws = self.drawing.active(now_ns);
        if draws != self.took {
            self.took = draws;
            self.pen_at = None;
            self.stamped = false;
            self.button_down = false;
            self.focused = false;
            if draws {
                self.clicks.release_all(seconds(now_ns));
                self.surface.push(Surface::TakeKeys);
            } else {
                self.surface.push(Surface::ReleaseKeys);
            }
        }
        let on_toolbar = self.is_recording()
            && self
                .toolbar
                .as_ref()
                .is_some_and(|toolbar| toolbar.has_pointer(seconds(now_ns)));
        if on_toolbar != self.pointer_taken {
            self.pointer_taken = on_toolbar;
            self.out.push(Output::PointerTaken(on_toolbar));
        }
        let telling = (draws, self.drawing.pen_is_on());
        if telling != self.told {
            self.told = telling;
            self.out.push(Output::Drawing {
                active: telling.0,
                pen: telling.1,
            });
        }
    }

    /// The ink's step.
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
        Step::at(changed, moving || self.finishing.is_some(), next, now)
    }

    /// Moves the ink on to `now_ns`. Returns whether something still moves and
    /// when something at rest will change.
    fn advance(&mut self, now_ns: u64) -> (bool, Option<f64>) {
        let now = seconds(now_ns);
        let dt = ((now - self.now) as f32).clamp(0.0, MAX_STEP);
        self.now = now;
        self.sync(now_ns);
        if self.session.is_none() {
            return (false, None);
        }
        self.board.advance(now);
        self.clicks.advance(now);
        let mut moving = self.board.moving(now) | self.clicks.moving(now);
        moving |= self.keys.step(now, dt);
        let next = [
            self.board.deadline(),
            self.keys.deadline(),
            self.drawing.deadline(now_ns).map(seconds),
        ];
        (moving, next.into_iter().flatten().reduce(f64::min))
    }

    /// The toolbar's step.
    pub(super) fn step_toolbar(&mut self, now_ns: u64) -> Step {
        let now = seconds(now_ns);
        self.sync(now_ns);
        let reading = self.reading(now_ns);
        let leaves_at = |toolbar: &Toolbar| toolbar.leaves_at(&reading);
        let leaves_at = self.toolbar.as_ref().and_then(leaves_at);
        // A press that already arrived goes first: once the service lets go of
        // the recording there is nothing left to press for.
        self.overdue = if leaves_at.is_some_and(|at| now >= at) {
            self.overdue + 1
        } else {
            0
        };
        if self.overdue >= SETTLE_POLLS {
            self.expired = Some(self.news);
            self.command(Command::Expire);
        }
        let staying = |toolbar: &Toolbar| !toolbar.leaving();
        if self.toolbar.as_ref().is_some_and(staying)
            && self.raised.again().is_some_and(|at| now >= at)
        {
            self.raise_toolbar();
        }
        let face = self.face();
        let told = self.telling(now_ns);
        let news = told != self.toolbar_drew;
        self.toolbar_drew = told;
        let Some(toolbar) = &mut self.toolbar else {
            return Step::at(news, false, None, now);
        };
        let moving = toolbar.step(face, &reading, now);
        let next = [toolbar.deadline(&reading), self.raised.again()];
        let next = next.into_iter().flatten().reduce(f64::min);
        let due = self.toolbar_due.is_some_and(|due| now >= due);
        let changed = moving || self.toolbar_moved || due || news;
        self.toolbar_moved = moving;
        self.toolbar_due = next;
        if toolbar.gone() {
            self.toolbar = None;
            self.session.take_if(|session| session.finished);
            self.surface.push(Surface::HideToolbar);
            return Step::at(true, false, None, now);
        }
        Step::at(changed, moving, next, now)
    }

    fn telling(&self, now_ns: u64) -> Told {
        let session = self.session.as_ref();
        Told {
            up: self.toolbar.is_some(),
            news: self.news,
            finished: session.is_none_or(|session| session.finished),
            paused: session.is_some_and(Session::paused),
            drawing: self.drawing.active(now_ns),
            pen: self.drawing.pen_is_on(),
            tool: self.board.tool,
            color: self.board.color,
        }
    }

    /// Whether the toolbar shows something that is no longer so.
    pub(super) fn toolbar_is_behind(&self) -> bool {
        self.telling((self.now * NS) as u64) != self.toolbar_drew
    }

    fn face(&self) -> Face {
        match &self.state {
            _ if self.is_recording() => Face::Recording,
            Some(state) if matches!(state.phase, Phase::Done | Phase::Error) => {
                Face::Ended(Card::new(state))
            }
            _ => Face::Processing,
        }
    }

    pub(super) fn reading(&self, now_ns: u64) -> Reading {
        let progress = self
            .state
            .as_ref()
            .and_then(|state| state.progress.as_ref());
        let step = progress.map(|progress| progress.step.clone());
        let reading = Reading {
            drawing: self.drawing.active(now_ns),
            tool: self.board.tool,
            color: self.board.color,
            step: step
                .filter(|step| !step.is_empty())
                .unwrap_or_else(|| "Processing".to_owned()),
            fraction: progress.and_then(|progress| progress.fraction),
            can_give_up: self.state.as_ref().is_some_and(|state| {
                state.phase == Phase::Processing && state.actions.contains(&Action::Cancel)
            }),
            news_at: self
                .raised
                .since()
                .filter(|_| self.expired != Some(self.news))
                .map(|seen| seen.max(self.news_at)),
            ..Reading::default()
        };
        let Some(session) = &self.session else {
            return reading;
        };
        Reading {
            elapsed_ms: session.clock.elapsed_ms(now_ns),
            paused: session.paused(),
            can_draw: session.setup.can_draw,
            keys: session.setup.drawing_keys.clone(),
            draw_key: session.setup.draw_key.clone(),
            shows: self.shows(),
            can_change_shows: self
                .state
                .as_ref()
                .is_some_and(|state| state.actions.contains(&Action::ShowKeys)),
            screen: Some(session.area.screen[0]),
            ..reading
        }
    }

    /// Where the next pin waits to be dropped with the pen on. It keeps clear of
    /// the pins on screen, so it never blurs the number just dropped.
    fn waiting_pin(&self, reading: &Reading) -> Option<[f32; 2]> {
        let at = self.pen_at?;
        let area = self.session.as_ref()?.area.size;
        let centre = marks::pin_centre(at, area);
        let wanted =
            self.drawing.pen_is_on() && reading.tool == Tool::Pin && self.board.live().is_none();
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

    /// Where the toolbar is on the recorded output.
    #[cfg(test)]
    pub(super) fn toolbar_rect(&self) -> Option<[f32; 4]> {
        let screen = self.session.as_ref()?.area.screen;
        Some(self.toolbar.as_ref()?.rect(screen))
    }
}

impl Session {
    fn new(setup: &Setup) -> Self {
        Self {
            setup: setup.clone(),
            area: Area::new(&setup.target, setup.output),
            clock: setup.clock.clone(),
            // The session may have locked while the recording started.
            phase: if setup.clock.is_paused() {
                Phase::Paused
            } else {
                Phase::Recording
            },
            finished: false,
        }
    }

    fn paused(&self) -> bool {
        self.phase == Phase::Paused || self.clock.is_paused()
    }

    fn labels(&self) -> Place {
        Place::new(&self.setup.target, self.setup.output)
    }
}

// ─── View ────────────────────────────────────────────────────────────────────

fn paint(stage: &Stage, cx: &mut Cx<Shared>) -> Paint {
    let dark = stage.dark.unwrap_or_else(|| cx.system_dark());
    Paint::new(dark, cx.env().scale)
}

/// The surface over the whole output, which is recorded.
pub(super) fn ink_view(shared: &Shared, cx: &mut Cx<Shared>) -> El {
    let stage = shared.0.borrow();
    let root = el().key("capture").w_full().h_full().instant_changes();
    root.children(ink(&stage, paint(&stage, cx)))
}

/// Nothing once the recording is over: what was typed or drawn belongs to it,
/// and to nothing after it.
fn ink(stage: &Stage, p: Paint) -> Vec<El> {
    let Some(session) = stage.session.as_ref().filter(|session| !session.finished) else {
        return Vec::new();
    };
    let reading = stage.reading((stage.now * NS) as u64);
    vec![
        border(p, &session.area, &reading),
        recorded(stage, session, p, &reading),
    ]
}

/// The toolbar's own surface, which niri leaves out of recordings.
pub(super) fn toolbar_view(shared: &Shared, cx: &mut Cx<Shared>) -> El {
    let stage = shared.0.borrow();
    let root = el().key("toolbar").w_full().h_full().instant_changes();
    let (width, height) = cx.window_size();
    let p = paint(&stage, cx);
    cx.help_look(hover_labels(p));
    root.children(toolbar(&stage, p, [width, height]))
}

fn hover_labels(p: Paint) -> HelpLook {
    TooltipStyle::from_kit(p.k, TooltipAppearance::Compact).help_look()
}

fn toolbar(stage: &Stage, p: Paint, size: [f32; 2]) -> Option<El> {
    let toolbar = stage.toolbar.as_ref()?;
    let now = toolbar.now().unwrap_or(stage.now);
    toolbar.view(p, size, &stage.reading((now * NS) as u64), now)
}

/// Both surfaces and what is behind them, for pictures.
pub(super) fn whole_view(shared: &Shared, cx: &mut Cx<Shared>) -> El {
    let stage = shared.0.borrow();
    let p = paint(&stage, cx);
    cx.help_look(hover_labels(p));
    let (width, height) = cx.window_size();
    let area = stage.session.as_ref().map(|session| &session.area);
    let behind = stage
        .backdrop
        .map(|backdrop| backdrop_view(backdrop, area, [width, height]));
    el().key("whole")
        .w_full()
        .h_full()
        .instant_changes()
        .children(behind)
        .children(ink(&stage, p))
        .children(toolbar(&stage, p, [width, height]))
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
            .on_pointer_move_local(|shared: &mut Shared, at: PointerEvent, tx: &mut Tx| {
                if !at.pressing {
                    shared.act(|stage, now_ns| stage.pointer([at.x, at.y], now_ns));
                }
                tx.instant();
            })
            .on_drag(|shared: &mut Shared, drag: &mut Drag, tx: &mut Tx| {
                let at = [drag.x, drag.y];
                shared.act(|stage, now_ns| match drag.phase {
                    Touch::Down => stage.press(at, now_ns),
                    Touch::Move => stage.pointer(at, now_ns),
                    // Rune takes an Escape during a drag for itself, and this
                    // is all that is heard of it.
                    Touch::Up if drag.escaped() => stage.stop_drawing(now_ns),
                    Touch::Up => stage.release(at, now_ns),
                });
                tx.instant();
            })
            .on_hover_change(|shared: &mut Shared, over: bool, tx: &mut Tx| {
                if !over {
                    shared.act(Stage::left);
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
    surface
        .children(marks)
        .children(stage.clicks.view(now))
        .children(stage.keys.view(p, session.labels()))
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
fn backdrop_view(backdrop: Backdrop, area: Option<&Area>, screen: [f32; 2]) -> El {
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
    let desk = el()
        .key("backdrop")
        .pin(Some(0.0), Some(0.0), None, None)
        .size(screen[0], screen[1])
        .fill(grey(desk));
    let Some(area) = area else {
        return desk;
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
    desk.child(
        canvas(shape)
            .pin(Some(area.origin[0]), Some(area.origin[1]), None, None)
            .size(area.size[0], area.size[1])
            .fill(grey(page)),
    )
}

pub(super) fn on_key(shared: &mut Shared, event: &KeyEvent, tx: &mut Tx) -> bool {
    tx.instant();
    shared.act(|stage, now_ns| stage.key(event, tx.physical_key(), now_ns))
}

#[cfg(test)]
mod tests {
    use rune::{Env, Mods, PhysicalInput, Runtime};

    use crate::capture::analysis::INK_HOLD_MS;

    use super::super::CaptureOverlay;
    use super::super::drawing::DRAW_HOLD_NS;
    use super::super::keys::KeyLabel;
    use super::super::toolbar::SURFACE;
    use super::*;
    use crate::capture::model::{Rect, Target};
    use crate::capture::protocol::{CaptureResult, Preset, Progress};
    use std::collections::BTreeMap;

    const MS: u64 = 1_000_000;
    const START: u64 = 50_000 * MS;
    const REGION: [f64; 4] = [200.0, 100.0, 800.0, 400.0];
    const WHOLE: [f64; 4] = [0.0, 0.0, 1280.0, 720.0];

    /// A recording of `frame` on a monitor away from the origin at 150 %.
    fn recording(frame: [f64; 4]) -> Stage {
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup(frame), unheard(), Ledger::default());
        stage.presented(show);
        state(&mut stage, Phase::Recording, 0);
        rest(&mut stage, 0, 1_000);
        assert_eq!(stage.surface, [Surface::ShowToolbar]);
        stage.surface.clear();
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
            ink_hold_ms: INK_HOLD_MS,
            drawing_keys: DrawingKeys::default(),
            draw_key: "Left Alt".to_owned(),
        }
    }

    /// Steps both surfaces from `from` to `to`, milliseconds into the
    /// recording. Returns the last step of each, the ink's first.
    fn rest(stage: &mut Stage, from: u64, to: u64) -> [Step; 2] {
        let mut steps = both(stage, from);
        for ms in (from..=to).step_by(8) {
            steps = both(stage, ms);
        }
        steps
    }

    fn both(stage: &mut Stage, ms: u64) -> [Step; 2] {
        let now_ns = START + ms * MS;
        if stage.surface.contains(&Surface::ShowToolbar) {
            stage.toolbar_seen(stage.raised.asks(), now_ns);
        }
        [stage.step(now_ns), stage.step_toolbar(now_ns)]
    }

    /// Something said of a recording by the service.
    fn say(stage: &mut Stage, state: State, ms: u64) {
        stage.input(Input::State(Box::new(state)), START + ms * MS);
    }

    fn key(stage: &mut Stage, pressed: bool, ms: u64) {
        let at_ns = START + ms * MS;
        stage.input(Input::DrawKey { pressed, at_ns }, at_ns);
    }

    fn state(stage: &mut Stage, phase: Phase, ms: u64) {
        say(stage, in_phase(phase), ms);
    }

    fn in_phase(phase: Phase) -> State {
        State {
            phase,
            toolbar: !matches!(phase, Phase::Idle | Phase::Selecting),
            ..State::default()
        }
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

    /// Where the two surfaces take the pointer, as Rune tells the compositor.
    fn regions(stage: Stage) -> Vec<[f32; 4]> {
        let env = Env::new(true, 1.5);
        let mut runtime = Runtime::new(Shared::new(stage), whole_view, (1280.0, 720.0), env);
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

    fn toolbar_middle(stage: &Stage) -> [f32; 2] {
        let [x, y, w, h] = stage.toolbar_rect().unwrap();
        [x + w / 2.0, y + h / 2.0]
    }

    #[test]
    fn only_the_toolbar_takes_the_pointer_until_the_overlay_draws() {
        for frame in [REGION, WHOLE] {
            let stage = recording(frame);
            let toolbar = toolbar_middle(&stage);
            let regions = regions(stage);
            assert!(takes(&regions, toolbar));
            assert!(!takes(&regions, MIDDLE) && !takes(&regions, OUTSIDE));
        }
    }

    fn toolbar_surface(shared: &Shared) -> Runtime<Shared> {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(shared.clone(), toolbar_view, SURFACE, env);
        runtime.frame(0.0);
        runtime
    }

    /// Presses the button called `label` through Rune, on the toolbar's own
    /// surface.
    fn click_on(shared: &Shared, label: &str) {
        toolbar_surface(shared).click_by_role("button", label);
    }

    fn commands(stage: &mut Stage) -> Vec<Command> {
        let out = std::mem::take(&mut stage.out);
        out.into_iter()
            .filter_map(|output| match output {
                Output::Command { command, .. } => Some(command),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_toolbars_buttons_ask_for_what_they_say() {
        let shared = Shared::new(recording(REGION));
        for (label, command) in [
            ("Pause", Command::Pause),
            ("Stop recording", Command::Stop { meeting: false }),
        ] {
            click_on(&shared, label);
            assert_eq!(commands(&mut shared.borrow_mut()), [command]);
        }
        click_on(&shared, "Draw (Left Alt)");
        {
            let mut stage = shared.borrow_mut();
            assert!(stage.drawing.pen_is_on());
            assert_eq!(stage.surface, [Surface::TakeKeys]);
            assert!(std::mem::take(&mut stage.stir_ink));
            rest(&mut stage, 1_000, 2_000);
        }
        click_on(&shared, "Arrow (A)");
        click_on(&shared, "Yellow (2)");
        click_on(&shared, "Stop drawing (Esc)");
        let stage = shared.borrow_mut();
        assert_eq!(stage.board.tool, Tool::Arrow);
        assert_eq!(stage.board.color, InkColor::Yellow);
        assert!(!stage.drawing.pen_is_on());
    }

    /// Where every button is on the toolbar's surface, by its key.
    fn places(shared: &Shared) -> BTreeMap<String, [i32; 4]> {
        let whole = |rect: [f32; 4]| rect.map(|side| (side * 4.0).round() as i32);
        let parts = toolbar_surface(shared).elements();
        parts
            .into_iter()
            // The link's button is only words while it is being made.
            .filter(|part| part.role == "button" || part.key.as_deref() == Some("share"))
            .filter_map(|part| Some((part.key?, whole(part.rect))))
            .collect()
    }

    /// Goes through `states` and says where the buttons were from the first
    /// one on, also while things still move.
    fn same_places(mut stage: Stage, states: Vec<(&str, State)>, act: fn(&mut Stage, u64)) {
        let mut first = BTreeMap::new();
        // The last face has gone by then.
        say(&mut stage, states[0].1.clone(), 4_000);
        rest(&mut stage, 4_000, 5_000);
        let mut ms = 5_000;
        for (name, state) in states {
            say(&mut stage, state, ms);
            act(&mut stage, START + ms * MS);
            for wait in [30, 100, 900] {
                rest(&mut stage, ms, ms + wait);
                ms += wait;
                let shared = Shared::new(std::mem::take(&mut stage));
                let mut now = places(&shared);
                stage = std::mem::take(&mut *shared.borrow_mut());
                for (button, place) in &first {
                    let is_there = now.remove(button);
                    // Only the tools come and go.
                    let is_tool = |button: &String| button.starts_with(char::is_uppercase);
                    if is_there.is_some() || !is_tool(button) {
                        assert_eq!(is_there, Some(*place), "{button} while {name}");
                    }
                }
                first.extend(now);
            }
        }
    }

    /// What the user asked for: once a bar is there, nothing in it moves.
    #[test]
    fn no_button_moves_whatever_happens() {
        let recording_as = |keys: KeyDisplay, actions: &[Action], elapsed_ms: u64| State {
            keys,
            elapsed_ms,
            actions: actions.to_vec(),
            ..in_phase(Phase::Recording)
        };
        let keys = [Action::ShowKeys];
        let mut paused = recording_as(KeyDisplay::Shortcuts, &keys, 0);
        paused.phase = Phase::Paused;
        let running = vec![
            ("at rest", recording_as(KeyDisplay::Shortcuts, &keys, 0)),
            ("keys are off", recording_as(KeyDisplay::Off, &keys, 0)),
            ("typing is shown", recording_as(KeyDisplay::All, &keys, 0)),
            ("no keys", recording_as(KeyDisplay::Shortcuts, &[], 0)),
            ("paused", paused),
        ];
        let at_rest = recording(REGION);
        same_places(at_rest, running.clone(), |_, _| {});
        same_places(recording(REGION), running.clone(), |stage, now_ns| {
            stage.input(Input::Draw(None), now_ns);
        });
        same_places(recording(REGION), running, |stage, now_ns| {
            stage.bin_pressed(Click::single(now_ns));
        });
        let mut late = recording(REGION);
        rest(&mut late, 35_998_000, 35_999_000);
        let early = places(&Shared::new(recording(REGION)));
        assert_eq!(places(&Shared::new(late)), early, "after hours");

        let step = |step: &str, actions: &[Action]| State {
            progress: Some(Progress {
                step: step.to_owned(),
                fraction: None,
            }),
            actions: actions.to_vec(),
            ..in_phase(Phase::Processing)
        };
        let mut stage = recording(REGION);
        stage.finish(START + 4_000 * MS);
        let skip = [Action::Cancel];
        let steps = vec![
            ("saving", step("Saving the recording", &skip)),
            ("rendering", step("Rendering frames", &skip)),
            ("a longer step", step(&"very long ".repeat(9), &skip)),
            ("skipped", step("Transcribing", &[])),
        ];
        same_places(stage, steps, |stage, now_ns| {
            stage.bin_pressed(Click::single(now_ns));
        });

        let all = [
            Action::Copy,
            Action::Open,
            Action::OpenFolder,
            Action::Publish,
            Action::Dismiss,
        ];
        let card = |copied: bool, job: Option<(&str, &str)>, actions: &[Action]| State {
            result: Some(CaptureResult {
                copied,
                ..CaptureResult::default()
            }),
            job: job.map(|(kind, phase)| {
                let job = serde_json::json!({"kind": kind, "phase": phase, "error": "no"});
                serde_json::from_value(job).unwrap()
            }),
            actions: actions.to_vec(),
            ..in_phase(Phase::Done)
        };
        let mut stage = recording(REGION);
        stage.finish(START + 4_000 * MS);
        let busy = &all[..3];
        let cards = vec![
            (
                "handing over",
                card(false, Some(("meeting", "running")), &all[..3]),
            ),
            (
                "not handed over",
                card(false, Some(("meeting", "error")), &all),
            ),
            ("copied", card(true, None, &all)),
            ("sharing", card(true, Some(("publish", "running")), busy)),
            ("not shared", card(false, Some(("publish", "error")), &all)),
            ("shared", card(true, Some(("publish", "done")), &all)),
            ("moved away", card(true, None, &[Action::Dismiss])),
        ];
        same_places(stage, cards, |_, _| {});
    }

    /// Without a publish command there is no Share, not even while another job
    /// keeps it from being offered.
    #[test]
    fn a_card_keeps_the_slots_it_came_with() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        let tried = |phase: &str, actions: &[Action]| State {
            result: Some(CaptureResult::default()),
            job: serde_json::from_value(
                serde_json::json!({"kind": "meeting", "phase": phase, "error": "no"}),
            )
            .unwrap(),
            actions: actions.to_vec(),
            ..in_phase(Phase::Done)
        };
        let files = [Action::Copy, Action::Open, Action::OpenFolder];
        let failed = [&files[..], &[Action::Meeting, Action::Dismiss]].concat();
        let states = [
            tried("error", &failed),
            tried("running", &files),
            tried("done", &failed),
        ];
        let mut cards = Vec::new();
        for (state, ms) in states.into_iter().zip([1_000, 3_000, 5_000]) {
            say(&mut stage, state, ms);
            rest(&mut stage, ms, ms + 1_000);
            let shared = Shared::new(stage);
            let mut buttons = places(&shared);
            buttons.remove("meeting");
            cards.push(buttons);
            stage = std::mem::take(&mut *shared.borrow_mut());
        }
        assert!(cards[0].contains_key("close") && !cards[0].contains_key("share"));
        assert_eq!(cards[1], cards[0]);
        assert_eq!(cards[2], cards[0]);
    }

    #[test]
    fn every_button_says_what_it_does_over_it_and_to_a_screen_reader() {
        let mut stage = recording(REGION);
        let mut state = in_phase(Phase::Recording);
        state.actions = vec![Action::ShowKeys];
        say(&mut stage, state, 1_000);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        rest(&mut stage, 1_000, 2_000);
        let parts = toolbar_surface(&Shared::new(stage)).elements();
        let labels: Vec<_> = parts
            .into_iter()
            .filter(|part| part.role == "button")
            .map(|part| {
                assert_eq!(part.help, part.label);
                part.label.unwrap()
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Discard recording",
                "Stop drawing (Esc)",
                "Hide shortcuts",
                "Pause",
                "Stop recording",
                "Pen (Q)",
                "Numbered pin (W)",
                "Arrow (A)",
                "Rectangle (R)",
                "Red (1)",
                "Yellow (2)",
                "Green (3)",
                "Blue (4)",
                "White (5)",
            ]
        );
    }

    #[test]
    fn an_answer_that_comes_too_late_discards_nothing() {
        let mut stage = recording(REGION);
        for (asked, answered, discards) in [(1_000, 3_900, true), (5_000, 8_001, false)] {
            stage.bin_pressed(Click::single(START + asked * MS));
            assert!(commands(&mut stage).is_empty());
            // No step came between to say that the time is up.
            stage.discard_confirmed(Click::single(START + answered * MS));
            assert_eq!(commands(&mut stage) == [Command::Discard], discards);
        }
    }

    /// The pointer on one button of the toolbar's own surface.
    struct Finger {
        runtime: Runtime<Shared>,
        at: [f32; 2],
    }

    impl Finger {
        fn on(shared: &Shared, label: &str) -> Self {
            let runtime = toolbar_surface(shared);
            let button = runtime.find_by_role("button", label).unwrap();
            let [x, y, width, height] = button.rect;
            let at = [x + width / 2.0, y + height / 2.0];
            Self { runtime, at }
        }

        fn slip(&mut self, by: f32) {
            self.at[0] += by;
        }

        fn down(&mut self) {
            self.runtime.pointer_move(self.at[0], self.at[1]);
            self.runtime.pointer_down(self.at[0], self.at[1]);
        }

        fn up(&mut self) {
            self.runtime.pointer_up(self.at[0], self.at[1]);
            self.look_again();
        }

        /// What arrived is handed out, and the toolbar shows the news.
        fn look_again(&mut self) {
            self.runtime.update(|_, _| {});
            self.runtime.frame(0.016);
        }

        fn commands(&self) -> Vec<Command> {
            commands(&mut self.runtime.state.borrow_mut())
        }
    }

    /// Rune counts the presses anew when the pointer slips, and the second one
    /// can be let go of late.
    #[test]
    fn a_double_click_on_the_bin_never_discards() {
        for slip in [0.0, 5.0] {
            let shared = Shared::new(recording(REGION));
            let mut finger = Finger::on(&shared, "Discard recording");
            finger.down();
            finger.up();
            std::thread::sleep(Duration::from_millis(160));
            finger.slip(slip);
            finger.down();
            finger.look_again();
            std::thread::sleep(Duration::from_millis(370));
            finger.up();
            assert!(finger.commands().is_empty(), "{slip}");
            std::thread::sleep(Duration::from_millis(150));
            finger.down();
            finger.up();
            assert_eq!(finger.commands(), [Command::Discard], "{slip}");
        }
    }

    /// Someone else stopped the recording while the bin was held down.
    #[test]
    fn a_discard_that_is_let_go_of_after_a_stop_asks_for_no_other_thing() {
        let shared = Shared::new(recording(REGION));
        let mut finger = Finger::on(&shared, "Discard recording");
        finger.down();
        finger.up();
        std::thread::sleep(Duration::from_millis(550));
        finger.down();
        let mut processing = in_phase(Phase::Processing);
        processing.actions.push(Action::Cancel);
        say(&mut shared.borrow_mut(), processing, 1_000);
        finger.up();
        let asked = finger.commands();
        assert!(asked.iter().all(|command| *command == Command::Discard));
    }

    /// What the button shows can change while the pointer is down, or after it
    /// went down and before anyone was told.
    #[test]
    fn a_press_does_what_its_button_showed_when_the_pointer_went_down() {
        type Meanwhile = fn(&mut Stage, u64);
        let hold: Meanwhile = |stage, now| {
            let at_ns = now - 400 * MS;
            stage.input(
                Input::DrawKey {
                    pressed: true,
                    at_ns,
                },
                at_ns,
            );
        };
        let let_go: Meanwhile = |stage, at_ns| {
            stage.input(
                Input::DrawKey {
                    pressed: false,
                    at_ns,
                },
                at_ns,
            );
        };
        let pause: Meanwhile = |stage, at_ns| {
            stage.input(Input::Pause { at_ns }, at_ns);
            stage.input(Input::State(Box::new(in_phase(Phase::Paused))), at_ns);
        };
        let nothing: Meanwhile = |_, _| {};
        let cases: [(&str, Meanwhile, Meanwhile, &[Command]); 2] = [
            ("Stop drawing (Esc)", hold, let_go, &[]),
            ("Pause", nothing, pause, &[Command::Pause]),
        ];
        for (label, before, meanwhile, asked) in cases {
            for told in [true, false] {
                let shared = Shared::new(recording(REGION));
                shared.act(before);
                shared.act(Stage::step_toolbar);
                let mut finger = Finger::on(&shared, label);
                finger.down();
                if told {
                    finger.look_again();
                }
                shared.act(meanwhile);
                finger.look_again();
                finger.up();
                assert_eq!(finger.commands(), asked, "{label}, {told}");
                let stage = shared.borrow_mut();
                assert!(!stage.drawing.active(monotonic_ns()), "{label}, {told}");
            }
        }
    }

    /// Keys typed before the pointer is up again would still be in the movie.
    #[test]
    fn hiding_keys_does_not_wait_for_the_release() {
        let off = [Command::ShowKeys {
            keys: KeyDisplay::Off,
        }];
        let shown = |keys| State {
            keys,
            actions: vec![Action::ShowKeys],
            ..in_phase(Phase::Recording)
        };
        let shortcuts = (KeyDisplay::Shortcuts, "Hide shortcuts");
        for (keys, label) in [shortcuts, (KeyDisplay::All, "Stop showing typing")] {
            for outside in [false, true] {
                let mut stage = recording(REGION);
                say(&mut stage, shown(keys), 1_000);
                let shared = Shared::new(stage);
                let mut finger = Finger::on(&shared, label);
                finger.down();
                finger.look_again();
                assert_eq!(finger.commands(), off, "{label}");
                if outside {
                    finger.slip(-300.0);
                }
                finger.up();
                assert!(finger.commands().is_empty(), "{label}, {outside}");
                if outside {
                    continue;
                }
                // The second press of a double click, before and after the
                // service said that the keys are hidden.
                finger.down();
                finger.up();
                assert_eq!(finger.commands(), off, "{label}");
                say(&mut shared.borrow_mut(), shown(KeyDisplay::Off), 1_100);
                finger.look_again();
                finger.down();
                finger.up();
                assert!(finger.commands().is_empty(), "{label}");
            }
        }
    }

    #[test]
    fn showing_shortcuts_waits_for_the_release() {
        let mut stage = recording(REGION);
        let hidden = State {
            keys: KeyDisplay::Off,
            actions: vec![Action::ShowKeys],
            ..in_phase(Phase::Recording)
        };
        say(&mut stage, hidden, 1_000);
        let shared = Shared::new(stage);
        let mut finger = Finger::on(&shared, "Show shortcuts");
        finger.down();
        finger.look_again();
        assert!(finger.commands().is_empty());
        finger.up();
        let keys = KeyDisplay::Shortcuts;
        assert_eq!(finger.commands(), [Command::ShowKeys { keys }]);
    }

    /// The timer runs before the frame hands out the click.
    #[test]
    fn a_click_that_came_in_time_goes_before_the_end_of_the_cards_time() {
        let mut stage = recording(REGION);
        let shown = monotonic_ns() - 9_900 * MS;
        stage.finish(shown);
        let done = State {
            result: Some(CaptureResult::default()),
            actions: vec![Action::Publish, Action::Dismiss],
            ..in_phase(Phase::Done)
        };
        stage.input(Input::State(Box::new(done)), shown);
        stage.step_toolbar(shown);
        stage.toolbar_seen(stage.raised.asks(), shown);
        let shared = Shared::new(stage);
        let mut finger = Finger::on(&shared, "Share link");
        finger.runtime.poll = Some(|shared, _, _| shared.act(Stage::step_toolbar).changed);
        finger.down();
        std::thread::sleep(Duration::from_millis(150));
        finger.up();
        for _ in 0..5 {
            finger.look_again();
        }
        assert_eq!(finger.commands(), [Command::Publish]);
    }

    /// The press arrives when the next recording runs, and the picture under
    /// the pointer is still the last one's.
    #[test]
    fn a_press_on_the_last_toolbar_is_not_one_on_the_next() {
        let shared = Shared::new(recording(REGION));
        let mut runtime = toolbar_surface(&shared);
        let stop = runtime.find_by_role("button", "Stop recording");
        let [x, y, width, height] = stop.unwrap().rect;
        let mut click = || {
            runtime.pointer_move(x + width / 2.0, y + height / 2.0);
            runtime.pointer_down(x + width / 2.0, y + height / 2.0);
            runtime.pointer_up(x + width / 2.0, y + height / 2.0);
            runtime.frame(0.016);
        };
        click();
        let stop = Command::Stop { meeting: false };
        let asked = std::mem::take(&mut shared.borrow_mut().out);
        assert!(asked.contains(&Output::Command {
            run: 0,
            command: stop
        }));
        {
            let mut stage = shared.borrow_mut();
            stage.clear(START + 2_000 * MS);
            let show = stage.open(&setup(REGION), unheard(), Ledger::default());
            let next = State {
                run: 1,
                ..in_phase(Phase::Recording)
            };
            say(&mut stage, next, 2_000);
            stage.presented(show);
            assert_eq!(stage.toolbar.as_ref().map(Toolbar::run), Some(1));
            stage.out.clear();
        }
        click();
        assert!(commands(&mut shared.borrow_mut()).is_empty());
    }

    #[test]
    fn stop_stays_on_a_narrow_screen_and_the_tools_give_way() {
        for (screen, wanted) in [
            (
                1_280.0,
                &["Discard", "Stop showing", "Pause", "Arrow", "Red"][..],
            ),
            (640.0, &["Discard", "Stop showing", "Pause", "Arrow"]),
            (300.0, &["Discard", "Stop showing", "Pause"]),
            (150.0, &[]),
        ] {
            let mut setup = setup([0.0, 0.0, screen, 720.0]);
            setup.output.width = screen;
            setup.keys = KeyDisplay::All;
            let mut stage = Stage::new(Some(true));
            let show = stage.open(&setup, unheard(), Ledger::default());
            stage.presented(show);
            let mut state = in_phase(Phase::Recording);
            state.keys = KeyDisplay::All;
            state.actions = vec![Action::ShowKeys];
            say(&mut stage, state, 0);
            stage.input(Input::Draw(Some(true)), START);
            rest(&mut stage, 0, 2_000);
            let runtime = toolbar_surface(&Shared::new(stage));
            let edge = (screen as f32 / 2.0).min(SURFACE.0 / 2.0);
            let on_screen = |label: &str| {
                let all = runtime.elements();
                let found = all
                    .iter()
                    .find(|part| part.label.as_deref().is_some_and(|l| l.starts_with(label)));
                found.is_some_and(|part| {
                    let [x, _, width, _] = part.rect;
                    let from_middle = x - SURFACE.0 / 2.0;
                    from_middle >= -edge && from_middle + width <= edge
                })
            };
            for label in wanted.iter().chain(&["Stop recording"]) {
                assert!(on_screen(label), "{label} on {screen}");
            }
            let cut = |part: &rune::ElementInfo| {
                part.role == "button" && {
                    let [x, _, width, _] = part.rect;
                    x + width - SURFACE.0 / 2.0 > edge
                }
            };
            assert!(!runtime.elements().iter().any(cut), "cut off on {screen}");
        }
    }

    #[test]
    fn giving_up_on_the_annotation_is_offered_only_while_there_is_one() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        let mut working = in_phase(Phase::Processing);
        say(&mut stage, working.clone(), 1_000);
        rest(&mut stage, 1_000, 2_000);
        assert!(!stage.reading(START + 2_000 * MS).can_give_up);
        working.actions.push(Action::Cancel);
        say(&mut stage, working, 2_000);
        rest(&mut stage, 2_000, 3_000);
        let shared = Shared::new(stage);
        click_on(&shared, "Skip annotation, keep the movie");
        assert!(commands(&mut shared.borrow_mut()).is_empty());
        std::thread::sleep(Duration::from_millis(550));
        shared.act(Stage::step_toolbar);
        click_on(&shared, "Press again to skip");
        assert_eq!(commands(&mut shared.borrow_mut()), [Command::SkipBundle]);
    }

    #[test]
    fn the_keyboard_button_turns_shortcuts_on_and_off_and_typing_only_off() {
        use KeyDisplay::{All, Off, Shortcuts};
        for (shown, label, next) in [
            (Off, "Show shortcuts", Shortcuts),
            (Shortcuts, "Hide shortcuts", Off),
            (All, "Stop showing typing", Off),
        ] {
            let mut stage = recording(REGION);
            let mut state = in_phase(Phase::Recording);
            state.keys = shown;
            say(&mut stage, state.clone(), 1_000);
            rest(&mut stage, 1_000, 1_800);
            let reading = stage.reading(START + 1_800 * MS);
            assert!(!reading.can_change_shows, "not offered");
            state.actions.push(Action::ShowKeys);
            say(&mut stage, state, 1_800);
            rest(&mut stage, 1_800, 2_600);
            let shared = Shared::new(stage);
            click_on(&shared, label);
            let asked = commands(&mut shared.borrow_mut());
            assert_eq!(asked, [Command::ShowKeys { keys: next }]);
        }
    }

    /// The labels' left edge, the right edge of the widest one and the bottom of
    /// the lowest, on the screen.
    fn labels(frame: [f64; 4], screen: [f64; 2]) -> [f32; 3] {
        let mut setup = setup(frame);
        [setup.output.width, setup.output.height] = screen;
        let session = Session::new(&setup);
        let (area, place) = (session.area, session.labels());
        let margin = 30.0 * place.scale;
        let left = area.origin[0] + margin;
        let bottom = area.origin[1] + area.size[1] - margin - place.lift;
        assert!(place.lift >= 0.0 && bottom - 46.0 * place.scale > area.origin[1]);
        assert!(
            left + place.widest <= area.origin[0] + area.size[0],
            "inside"
        );
        [left, left + place.widest, bottom]
    }

    #[test]
    fn keys_are_at_the_bottom_left_and_clear_of_what_else_is_there() {
        let screen = [1_920.0, 1_080.0];
        let over_island = 1_080.0 - 200.0 - 8.0;
        // The whole output: beside the island, however long the text.
        let [left, right, bottom] = labels([0.0, 0.0, 1_920.0, 1_080.0], screen);
        assert_eq!((left, bottom), (40.5, 1_080.0 - 40.5));
        assert_eq!(right, 960.0 - 220.0 - 8.0);
        // Too narrow for that, so over it.
        let [_, _, bottom] = labels([700.0, 500.0, 500.0, 580.0], screen);
        assert!((bottom - over_island).abs() < 0.01, "{bottom}");
        // Under the tools only.
        let [left, _, bottom] = labels([1_200.0, 500.0, 500.0, 580.0], screen);
        assert!(left > 1_180.0 && (bottom - (1_080.0 - 68.0 - 8.0)).abs() < 0.01);
        // Clear of everything: on the right, and higher up.
        let [_, right, bottom] = labels([1_400.0, 500.0, 500.0, 580.0], screen);
        assert!(bottom > 1_050.0 && right > 1_690.0);
        let [_, right, bottom] = labels([700.0, 100.0, 500.0, 580.0], screen);
        assert!(bottom > 650.0 && right > 1_000.0);
        // Short: one label still stays inside.
        labels([700.0, 960.0, 500.0, 120.0], screen);
    }

    /// Turning shortcuts off takes nothing away at once, and the labels keep
    /// their place in the movie whatever is shown.
    #[test]
    fn labels_that_are_up_fade_as_usual_when_shortcuts_are_turned_off() {
        let mut stage = recording(WHOLE);
        let label = |id| {
            Input::Key(KeyLabel {
                id,
                text: "Ctrl+K".into(),
                count: 1,
            })
        };
        stage.input(label(1), START + 1_000 * MS);
        rest(&mut stage, 1_000, 1_200);
        let place = |stage: &Stage| stage.session.as_ref().unwrap().labels();
        let before = place(&stage);
        let mut state = in_phase(Phase::Recording);
        state.keys = KeyDisplay::Off;
        say(&mut stage, state.clone(), 1_200);
        rest(&mut stage, 1_200, 2_000);
        assert!(stage.keys.deadline().is_some(), "still up");
        rest(&mut stage, 2_000, 4_000);
        assert!(stage.keys.deadline().is_none());
        assert_eq!(place(&stage), before);
        state.keys = KeyDisplay::Shortcuts;
        say(&mut stage, state, 4_000);
        stage.input(label(2), START + 4_100 * MS);
        assert!(stage.keys.deadline().is_some());
    }

    /// What the pointer does on the toolbar is kept out of the session. Keys
    /// are not, and drawing is told apart from it.
    #[test]
    fn a_pointer_on_the_toolbar_is_not_the_apps_until_it_is_parked_there() {
        let mut stage = recording(REGION);
        let told = |stage: &mut Stage| {
            let out = std::mem::take(&mut stage.out);
            out.into_iter()
                .filter_map(|output| match output {
                    Output::PointerTaken(taken) => Some(taken),
                    Output::Drawing { .. } => panic!("the keyboard went with it"),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        stage.hover_toolbar(true, START + 1_000 * MS);
        assert_eq!(told(&mut stage), [true]);
        assert!(stage.surface.is_empty(), "the keyboard stays the app's");
        rest(&mut stage, 1_000, 2_400);
        assert!(told(&mut stage).is_empty());
        rest(&mut stage, 2_400, 2_600);
        assert_eq!(told(&mut stage), [false], "parked");
        stage.pointer_on_toolbar(START + 3_000 * MS);
        assert_eq!(told(&mut stage), [true]);
        stage.hover_toolbar(false, START + 3_100 * MS);
        assert_eq!(told(&mut stage), [false]);
        stage.hover_toolbar(true, START + 3_200 * MS);
        stage.open(&setup(REGION), unheard(), Ledger::default());
        assert_eq!(told(&mut stage), [true, false], "not left for the next one");
    }

    #[test]
    fn a_card_waits_for_the_pointer_and_for_a_moment_after_it() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 5_000);
        stage.hover_toolbar(true, START + 5_000 * MS);
        rest(&mut stage, 5_000, 30_000);
        assert!(stage.toolbar.is_some());
        stage.hover_toolbar(false, START + 30_000 * MS);
        rest(&mut stage, 30_000, 31_900);
        assert!(commands(&mut stage).is_empty(), "it may have slipped off");
        rest(&mut stage, 31_900, 33_000);
        assert_eq!(commands(&mut stage), [Command::Expire]);
    }

    /// The service knows of a job that began just before the time was up.
    #[test]
    fn a_card_whose_time_is_up_goes_only_when_the_service_agrees() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 11_200);
        assert_eq!(commands(&mut stage), [Command::Expire]);
        let sharing = |phase: &str| State {
            job: serde_json::from_value(serde_json::json!({"kind": "publish", "phase": phase}))
                .unwrap(),
            ..in_phase(Phase::Done)
        };
        say(&mut stage, sharing("running"), 11_250);
        rest(&mut stage, 11_250, 30_000);
        say(&mut stage, sharing("done"), 30_000);
        rest(&mut stage, 30_000, 39_900);
        assert!(stage.toolbar.is_some() && commands(&mut stage).is_empty());
        rest(&mut stage, 39_900, 45_000);
        assert_eq!(commands(&mut stage), [Command::Expire], "asked once");
    }

    #[test]
    fn a_toolbar_that_is_lost_comes_back_on_its_own() {
        let mut stage = recording(REGION);
        stage.hover_toolbar(true, START + 1_000 * MS);
        let ask = stage.raised.asks();
        assert!(!stage.toolbar_lost(ask, START + 1_100 * MS));
        assert_eq!(stage.out.last(), Some(&Output::PointerTaken(false)));
        let step = stage.step_toolbar(START + 1_100 * MS);
        assert_eq!(stage.surface, [Surface::ShowToolbar]);
        assert!(step.wake.is_some());
        // Told twice of the same loss.
        assert!(!stage.toolbar_lost(ask, START + 1_110 * MS));
        stage.surface.clear();
        stage.step_toolbar(START + 1_200 * MS);
        assert!(stage.surface.is_empty());
    }

    /// It would be gone, and its result dismissed, before anyone saw it.
    #[test]
    fn a_card_counts_its_seconds_from_when_it_is_seen() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 2_000);
        stage.displays_changed(true, START + 2_000 * MS);
        for ms in (2_000..30_000).step_by(100) {
            stage.step_toolbar(START + ms * MS);
        }
        assert!(commands(&mut stage).is_empty(), "nobody saw it");
        stage.toolbar_seen(stage.raised.asks(), START + 30_000 * MS);
        for ms in (30_000..39_900).step_by(100) {
            stage.step_toolbar(START + ms * MS);
        }
        assert!(commands(&mut stage).is_empty());
        for ms in 40_100..40_110 {
            stage.step_toolbar(START + ms * MS);
        }
        assert_eq!(commands(&mut stage), [Command::Expire]);
    }

    /// Until something changes, and a new phase is such a thing.
    #[test]
    fn a_toolbar_that_never_comes_up_is_given_up_on() {
        let mut stage = recording(REGION);
        let fail = |stage: &mut Stage, from: u64| {
            stage.surface.clear();
            for ms in (from..from + 5_000).step_by(50) {
                stage.toolbar_lost(stage.raised.asks(), START + ms * MS);
                stage.step_toolbar(START + ms * MS);
            }
            let shows = |request: &&Surface| **request == Surface::ShowToolbar;
            stage.surface.iter().filter(shows).count()
        };
        assert_eq!(fail(&mut stage, 1_000), 3);
        assert_eq!(fail(&mut stage, 6_000), 0);
        state(&mut stage, Phase::Paused, 11_000);
        assert!(fail(&mut stage, 11_000) > 0);
        stage.displays_changed(false, START + 16_000 * MS);
        assert!(fail(&mut stage, 16_000) > 0);
    }

    #[test]
    fn closing_the_card_dismisses_it_once() {
        let mut stage = recording(REGION);
        stage.finish(START + 1_000 * MS);
        let mut done = in_phase(Phase::Done);
        done.actions.push(Action::Dismiss);
        say(&mut stage, done, 1_000);
        rest(&mut stage, 1_000, 2_000);
        let shared = Shared::new(stage);
        click_on(&shared, "Close");
        let mut stage = shared.borrow_mut();
        rest(&mut stage, 2_000, 2_080);
        // News from before the service heard of it does not bring it back.
        state(&mut stage, Phase::Done, 2_090);
        rest(&mut stage, 2_090, 2_100);
        state(&mut stage, Phase::Idle, 2_100);
        rest(&mut stage, 2_100, 15_000);
        assert_eq!(commands(&mut stage), [Command::Dismiss]);
        assert_eq!(stage.surface.last(), Some(&Surface::HideToolbar));
    }

    #[test]
    fn the_pen_takes_the_recorded_area_and_leaves_the_rest() {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        rest(&mut stage, 1_000, 2_000);
        let toolbar = toolbar_middle(&stage);
        let regions = regions(stage);
        assert!(takes(&regions, MIDDLE) && takes(&regions, toolbar));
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
            let keys = stage
                .surface
                .iter()
                .filter(|request| asked.contains(request));
            assert!(keys.eq(&asked), "exit {index}: {:?}", stage.surface);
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
                stage.draw_pressed(Click::single(START + 1_000 * MS));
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
    fn ink_stays_for_as_long_as_the_settings_say() {
        for (hold, there) in [(INK_HOLD_MS, false), (3_000, true)] {
            let mut stage = Stage::new(Some(true));
            let setup = Setup {
                ink_hold_ms: hold,
                ..setup(REGION)
            };
            let show = stage.open(&setup, unheard(), Ledger::default());
            stage.presented(show);
            state(&mut stage, Phase::Recording, 0);
            stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
            stage.press([100.0, 100.0], START + 1_100 * MS);
            glide(&mut stage, [100.0, 100.0], [300.0, 100.0], 1_100);
            stage.release([300.0, 100.0], START + 1_300 * MS);
            rest(&mut stage, 1_300, 3_500);
            let shown = stage
                .board
                .visible(stage.now)
                .any(|(_, opacity)| opacity == 1.0);
            assert_eq!(shown, there, "{hold}");
            rest(&mut stage, 3_500, 5_500);
            assert_eq!(stage.board.visible(stage.now).count(), 0, "{hold}");
        }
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
        use DrawingAction::{Clear, Color, Tool as Pick, Undo};
        let keys = DrawingKeys::default();
        for (text, ctrl, wanted) in [
            ("q", false, Some(Pick(Tool::Pen))),
            ("Q", true, Some(Pick(Tool::Pen))),
            ("w", true, Some(Pick(Tool::Pin))),
            ("a", false, Some(Pick(Tool::Arrow))),
            ("r", false, Some(Pick(Tool::Rectangle))),
            ("5", true, Some(Color(InkColor::White))),
            ("6", false, None),
            ("p", false, None),
            ("c", false, Some(Clear)),
            ("z", true, Some(Undo)),
            ("z", false, Some(Undo)),
        ] {
            let wanted = wanted.map(KeyCommand::Do);
            assert_eq!(
                key_command(&typed(text, ctrl), None, &keys),
                wanted,
                "{text}"
            );
        }
        let chord = KeyEvent {
            key: Key::Command('z'),
            mods: typed("", true).mods,
        };
        assert_eq!(key_command(&chord, None, &keys), Some(KeyCommand::Do(Undo)));
    }

    #[test]
    fn the_keys_in_the_settings_replace_the_usual_ones() {
        let mut setup = setup(REGION);
        setup.drawing_keys.arrow = 'e';
        setup.drawing_keys.undo = 'u';
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup, unheard(), Ledger::default());
        stage.presented(show);
        stage.input(Input::Draw(Some(true)), START + 1_000 * MS);
        rest(&mut stage, 1_000, 2_000);
        let mut press = |text: &str, ctrl: bool| {
            stage.key(&typed(text, ctrl), None, START + 2_000 * MS);
            stage.board.tool
        };
        assert_eq!(press("a", false), Tool::Pen, "no longer a drawing key");
        assert_eq!(press("e", false), Tool::Arrow);
        stage.press([0.0, 0.0], START + 2_100 * MS);
        glide(&mut stage, [0.0, 0.0], [90.0, 90.0], 2_100);
        stage.release([90.0, 90.0], START + 2_301 * MS);
        stage.key(&typed("u", true), None, START + 2_400 * MS);
        assert!(stage.finish(START + 2_500 * MS).is_empty(), "undone");
    }

    /// Rune's own way in, with Left Alt down as when it is the draw key.
    #[test]
    fn letters_reach_the_drawing_with_alt_held() {
        let mut runtime = drawing_with_the_pen();
        let alt = Mods {
            alt: true,
            ..Mods::NONE
        };
        let mut press = |key: PhysicalKeyCode, text: &str| {
            let physical = PhysicalInput::Key {
                key,
                mods: alt,
                pressed: true,
                repeat: false,
                text: Some(text.to_owned()),
                consumed_mods: Mods::NONE,
            };
            let logical = KeyEvent {
                key: Key::Text(text.to_owned()),
                mods: alt,
            };
            runtime.physical_key_input(physical, logical, None);
            runtime.frame(0.016);
            let stage = runtime.state.borrow_mut();
            (stage.board.tool, stage.board.color)
        };
        assert_eq!(press(PhysicalKeyCode::KeyR, "r").0, Tool::Rectangle);
        assert_eq!(press(PhysicalKeyCode::KeyW, "w").0, Tool::Pin);
        assert_eq!(press(PhysicalKeyCode::Digit4, "4").1, InkColor::Blue);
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
        let [x, y] = toolbar_middle(&stage);
        let on = (2560.0 + f64::from(x), 180.0 + f64::from(y));
        assert!(!button(&mut stage, true, on, 1_000), "on the toolbar");
        assert!(button(&mut stage, true, (3000.0, 400.0), 1_100));

        // Something at the screen's edge can have moved the toolbar up.
        stage.hover_toolbar(true, START + 1_200 * MS);
        assert!(!button(&mut stage, true, (3000.0, 700.0), 1_200));
    }

    #[test]
    fn nothing_repaints_while_nothing_moves() {
        let mut stage = recording(WHOLE);
        let [ink, _] = rest(&mut stage, 1_000, 3_000);
        let still = Step {
            changed: false,
            wake: None,
        };
        assert_eq!(ink, still, "nothing recorded ticks");
        let wander = Input::Pointer((3000.0, 400.0));
        assert!(!stage.input(wander, START + 3_000 * MS));
        let second = State {
            elapsed_ms: 3_000,
            ..in_phase(Phase::Recording)
        };
        let second = Input::State(Box::new(second));
        assert!(!stage.input(second, START + 3_000 * MS), "only the time");

        let changes = (0..500)
            .filter(|k| both(&mut stage, 3_004 + k * 8)[1].changed)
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
        assert_eq!(stage.surface, [Surface::Hide], "nothing left to record");
        let done = |copied| State {
            result: Some(CaptureResult {
                copied,
                ..CaptureResult::default()
            }),
            ..in_phase(Phase::Done)
        };
        say(&mut stage, done(false), 1_200);
        rest(&mut stage, 1_200, 9_000);
        assert!(commands(&mut stage).is_empty(), "news starts it anew");
        say(&mut stage, done(true), 9_000);
        rest(&mut stage, 9_000, 18_900);
        assert!(stage.toolbar_rect().is_some() && commands(&mut stage).is_empty());
        rest(&mut stage, 18_900, 20_000);
        assert_eq!(commands(&mut stage), [Command::Expire]);
        state(&mut stage, Phase::Idle, 20_000);
        let [_, step] = rest(&mut stage, 20_000, 21_000);
        assert!(stage.toolbar_rect().is_none());
        assert_eq!(stage.surface, [Surface::Hide, Surface::HideToolbar]);
        assert_eq!(step.wake, None);
        assert!(stage.board.strokes().is_empty());
    }

    // Findings of the review of 8b934b270.

    /// The stage under Rune, with the host's poll and keys but no surface.
    fn hosted(stage: Stage) -> Runtime<Shared> {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(Shared::new(stage), ink_view, (1280.0, 720.0), env);
        runtime.on_key = Some(on_key);
        runtime.poll = Some(|shared, _, tx| {
            let step = shared.act(Stage::step);
            if let Some(wake) = step.wake {
                tx.wake_after(wake);
            }
            step.changed
        });
        runtime.frame(0.0);
        runtime
    }

    fn drawing_with_the_pen() -> Runtime<Shared> {
        let mut stage = recording(REGION);
        stage.input(Input::Draw(Some(true)), monotonic_ns());
        hosted(stage)
    }

    fn drag(runtime: &mut Runtime<Shared>, from: [f32; 2], to: [f32; 2]) {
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

    fn press_escape(runtime: &mut Runtime<Shared>) {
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
            runtime.state.borrow_mut().set_tool(tool);
            runtime.frame(0.016);
            drag(&mut runtime, [300.0, 200.0], [600.0, 300.0]);
            assert!(
                runtime.state.borrow_mut().board.live().is_some(),
                "{tool:?}"
            );
            press_escape(&mut runtime);
            assert!(
                !runtime.state.borrow_mut().drawing.active(monotonic_ns()),
                "{tool:?}"
            );
            assert_eq!(
                runtime.state.borrow_mut().surface.last(),
                Some(&Surface::ReleaseKeys)
            );
            assert!(!takes(runtime.hit_regions(), MIDDLE), "{tool:?}");
            runtime.pointer_up(600.0, 300.0);
            runtime.frame(0.016);
            assert!(
                !runtime.state.borrow_mut().drawing.active(monotonic_ns()),
                "{tool:?}"
            );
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
                at_ns: monotonic_ns() - 2 * DRAW_HOLD_NS,
            },
            monotonic_ns(),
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
        let strokes = runtime.state.borrow_mut().finish(monotonic_ns());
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
        runtime
            .state
            .borrow_mut()
            .finish_settled(reply, monotonic_ns());
        for _ in 0..6 {
            runtime.frame(0.016);
        }
        let strokes = strokes.try_recv().unwrap();
        assert_eq!(strokes.len(), 2);
        let last = strokes[0].points[strokes[0].points.len() - 1];
        assert!((last.x - 0.625).abs() < 1e-3, "cut short at {}", last.x);
        assert!(!runtime.state.borrow_mut().drawing.active(monotonic_ns()));
    }

    /// The service publishes the new state before it asks for the strokes.
    #[test]
    fn the_processing_state_does_not_cut_the_last_stroke_either() {
        let mut runtime = drawing_with_the_pen();
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_move(700.0, 200.0);
        runtime.pointer_up(700.0, 200.0);
        let processing = in_phase(Phase::Processing);
        runtime
            .state
            .borrow_mut()
            .input(Input::State(Box::new(processing)), monotonic_ns());
        for _ in 0..6 {
            runtime.frame(0.016);
        }
        let strokes = runtime.state.borrow_mut().finish(monotonic_ns());
        let last = strokes[0].points[strokes[0].points.len() - 1];
        assert!((last.x - 0.625).abs() < 1e-3, "cut short at {}", last.x);
    }

    #[test]
    fn letters_and_digits_work_where_the_layout_types_something_else() {
        let mut keys = DrawingKeys::default();
        let alt_gr = |keys: &DrawingKeys, typed_as: &str, key: PhysicalKeyCode| {
            key_command(&typed(typed_as, false), Some(key), keys)
        };
        let tool = |tool| Some(KeyCommand::Do(DrawingAction::Tool(tool)));
        assert_eq!(alt_gr(&keys, "ä", PhysicalKeyCode::KeyQ), tool(Tool::Pen));
        let yellow = DrawingAction::Color(InkColor::Yellow);
        assert_eq!(
            alt_gr(&keys, "²", PhysicalKeyCode::Digit2),
            Some(KeyCommand::Do(yellow))
        );
        // On AZERTY the key where Q sits types A, and means A.
        assert_eq!(alt_gr(&keys, "a", PhysicalKeyCode::KeyQ), tool(Tool::Arrow));
        // On Dvorak the key where R sits types P, and means P.
        assert_eq!(alt_gr(&keys, "p", PhysicalKeyCode::KeyR), None);
        // Any letter can be a drawing key.
        keys.pin = 'j';
        assert_eq!(alt_gr(&keys, "ĳ", PhysicalKeyCode::KeyJ), tool(Tool::Pin));
        assert_eq!(alt_gr(&keys, "ß", PhysicalKeyCode::KeyS), None);
    }

    #[test]
    fn an_overlay_shown_during_a_pause_opens_paused() {
        let mut setup = setup(REGION);
        setup.clock.pause(START + 500 * MS);
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup, unheard(), Ledger::default());
        stage.presented(show);
        state(&mut stage, Phase::Paused, 1_000);
        rest(&mut stage, 1_000, 2_000);
        let reading = stage.reading(START + 2_000 * MS);
        assert!(reading.paused);
        assert_eq!(reading.elapsed_ms, 500);
        stage.input(Input::Draw(Some(true)), START + 2_000 * MS);
        assert!(!stage.drawing.active(START + 2_000 * MS));
        assert!(!button(&mut stage, true, (3000.0, 400.0), 2_000));
        stage.resume_pressed(Click::single(START + 2_000 * MS));
        assert_eq!(commands(&mut stage), [Command::Resume]);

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
        let mut runtime = Runtime::new(Shared::new(stage), whole_view, (1280.0, 720.0), env);
        let mut act = Some(act);
        let (mut run, mut most) = (0, 0);
        let mut drawn = String::new();
        for tick in 0..480 {
            let now = START + tick * TICK;
            if tick == 240
                && let Some(act) = act.take()
            {
                act(&mut runtime.state.borrow_mut(), now);
            }
            let changed = {
                let mut stage = runtime.state.borrow_mut();
                stage.step(now).changed | stage.step_toolbar(now).changed
            };
            if !changed {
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
            ("left click", REGION, click(Button::Left)),
            ("right click", REGION, click(Button::Right)),
            (
                "discard",
                WHOLE,
                Box::new(|stage, now| stage.bin_pressed(Click::single(now))),
            ),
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
        assert!(stage.toolbar_rect().is_none());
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
        assert!(stage.toolbar_rect().is_none(), "no ending and no fade");
        assert_eq!(stage.finish(START + 1_500 * MS).len(), 1);
        let off = Output::Drawing {
            active: false,
            pen: false,
        };
        assert_eq!(stage.out.last(), Some(&off));
        assert_eq!(
            stage.surface[stage.surface.len() - 2..],
            [Surface::Hide, Surface::HideToolbar]
        );
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(Shared::new(stage), whole_view, (1280.0, 720.0), env);
        runtime.frame(0.016);
        assert!(runtime.instances().is_empty());
        assert!(runtime.hit_regions().is_empty());
    }

    #[test]
    fn a_clear_during_an_ending_takes_the_message_away() {
        let mut stage = recording(REGION);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 1_500);
        assert!(stage.toolbar_rect().is_some());
        stage.clear(START + 1_500 * MS);
        assert!(stage.toolbar_rect().is_none());
        // Nothing is left that could still be waiting to hide the next show,
        // or to dismiss it.
        stage.surface.clear();
        let show = stage.open(&setup(REGION), unheard(), Ledger::default());
        stage.presented(show);
        state(&mut stage, Phase::Recording, 1_600);
        rest(&mut stage, 1_600, 20_000);
        assert!(stage.toolbar_rect().is_some());
        assert_eq!(stage.surface, [Surface::ShowToolbar]);
        assert!(commands(&mut stage).is_empty());
    }

    // Findings of the review of 434df0823.

    fn ending(phase: Phase) -> Input {
        Input::State(Box::new(in_phase(phase)))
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
    fn a_recording_hidden_before_its_first_frame_leaves_no_toolbar_to_fade() {
        for input in [Input::Hide, ending(Phase::Idle)] {
            let mut stage = Stage::new(None);
            stage.open(&setup(REGION), unheard(), Ledger::default());
            rest(&mut stage, 0, 200);
            stage.input(input, START + 200 * MS);
            assert!(stage.toolbar_rect().is_none());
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
                    assert!(stage.toolbar_rect().is_none(), "still recording");
                }
                stage.input(ending(Phase::Processing), START + 220 * MS);
                stage.finish(START + 230 * MS);
                let last = stage.surface.last();
                assert_eq!(last, Some(&Surface::ShowToolbar), "{phase:?}");
                rest(&mut stage, 230, 600);
                stage.input(ending(phase), START + 600 * MS);
                rest(&mut stage, 600, 1_600);
                assert!(stage.toolbar.is_some(), "{phase:?}");
                stage.presented(show);
                assert!(matches!(told.try_recv(), Ok(Err(_))));
                assert!(told.try_recv().is_err());

                rest(&mut stage, 1_600, 12_000);
                assert_eq!(commands(&mut stage), [Command::Expire]);
                state(&mut stage, Phase::Idle, 12_000);
                rest(&mut stage, 12_000, 13_000);
                assert!(stage.toolbar.is_none());
                assert_eq!(stage.surface.last(), Some(&Surface::HideToolbar));
            }
        }
    }

    /// A start that fails has no overlay, and nothing else on screen says why.
    #[test]
    fn a_start_that_failed_shows_its_error_even_right_after_a_card() {
        let mut stage = recording(REGION);
        state(&mut stage, Phase::Done, 1_000);
        rest(&mut stage, 1_000, 2_000);
        state(&mut stage, Phase::Selecting, 2_000);
        rest(&mut stage, 2_000, 2_040);
        stage.surface.clear();
        let error = State {
            output: "DP-2".into(),
            error: Some("There is no monitor called DP-2.".into()),
            ..in_phase(Phase::Error)
        };
        say(&mut stage, error, 2_050);
        rest(&mut stage, 2_050, 3_000);
        assert_eq!(stage.surface, [Surface::ShowToolbar]);
        assert_eq!(stage.shown_on, "DP-2");
        assert!(matches!(stage.face(), Face::Ended(card) if card.failed()));
    }

    fn meeting(phase: Phase, toolbar: bool) -> State {
        State {
            preset: Preset::Meeting,
            toolbar,
            ..in_phase(phase)
        }
    }

    /// It is paused and stopped from elsewhere, and its card would only be in
    /// the way.
    #[test]
    fn a_meeting_shows_its_border_and_nothing_else() {
        let mut stage = Stage::new(Some(true));
        let (opened, told) = listener();
        say(&mut stage, meeting(Phase::Recording, false), 0);
        let mut setup = setup(REGION);
        setup.can_draw = false;
        let show = stage.open(&setup, opened, Ledger::default());
        rest(&mut stage, 0, 100);
        stage.presented(show);
        assert_eq!(told.try_recv(), Ok(Ok(())));
        for (phase, ms) in [(Phase::Recording, 100), (Phase::Paused, 1_000)] {
            say(&mut stage, meeting(phase, false), ms);
            rest(&mut stage, ms, ms + 800);
            assert!(stage.toolbar.is_none(), "{phase:?}");
        }
        assert!(stage.is_recording(), "the border is up");
        stage.finish(START + 2_000 * MS);
        for (phase, ms) in [(Phase::Processing, 2_000), (Phase::Done, 3_000)] {
            say(&mut stage, meeting(phase, false), ms);
            rest(&mut stage, ms, ms + 900);
        }
        assert_eq!(stage.surface, [Surface::Hide]);
        // Nobody closed a card, so nothing is dismissed for the user.
        rest(&mut stage, 4_000, 16_000);
        assert!(commands(&mut stage).is_empty());

        stage.clear(START + 16_000 * MS);
        say(&mut stage, in_phase(Phase::Recording), 16_100);
        assert!(stage.toolbar.is_none(), "the next one's ink is not up yet");
        let show = stage.open(&self::setup(REGION), unheard(), Ledger::default());
        stage.presented(show);
        assert!(stage.toolbar.is_some());
    }

    #[test]
    fn a_meetings_card_comes_up_when_it_was_not_handed_over() {
        let mut stage = Stage::new(Some(true));
        let show = stage.open(&setup(REGION), unheard(), Ledger::default());
        stage.presented(show);
        say(&mut stage, meeting(Phase::Recording, false), 0);
        stage.finish(START + 1_000 * MS);
        say(&mut stage, meeting(Phase::Processing, false), 1_000);
        let job = |phase: &str| {
            let job = serde_json::json!({"kind": "meeting", "phase": phase});
            Some(serde_json::from_value(job).unwrap())
        };
        let running = State {
            job: job("running"),
            ..meeting(Phase::Done, false)
        };
        say(&mut stage, running.clone(), 1_500);
        rest(&mut stage, 1_500, 5_000);
        assert!(stage.toolbar.is_none());

        let failed = State {
            job: job("error"),
            actions: vec![Action::Meeting, Action::Dismiss],
            ..meeting(Phase::Done, true)
        };
        say(&mut stage, failed, 5_000);
        assert_eq!(stage.surface, [Surface::Hide, Surface::ShowToolbar]);
        rest(&mut stage, 5_000, 30_000);
        assert!(commands(&mut stage).is_empty(), "it waits for the user");
        let shared = Shared::new(stage);
        click_on(&shared, "Try again");
        let mut stage = shared.borrow_mut();
        assert_eq!(commands(&mut stage), [Command::Meeting]);
        // It goes while that runs, and is not dismissed.
        say(&mut stage, running, 30_000);
        rest(&mut stage, 30_000, 32_000);
        assert!(stage.toolbar.is_none() && commands(&mut stage).is_empty());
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

    fn overlay_of(handle: rune::OverlayHandle<Shared>, shared: &Shared) -> CaptureOverlay {
        CaptureOverlay {
            handle,
            toolbar: rune::OverlayHandle::pending().1,
            ledger: Arc::new(Mutex::new(Arc::clone(&shared.borrow_mut().ledger))),
            installed: std::time::Instant::now(),
        }
    }

    /// The UI hangs with the button's release waiting, for longer than any
    /// impatience in `finish`, and then handles everything in one go.
    #[test]
    fn a_stalled_ui_still_gives_the_last_stroke_whole() {
        let (shared, handle) = rune::OverlayHandle::<Shared>::pending();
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
        let (_shared, handle) = rune::OverlayHandle::<Shared>::pending();
        let mut runtime = drawing_with_the_pen();
        let overlay = overlay_of(handle, &runtime.state);
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_up(500.0, 200.0);
        runtime.frame(0.016);
        assert_eq!(runtime.state.borrow_mut().board.strokes().len(), 1);
        assert_eq!(
            overlay.finish(),
            Some(runtime.state.borrow_mut().board.strokes())
        );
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
        assert!(stage.toolbar_rect().is_some());
        assert!(!stage.surface.contains(&Surface::Hide));
    }

    /// The UI hangs before it has even begun the second recording.
    #[test]
    fn a_stalled_ui_never_gives_one_recording_anothers_ink() {
        let (_shared, handle) = rune::OverlayHandle::<Shared>::pending();
        let mut runtime = drawing_with_the_pen();
        let overlay = overlay_of(handle, &runtime.state);
        drag(&mut runtime, [300.0, 200.0], [500.0, 200.0]);
        runtime.pointer_up(500.0, 200.0);
        runtime.frame(0.016);
        assert_eq!(runtime.state.borrow_mut().board.strokes().len(), 1);
        overlay.show(setup(REGION), |_| {});
        assert_eq!(overlay.finish(), Some(Vec::new()));
    }

    fn picture(stage: Stage) -> String {
        let env = Env::new(true, 1.0);
        let mut runtime = Runtime::new(Shared::new(stage), whole_view, (1280.0, 720.0), env);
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
                    // The toolbar has turned by then, and a label would still
                    // be up.
                    rest(&mut stage, 216, 1_600);
                    assert!(stage.toolbar.is_some(), "{name}, {phase:?}");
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
