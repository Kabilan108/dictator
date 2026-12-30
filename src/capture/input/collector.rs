//! Runs the input sources of one recording and turns what they saw into the
//! bundle's events.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::{CursorSample, Event, Target, WindowEntry, WindowSnapshot};
use crate::capture::protocol::KeyDisplay;

use super::cursor::{self, Asker, News, OnNews, Signal};
use super::devices::{self, Batch, Devices, Input};
use super::display::{KeyItem, KeyLog};
use super::keymap::Keymap;
use super::keys::{
    Decided, DrawKey, KeyInput, Keys, Motion, RepeatRate, Shortcuts, Typing, Witness,
};
use super::live::{Cutoff, KeyGate, Live, LiveFeed, MARGIN_NS, PointerPosition, Readable};
use super::log::Log;
use super::niri::{self, Change, Desktop, Follower};
use super::pointer::PointerLog;
use super::settings::{self, InputSettings};
use super::socket::Deadline;
use super::space::{TargetSpace, overlap_fraction};

/// How long starting may take altogether, whatever does not answer.
const START_TIMEOUT: Duration = Duration::from_secs(4);
/// Held this long, the draw key draws; the overlay goes by the same time.
const DRAW_HOLD_NS: u64 = 250_000_000;
/// A pause may be told of this late, and take back what came after it.
const WITHDRAWABLE_NS: u64 = 500_000_000;
/// How long after a key libinput ignores a touchpad with `dwt`.
const TYPING_NS: u64 = 500_000_000;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub target: Target,
    pub keys: KeyDisplay,
    pub draw_key: DrawKey,
    /// Start as in a pause: nothing is kept or reported until `resume`.
    pub paused: bool,
}

/// What a recording's inputs did, in capture time and fractions of the target.
#[derive(Clone, Default, PartialEq)]
pub struct Collected {
    /// In order of time.
    pub events: Vec<Event>,
    pub cursor: Vec<CursorSample>,
    pub windows: Vec<WindowSnapshot>,
}

/// Open since some moment, or closed. Only what happened clearly after that
/// moment passes, however late it is read.
#[derive(Clone, Copy, Default)]
struct Gate(Option<u64>);

impl Gate {
    fn admits(self, at_ns: u64) -> bool {
        self.0.is_some_and(|since| at_ns >= since + MARGIN_NS)
    }
}

/// The draw key while it is down.
struct DrawHold {
    device: u32,
    since_ns: u64,
    cancelled: bool,
}

/// What waits for its margin to pass, with when it happened.
#[derive(Clone, Copy)]
enum Waiting {
    Input(Input),
    Pointer(Option<PointerPosition>),
}

/// What the keymap makes impossible.
enum KeysOff {
    /// It is not known, and this is why.
    Unknown(String),
    DrawKeyTypes,
}

/// Everything recorded and published passes through here, under one lock and
/// behind the gates.
struct Core {
    target: Target,
    space: Option<TargetSpace>,
    /// Wakes the thread that hands out what waits.
    wake: Arc<Signal>,
    waiting: Vec<(u64, Waiting)>,
    /// niri's newest keymap, or why it is not known, until the thread that
    /// reads devices has judged it.
    announced: Option<Result<String, String>>,
    /// Open since niri has the keymap it has. A key from before that meant
    /// something else.
    keymap: Gate,
    /// The newest question the compositor has answered.
    answered: u64,
    /// That can pass: a program that types brings its own keymap for as long
    /// as it does.
    keys_off: Option<KeysOff>,
    /// niri may hear a keyboard that is not read here.
    unseen: bool,
    readable: Readable,
    display: KeyDisplay,
    /// Has `display` as well, and can be shut ahead of a change.
    keys: KeyGate,
    /// Whether keys were to be shown at any time, for what the recording goes
    /// without.
    wanted_keys: bool,
    /// `None` unless the keymap is known and it types nothing there.
    draw_key: Option<DrawKey>,
    /// Whether touchpads rest while someone types.
    dwt: bool,
    /// When a key that types last went down, not which.
    typed_ns: Option<u64>,
    draw_hold: Option<DrawHold>,
    /// Closed in a pause and after the stop.
    recording: Gate,
    /// Closed while drawing as well: buttons, wheel and keys are the pen's.
    listening: Gate,
    drawing: bool,
    /// The pointer is on the toolbar. The keyboard is still the app's.
    pointer_taken: bool,
    /// When the app got the pointer back last. A button or wheel from before
    /// that was the toolbar's.
    pointer_since: Option<u64>,
    ended: bool,
    /// The spans that were recorded, from resume to pause, in order.
    spans: Vec<(u64, u64)>,
    /// Counts the times keys had to be forgotten.
    epoch: u64,
    feed: LiveFeed,
    warnings: Vec<String>,
    /// Where the pointer is now; only a sample for the next span.
    here: Option<PointerPosition>,
    pointer: PointerLog,
    shown: KeyLog,
    /// The windows on the target now; only a sample for the next span.
    current: Vec<WindowEntry>,
    windows: Log<(u64, Vec<WindowEntry>)>,
}

impl Core {
    fn new(target: Target, display: KeyDisplay, wake: Arc<Signal>) -> Self {
        Self {
            target,
            space: None,
            wake,
            waiting: Vec::new(),
            announced: Some(Err("niri's keyboard layout is not known".into())),
            keymap: Gate::default(),
            answered: 0,
            keys_off: None,
            unseen: false,
            readable: Readable::default(),
            display,
            keys: KeyGate::new(display),
            wanted_keys: display != KeyDisplay::Off,
            draw_key: None,
            dwt: false,
            typed_ns: None,
            draw_hold: None,
            recording: Gate::default(),
            listening: Gate::default(),
            drawing: false,
            pointer_taken: false,
            pointer_since: None,
            ended: false,
            spans: Vec::new(),
            epoch: 0,
            feed: LiveFeed::default(),
            warnings: Vec::new(),
            here: None,
            pointer: PointerLog::default(),
            shown: KeyLog::default(),
            current: Vec::new(),
            windows: Log::default(),
        }
    }

    fn records(&self, at_ns: u64) -> bool {
        self.recording.admits(at_ns) && self.feed.cutoff().passes(at_ns)
    }

    fn listens(&self, at_ns: u64) -> bool {
        self.listening.admits(at_ns) && self.feed.cutoff().passes(at_ns)
    }

    fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    /// Everything the recording goes without as things are now.
    fn warnings(&self) -> Vec<String> {
        let unseen = "A keyboard cannot be read, so shortcuts stay hidden except for named keys.";
        let shortcuts = self.wanted_keys && self.display != KeyDisplay::All;
        let unseen = (self.unseen && shortcuts).then(|| unseen.into());
        let keys_off = self.keys_off.as_ref().map(|off| match off {
            KeysOff::DrawKeyTypes => "The draw key set in `capture.draw_key` types something in \
                                      one of the keyboard layouts, so it is off."
                .into(),
            KeysOff::Unknown(reason) if self.wanted_keys => {
                format!("{reason}, so keys stay hidden and the draw key is off.")
            }
            KeysOff::Unknown(reason) => format!("{reason}, so the draw key is off."),
        });
        let now = keys_off.into_iter().chain(unseen);
        self.warnings.iter().cloned().chain(now).collect()
    }

    /// From here on niri reads keys with another keymap. What is held, or
    /// still waits to be shown, belongs to the old one.
    fn keymap_changed(&mut self, keymap: Result<String, String>, at_ns: u64) {
        self.announced = Some(keymap);
        self.keymap = Gate(Some(at_ns));
        self.draw_key = None;
        self.forget_draw_key(at_ns);
        self.wake.send();
    }

    /// Shows other keys as of `at_ns`. One that is down, or that still waits to
    /// be decided, belongs to neither side, as at a pause. The draw key is heard
    /// in every mode, so a hold goes on. Whoever asks for a change shuts `keys`
    /// at that moment, so nothing has shown since that had to be taken back.
    fn show_keys(&mut self, display: KeyDisplay, at_ns: u64) {
        if self.display == display {
            return;
        }
        self.display = display;
        self.keys.change(display, at_ns);
        self.wanted_keys |= display != KeyDisplay::Off;
        self.cut_shown(at_ns);
        let waiting = std::mem::take(&mut self.waiting);
        self.waiting = waiting
            .into_iter()
            .filter_map(|(at_ns, waiting)| {
                Some(match waiting {
                    Waiting::Input(input) => (at_ns, Waiting::Input(self.let_in(input)?)),
                    pointer => (at_ns, pointer),
                })
            })
            .collect();
        self.wake.send();
    }

    /// With keys off, what the device reader would have made of a key that it
    /// read just before.
    fn let_in(&self, input: Input) -> Option<Input> {
        let Input::Key(key) = input else {
            return Some(input);
        };
        if self.keys.display() != KeyDisplay::Off
            || self.draw_key.is_some_and(|draw| draw.0 == key.code)
        {
            return Some(input);
        }
        (key.motion == Motion::Press).then_some(Input::AnotherKey {
            types: devices::is_typing(key.code),
            at_ns: key.at_ns,
        })
    }

    /// Lets go of everything that is under way, and takes back what came
    /// after `at_ns` or after the cutoff, whichever is earlier. So does a
    /// pause in a pause, which can be the earlier one.
    fn pause(&mut self, at_ns: u64) {
        let at_ns = self.feed.cutoff().pause(at_ns);
        let running = self.recording.0.take().map(|since| (since, at_ns));
        self.spans.extend(running);
        self.spans = until(&self.spans, at_ns);
        self.listening = Gate::default();
        self.epoch += 1;
        self.waiting.clear();
        self.typed_ns = None;
        self.feed.withdraw();
        self.forget_draw_key(at_ns);
        self.pointer.forget();
        self.cut_shown(at_ns);
    }

    /// Opens the next span, with the pointer and the windows as they are now.
    /// False if input stays cut off because no pause has dealt with that yet.
    fn resume(&mut self, at_ns: u64) -> bool {
        if self.ended || !self.feed.cutoff().open() {
            return false;
        }
        if self.recording.0.is_some() {
            return true;
        }
        self.recording = Gate(Some(at_ns));
        if !self.drawing {
            self.listening = self.recording;
        }
        self.epoch += 1;
        self.place_pointer(at_ns + MARGIN_NS);
        // Even if it is what was last seen: that may have been taken back.
        self.windows.push((at_ns + MARGIN_NS, self.current.clone()));
        true
    }

    fn stop(&mut self, at_ns: u64) {
        self.pause(at_ns);
        self.ended = true;
    }

    fn set_drawing(&mut self, drawing: bool, at_ns: u64) {
        if self.drawing == drawing {
            return;
        }
        self.drawing = drawing;
        self.epoch += 1;
        self.typed_ns = None;
        self.listening = if drawing || self.recording.0.is_none() {
            Gate::default()
        } else {
            Gate(Some(at_ns))
        };
        if drawing {
            self.pointer.abandon_presses();
            self.cut_shown(at_ns);
        }
    }

    /// A press from before belongs to neither side, as when drawing begins.
    fn set_pointer_taken(&mut self, taken: bool, at_ns: u64) {
        if self.pointer_taken == taken {
            return;
        }
        self.pointer_taken = taken;
        if taken {
            self.pointer.abandon_presses();
        } else {
            self.pointer_since = Some(at_ns);
        }
    }

    /// Whether buttons and wheel at that time are the app's.
    fn has_pointer(&self, at_ns: u64) -> bool {
        self.listens(at_ns) && !self.pointer_taken && is_after(self.pointer_since, at_ns)
    }

    /// Too close to the start of the span to be a change in it.
    fn just_resumed(&self, at_ns: u64) -> bool {
        self.feed.cutoff().passes(at_ns)
            && self
                .recording
                .0
                .is_some_and(|since| (since..since + MARGIN_NS).contains(&at_ns))
    }

    /// Starts a span with the pointer where it is, as of `at_ns`.
    fn place_pointer(&mut self, at_ns: u64) {
        let here = self.here.map(|here| PointerPosition { at_ns, ..here });
        self.pointer.begin(here);
        self.wait(at_ns, Waiting::Pointer(here));
    }

    fn pointer_moved(&mut self, pixels: Option<(i32, i32)>, at_ns: u64) {
        let Some(space) = self.space else { return };
        self.here = pixels.map(|(x, y)| space.position(x, y, at_ns));
        if !self.records(at_ns) {
            // Too close to the start of the span to be a move in it: it only
            // corrects where the span starts.
            if self.just_resumed(at_ns)
                && let Some(since) = self.recording.0
            {
                self.place_pointer(since + MARGIN_NS);
            }
            return;
        }
        self.wait(at_ns, Waiting::Pointer(self.here));
    }

    fn wait(&mut self, at_ns: u64, waiting: Waiting) {
        if self.waiting.is_empty() {
            self.wake.send();
        }
        let later = self.waiting.partition_point(|(at, _)| *at <= at_ns);
        self.waiting.insert(later, (at_ns, waiting));
    }

    /// Takes in what a device did; what belongs to no span stops here.
    fn receive(&mut self, input: Input) {
        if self.records(input.at_ns())
            && let Some(input) = self.let_in(input)
        {
            self.wait(input.at_ns(), Waiting::Input(input));
        }
    }

    /// What has waited long enough, now that nothing up to `looked_ns` is
    /// missing.
    fn due(&mut self, looked_ns: u64) -> Vec<(u64, Waiting)> {
        let due = self
            .waiting
            .partition_point(|(at, _)| at + MARGIN_NS <= looked_ns);
        self.waiting.drain(..due).collect()
    }

    /// Whether a touchpad rests because someone was just typing.
    fn rests(&self, touchpad: bool, at_ns: u64) -> bool {
        touchpad
            && self.dwt
            && self
                .typed_ns
                .is_some_and(|typed| (typed..typed + TYPING_NS).contains(&at_ns))
    }

    fn apply(&mut self, at_ns: u64, waiting: Waiting) {
        if !self.records(at_ns) {
            return;
        }
        match waiting {
            Waiting::Input(input) => self.input(input),
            Waiting::Pointer(position) => {
                self.feed.push(at_ns, Live::Pointer(position));
                for (button, at) in self.pointer.moved(position) {
                    let live = Live::Button {
                        button,
                        pressed: true,
                        at,
                    };
                    self.feed.push(at_ns, live);
                }
            }
        }
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Button {
                button,
                pressed,
                touchpad,
                at_ns,
            } if self.has_pointer(at_ns) => {
                let at = if !pressed {
                    self.pointer.released(button, at_ns)
                } else if self.rests(touchpad, at_ns) {
                    None
                } else {
                    self.pointer.pressed(button, at_ns)
                };
                if let Some(at) = at {
                    let live = Live::Button {
                        button,
                        pressed,
                        at,
                    };
                    self.feed.push(at_ns, live);
                }
            }
            Input::Wheel {
                dx,
                dy,
                touchpad,
                at_ns,
            } if self.has_pointer(at_ns) && !self.rests(touchpad, at_ns) => {
                self.pointer.scrolled(dx, dy, at_ns);
            }
            Input::Key(key)
                if self.draw_key.is_some_and(|draw| draw.0 == key.code)
                    && self.keymap.admits(key.at_ns) =>
            {
                self.draw_key_input(key);
            }
            Input::Key(KeyInput {
                code,
                motion: Motion::Press,
                at_ns,
                ..
            }) => self.other_key(devices::is_typing(code), at_ns),
            Input::AnotherKey { types, at_ns } => self.other_key(types, at_ns),
            Input::Lost { device, at_ns } => {
                // It may have held a button down.
                self.pointer.abandon_presses();
                let holds = |hold: &DrawHold| hold.device == device;
                if self.draw_hold.as_ref().is_some_and(holds) {
                    self.forget_draw_key(at_ns);
                }
            }
            _ => {}
        }
    }

    fn draw_key_input(&mut self, key: KeyInput) {
        let KeyInput {
            device,
            motion,
            at_ns,
            ..
        } = key;
        match (motion, &self.draw_hold) {
            (Motion::Press, None) => {
                self.draw_hold = Some(DrawHold {
                    device,
                    since_ns: at_ns,
                    cancelled: false,
                });
                let live = Live::DrawKey {
                    pressed: true,
                    at_ns,
                };
                self.feed.push(at_ns, live);
            }
            (Motion::Release, Some(hold)) if hold.device == device => {
                self.draw_hold = None;
                let live = Live::DrawKey {
                    pressed: false,
                    at_ns,
                };
                self.feed.push(at_ns, live);
            }
            _ => {}
        }
    }

    fn other_key(&mut self, types: bool, at_ns: u64) {
        if self.listens(at_ns) {
            self.cancel_draw_key(at_ns);
            if types {
                self.typed_ns = Some(at_ns);
            }
        }
    }

    fn cancel_draw_key(&mut self, at_ns: u64) {
        if let Some(hold) = &mut self.draw_hold
            && !hold.cancelled
            && at_ns < hold.since_ns + DRAW_HOLD_NS
        {
            hold.cancelled = true;
            self.feed.push(at_ns, Live::DrawKeyCancelled { at_ns });
        }
    }

    /// Its release will not be heard. The cancel keeps a short press from
    /// being a tap, the release ends a long one.
    fn forget_draw_key(&mut self, at_ns: u64) {
        if let Some(hold) = self.draw_hold.take() {
            if !hold.cancelled {
                self.feed.push(0, Live::DrawKeyCancelled { at_ns });
            }
            let live = Live::DrawKey {
                pressed: false,
                at_ns,
            };
            self.feed.push(0, live);
        }
    }

    /// `epoch` is that of the key gate when the key was handed in.
    fn show(&mut self, decided: Decided, epoch: u64) {
        let Decided {
            shown,
            times,
            at_ns,
        } = decided;
        if !self.listens(at_ns) {
            return;
        }
        self.keys.clone().pass(epoch, || {
            for _ in 0..times {
                for item in self.shown.show(shown.clone(), at_ns) {
                    self.tell(item, at_ns);
                }
            }
        });
    }

    /// Publishes an item with the time of what is in it, so that a pause can
    /// still take it back.
    fn tell(&self, item: KeyItem, emptied_ns: u64) {
        let at_ns = if item.text.is_empty() {
            emptied_ns
        } else {
            item.last_ns
        };
        self.feed.push(at_ns, Live::Keys(item));
    }

    /// Ends the open item and corrects those that hold something from after
    /// `at_ns`.
    fn cut_shown(&mut self, at_ns: u64) {
        for item in self.shown.cut(at_ns.saturating_sub(MARGIN_NS)) {
            self.tell(item, 0);
        }
    }

    fn windows_changed(&mut self, desktop: &Desktop, at_ns: u64) {
        self.current = desktop
            .windows_on(&self.target.output)
            .into_iter()
            .filter_map(|window| {
                Some(WindowEntry {
                    id: window.id,
                    app: window.app,
                    title: window.title,
                    frame: overlap_fraction(window.frame, self.target.frame)?,
                    floating: window.floating,
                    focused: window.focused,
                })
            })
            .collect();
        if self.records(at_ns) {
            self.sample_windows(at_ns);
        } else if self.just_resumed(at_ns)
            && let Some(since) = self.recording.0
        {
            self.windows.push((since + MARGIN_NS, self.current.clone()));
        }
    }

    fn sample_windows(&mut self, at_ns: u64) {
        if self
            .windows
            .last()
            .is_none_or(|(_, last)| !same_windows(last, &self.current))
        {
            self.windows.push((at_ns, self.current.clone()));
        }
    }

    /// Copies what was recorded up to `now_ns`. That takes a moment however
    /// long the recording is.
    fn copy(&self, now_ns: u64) -> Recorded {
        let end_ns = now_ns.min(self.feed.cutoff().cut_ns());
        let running = self.recording.0.map(|since| (since, end_ns));
        let spans: Vec<_> = self.spans.iter().copied().chain(running).collect();
        Recorded {
            spans: until(&spans, end_ns),
            pointer: self.pointer.clone(),
            shown: self.shown.clone(),
            windows: self.windows.clone(),
        }
    }
}

/// Whether a moment is clearly after a change, if there was one.
fn is_after(change_ns: Option<u64>, at_ns: u64) -> bool {
    change_ns.is_none_or(|change_ns| at_ns >= change_ns + MARGIN_NS)
}

/// What of the spans is before `end_ns`.
fn until(spans: &[(u64, u64)], end_ns: u64) -> Vec<(u64, u64)> {
    let ended = spans.iter().map(|&(from, to)| (from, to.min(end_ns)));
    ended.filter(|(from, to)| from < to).collect()
}

/// A copy of what was recorded, to work on without the lock.
struct Recorded {
    spans: Vec<(u64, u64)>,
    pointer: PointerLog,
    shown: KeyLog,
    windows: Log<(u64, Vec<WindowEntry>)>,
}

impl Recorded {
    fn collect(self, clock: &CaptureClock) -> Collected {
        let recorded = |at_ns: u64| {
            self.spans
                .iter()
                .any(|&(from, to)| at_ns >= from + MARGIN_NS && at_ns + MARGIN_NS <= to)
        };
        let kept = |at_ns: u64| clear_of_pauses(clock, at_ns).filter(|_| recorded(at_ns));
        let (mut events, cursor) = self.pointer.collect(&kept);
        events.extend(self.shown.events(&kept));
        let first_ns = clock.start_ns() + MARGIN_NS;
        let before = |at_ns: u64| (at_ns < first_ns && recorded(at_ns)).then_some(0);
        let windows = settle(&self.windows, &|at_ns| {
            before(at_ns).or_else(|| kept(at_ns))
        });
        let mut focused = None;
        for snapshot in &windows {
            if let Some(window) = snapshot.windows.iter().find(|window| window.focused)
                && focused != Some(window.id)
            {
                focused = Some(window.id);
                events.push(Event::AppChange {
                    t: snapshot.t,
                    app: window.app.clone(),
                    title: Some(window.title.clone()).filter(|title| !title.is_empty()),
                });
            }
        }
        events.sort_by_key(Event::time);
        Collected {
            events,
            cursor,
            windows,
        }
    }
}

/// Capture time in nanoseconds of a moment the clock counts, with room to
/// spare on both sides.
fn clear_of_pauses(clock: &CaptureClock, at_ns: u64) -> Option<u64> {
    let at = clock.at_ns(at_ns)?;
    let before = clock.at_ns(at_ns.checked_sub(MARGIN_NS)?)?;
    let after = clock.at_ns(at_ns + MARGIN_NS)?;
    (at - before == MARGIN_NS && after - at == MARGIN_NS).then_some(at)
}

/// Titles are left out: a terminal's spinner changes its title many times a
/// second.
fn same_windows(a: &[WindowEntry], b: &[WindowEntry]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            (a.id, &a.app, a.frame, a.floating, a.focused)
                == (b.id, &b.app, b.frame, b.floating, b.focused)
        })
}

/// Unlike an event, a state from before the movie's first frame still holds at
/// it, so `kept` moves it there, and the last such state stays.
fn settle(
    states: &Log<(u64, Vec<WindowEntry>)>,
    kept: &dyn Fn(u64) -> Option<u64>,
) -> Vec<WindowSnapshot> {
    let mut settled: Vec<WindowSnapshot> = Vec::new();
    for &(at_ns, ref windows) in states.iter() {
        let Some(at) = kept(at_ns) else {
            continue;
        };
        let t = at / 1_000_000;
        if settled.last().is_some_and(|last| last.t == t) {
            settled.pop();
        }
        if settled
            .last()
            .is_none_or(|last| !same_windows(&last.windows, windows))
        {
            settled.push(WindowSnapshot {
                t,
                windows: windows.clone(),
            });
        }
    }
    settled
}

/// News for the thread that reads devices; xkbcommon's and libinput's state
/// cannot be shared between threads. `Core::wake` has to follow.
#[derive(Default)]
struct DeviceNews {
    /// How many layouts niri has, and which is active.
    layout: Option<(usize, u32)>,
    repeat: RepeatRate,
    touchpads_off: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes the core, then wakes the overlay with the lock let go: its waker
/// may want that lock.
fn update(core: &Mutex<Core>, change: impl FnOnce(&mut Core)) {
    let feed = {
        let mut core = lock(core);
        change(&mut core);
        core.feed.clone()
    };
    feed.wake();
}

/// The session as it is right now.
struct Session<'a> {
    devices: &'a Devices,
    asker: Option<&'a Asker>,
}

impl Witness for Session<'_> {
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }

    fn ask(&self) -> Option<u64> {
        self.asker?.ask()
    }

    fn is_down(&self, device: u32, code: u16) -> Option<bool> {
        self.devices.is_down(device, code)
    }
}

/// Feeds devices into the core, on the thread that reads them.
struct KeyReader {
    /// `None` when nothing is shown, or the keymap is not known.
    keys: Option<Keys>,
    /// What `keys` was made for.
    display: KeyDisplay,
    /// The keymap that was judged last, or why there is none.
    keymap: Result<String, String>,
    draw_key: DrawKey,
    /// The core's and the key gate's when keys were forgotten last.
    epoch: (u64, u64),
    news: Arc<Mutex<DeviceNews>>,
    core: Arc<Mutex<Core>>,
}

impl KeyReader {
    fn new(draw_key: DrawKey, news: Arc<Mutex<DeviceNews>>, core: Arc<Mutex<Core>>) -> Self {
        let display = lock(&core).display;
        let mut reader = Self {
            keys: None,
            display,
            keymap: Err(String::new()),
            draw_key,
            epoch: (0, 0),
            news,
            core,
        };
        reader.judge_keymap();
        reader
    }

    /// Takes up the newest keymap, or other keys to show, with nothing held
    /// and nothing waiting.
    fn judge_keymap(&mut self) {
        let (announced, display) = {
            let mut core = lock(&self.core);
            (core.announced.take(), core.display)
        };
        match announced {
            Some(announced) => self.keymap = announced,
            None if display == self.display => return,
            None => {}
        }
        self.display = display;
        let locks = match self.keys.take() {
            Some(Keys::All(typing)) => typing.locks(),
            _ => (false, false),
        };
        let unusable = || "niri's keyboard layout could not be understood".to_owned();
        let known = self.keymap.clone();
        let keymap = known.and_then(|text| Keymap::read(text).ok_or_else(unusable));
        let mut core = lock(&self.core);
        let draws = keymap.as_ref().is_ok_and(|map| !map.types(self.draw_key.0));
        // A newer one may have come meanwhile, and will be judged next.
        core.draw_key = (draws && core.announced.is_none()).then_some(self.draw_key);
        core.keys_off = match &keymap {
            Ok(_) => (!draws).then_some(KeysOff::DrawKeyTypes),
            Err(reason) => Some(KeysOff::Unknown(reason.clone())),
        };
        self.keys = match (keymap, display) {
            (Err(_), _) | (_, KeyDisplay::Off) => None,
            (Ok(keymap), KeyDisplay::Shortcuts) => Some(Keys::Shortcuts(Shortcuts::new(keymap))),
            (Ok(keymap), KeyDisplay::All) => {
                let mut typing = Typing::new(keymap);
                typing.set_locks(locks.0, locks.1);
                Some(Keys::All(Box::new(typing)))
            }
        };
    }

    /// Hands a batch in and publishes what can be, now that nothing up to
    /// `looked_ns` is missing.
    fn take(&mut self, batch: &mut Batch, looked_ns: u64, witness: &dyn Witness) {
        self.judge_keymap();
        let (layout, repeat) = {
            let news = lock(&self.news);
            (news.layout, news.repeat)
        };
        let (keys, epoch, display) = (&mut self.keys, &mut self.epoch, self.display);
        update(&self.core, |core| {
            core.unseen = batch.unseen;
            let is_known = !matches!(core.keys_off, Some(KeysOff::Unknown(_)));
            core.readable.set(batch.keyboard && is_known);
            // One that came just now makes what the keys say worthless, and so
            // does a change of what is shown.
            let is_current = core.announced.is_none() && core.display == display;
            let mut keys = keys.as_mut().filter(|_| is_current);
            if let Some(keys) = &mut keys {
                keys.set_unseen(batch.unseen, looked_ns);
                keys.set_repeat(repeat);
                if let Some((count, active)) = layout {
                    keys.set_layout(count, active);
                }
                let now = (core.epoch, core.keys.epoch());
                if *epoch != now {
                    *epoch = now;
                    keys.forget();
                }
            }
            for input in batch.inputs.drain(..) {
                match (input, &mut keys) {
                    (Input::Locks { caps, num }, Some(Keys::All(typing))) => {
                        typing.set_locks(caps, num);
                    }
                    (Input::Locks { .. }, _) => {}
                    (Input::Lost { at_ns, .. }, keys) => {
                        // At once: it happened before it was noticed, and
                        // nothing that waits may be decided without it.
                        if let Some(keys) = keys {
                            keys.lost(at_ns);
                        }
                        core.receive(input);
                    }
                    _ => core.receive(input),
                }
            }
            for (at_ns, waiting) in core.due(looked_ns) {
                core.apply(at_ns, waiting);
                match (waiting, &mut keys) {
                    (Waiting::Input(Input::Key(key)), Some(keys))
                        if core.listens(key.at_ns)
                            && core.keymap.admits(key.at_ns)
                            && core.keys.admits(key.at_ns) =>
                    {
                        keys.input(key);
                    }
                    _ => {}
                }
            }
            // Keys have been handed in only up to the margin.
            let handed_in_ns = looked_ns.saturating_sub(MARGIN_NS);
            let decided = keys.map(|keys| keys.decide(handed_in_ns, core.answered, witness));
            for decided in decided.into_iter().flatten() {
                core.show(decided, epoch.1);
            }
            if core.records(handed_in_ns)
                && let Some(closed) = core.shown.expire(looked_ns)
            {
                core.tell(closed, 0);
            }
        });
    }

    /// When there is something to publish next.
    fn next_ns(&mut self) -> Option<u64> {
        let keys = self.keys.as_mut().and_then(Keys::next_ns);
        let core = lock(&self.core);
        let waiting = core.waiting.first().map(|(at, _)| *at);
        waiting
            .into_iter()
            .chain(keys)
            .map(|at| at + MARGIN_NS)
            .chain(core.shown.deadline_ns())
            .min()
    }

    fn run(
        mut self,
        setup: devices::Setup,
        asker: Option<&Asker>,
        stop: &Signal,
        ready: &mpsc::Sender<()>,
    ) {
        let mut batch = Batch::default();
        let wake = Arc::clone(&lock(&self.core).wake);
        let mut devices = Devices::open(setup, &mut batch);
        if let Some(warning) = devices.warning() {
            lock(&self.core).warn(warning);
        }
        let _ = ready.send(());
        loop {
            let timeout = self
                .next_ns()
                .map(|at| Duration::from_nanos(at.saturating_sub(monotonic_ns())));
            let Some(looked_ns) = devices.wait(stop.raw(), wake.raw(), timeout, &mut batch) else {
                return;
            };
            wake.clear();
            let session = Session {
                devices: &devices,
                asker,
            };
            self.take(&mut batch, looked_ns, &session);
            devices.set_touchpads(!lock(&self.news).touchpads_off);
        }
    }
}

/// Where the sources are; tests point these elsewhere.
struct Places {
    niri: Option<PathBuf>,
    wayland: Option<PathBuf>,
    /// niri's config.
    config: PathBuf,
    /// libinput and udev find devices by themselves, so tests leave them out.
    devices: bool,
}

impl Places {
    fn session() -> Self {
        Self {
            niri: niri::socket_path().ok(),
            wayland: cursor::display_path(),
            config: settings::config_path(),
            devices: true,
        }
    }
}

/// What can be changed about a recording's input while it runs, at once and
/// from any thread, whatever the collector itself is busy with. Every change
/// counts from `at_ns`, when it was asked for.
#[derive(Clone)]
pub struct Switches(Arc<Mutex<Core>>, KeyGate);

/// Nobody holds the lock for long, so only a reader that hangs takes this.
const LOCK_LIMIT: Duration = Duration::from_secs(1);

impl Switches {
    /// Shuts the shown keys at once, also while nobody can change them.
    pub fn key_gate(&self) -> KeyGate {
        self.1.clone()
    }

    /// Shows other keys, in this recording only. After an error nothing has
    /// changed.
    pub fn show_keys(&self, display: KeyDisplay, at_ns: u64) -> Result<(), String> {
        let deadline = Instant::now() + LOCK_LIMIT;
        let mut core = loop {
            match self.0.try_lock() {
                Ok(core) => break core,
                Err(TryLockError::Poisoned(core)) => break core.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err("The keyboard reader does not answer".into());
                }
            }
        };
        core.show_keys(display, at_ns);
        let feed = core.feed.clone();
        drop(core);
        feed.wake();
        Ok(())
    }

    /// While drawing, buttons, wheel and keys belong to the overlay's tools:
    /// they are neither recorded nor reported, except the draw key.
    pub fn set_drawing(&self, drawing: bool, at_ns: u64) {
        update(&self.0, |core| core.set_drawing(drawing, at_ns));
    }

    /// While the pointer is on the overlay's own controls, its buttons, wheel
    /// and drags are neither recorded nor reported. Keys still are.
    pub fn set_pointer_taken(&self, taken: bool, at_ns: u64) {
        update(&self.0, |core| core.set_pointer_taken(taken, at_ns));
    }
}

/// The input sources of one recording. Dropping it stops them.
pub struct Collector {
    core: Arc<Mutex<Core>>,
    feed: LiveFeed,
    threads: Threads,
}

struct Threads {
    stop: Arc<Signal>,
    /// Shut down to end a thread that waits for the other side.
    sockets: Vec<UnixStream>,
    running: Vec<JoinHandle<()>>,
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            stop: Arc::new(Signal::new()),
            sockets: Vec::new(),
            running: Vec::new(),
        }
    }
}

impl Threads {
    fn spawn(&mut self, name: &str, run: impl FnOnce() + Send + 'static) -> Result<(), String> {
        let thread = std::thread::Builder::new()
            .name(format!("capture-{name}"))
            .spawn(run)
            .map_err(|error| format!("Could not start the {name} thread: {error}."))?;
        self.running.push(thread);
        Ok(())
    }
}

impl Drop for Threads {
    fn drop(&mut self) {
        self.stop.send();
        for socket in &self.sockets {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for thread in self.running.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Collector {
    /// Starts whatever can start. What is missing is in `warnings`; it never
    /// stops a recording. Blocks for a few seconds at most when something
    /// does not answer.
    pub fn start(options: Options) -> Self {
        Self::start_in(options, Places::session())
    }

    fn start_in(options: Options, places: Places) -> Self {
        let deadline = Deadline::after(START_TIMEOUT);
        let core = Core::new(options.target, options.keys, Arc::new(Signal::new()));
        let mut collector = Self {
            feed: core.feed.clone(),
            core: Arc::new(Mutex::new(core)),
            threads: Threads::default(),
        };
        let news = Arc::new(Mutex::new(DeviceNews::default()));
        let mut warnings = Vec::new();

        let follower = places
            .niri
            .ok_or_else(|| "NIRI_SOCKET is not set".to_owned())
            .and_then(|path| Follower::connect(&path, deadline).map_err(|e| e.to_string()))
            .map_err(|error| {
                warnings.push(format!(
                    "Could not follow niri ({error}), \
                     so this recording has no clicks, pointer or windows."
                ));
            })
            .ok();
        let output = lock(&collector.core).target.output.clone();
        if let Some(follower) = &follower
            && let Some(output) = follower.desktop().output(&output)
        {
            let mut core = lock(&collector.core);
            let space = TargetSpace::new(&core.target, (output.frame.x, output.frame.y));
            core.space = Some(space);
        }
        let (seat, asker) = collector.follow_wayland(places.wayland, output, &news, deadline);
        let settings = InputSettings::load(&places.config);
        let setup = devices::Setup {
            seat,
            keys: lock(&collector.core).keys.clone(),
            draw_key: options.draw_key,
            settings: settings.unwrap_or_else(|_| InputSettings::of_niri()),
        };
        let started = [
            collector.follow_devices(setup, places.devices, asker, Arc::clone(&news), deadline),
            follower.map_or(Ok(()), |follower| collector.follow_niri(follower, &news)),
        ];
        warnings.extend(started.into_iter().filter_map(Result::err));
        update(&collector.core, |core| {
            for warning in warnings {
                core.warn(warning);
            }
            if !options.paused {
                core.resume(monotonic_ns());
            }
        });
        for warning in collector.warnings() {
            tracing::warn!("{warning}");
        }
        collector
    }

    fn follow_niri(
        &mut self,
        mut follower: Follower,
        news: &Arc<Mutex<DeviceNews>>,
    ) -> Result<(), String> {
        let layout = |desktop: &Desktop| {
            let layouts = desktop.layouts();
            Some((layouts.names.len(), layouts.current_idx))
        };
        lock(&self.core).windows_changed(follower.desktop(), monotonic_ns());
        lock(news).layout = layout(follower.desktop());
        let (core, news) = (Arc::clone(&self.core), Arc::clone(news));
        let followed = follower.stopper().map_err(|error| error.to_string());
        let followed = followed.and_then(|socket| {
            self.threads.sockets.push(socket);
            self.threads.spawn("windows", move || {
                while let Ok(change) = follower.next() {
                    match change {
                        Change::Windows => update(&core, |core| {
                            core.windows_changed(follower.desktop(), monotonic_ns());
                        }),
                        Change::Layouts => {
                            lock(&news).layout = layout(follower.desktop());
                            lock(&core).wake.send();
                        }
                        Change::Touchpad(on) => {
                            lock(&news).touchpads_off = !on;
                            lock(&core).wake.send();
                        }
                        Change::Nothing => {}
                    }
                }
            })
        });
        followed.map_err(|error| format!("Could not follow niri's windows: {error}"))
    }

    /// Without it a thread could never be told to end.
    fn stop_signal(&self) -> Result<Arc<Signal>, String> {
        let stop = &self.threads.stop;
        if stop.works() {
            Ok(Arc::clone(stop))
        } else {
            Err("Too many files are open to follow keyboards and mice.".into())
        }
    }

    fn follow_devices(
        &mut self,
        setup: devices::Setup,
        open: bool,
        asker: Option<Asker>,
        news: Arc<Mutex<DeviceNews>>,
        deadline: Deadline,
    ) -> Result<(), String> {
        let stop = self.stop_signal()?;
        let core = Arc::clone(&self.core);
        lock(&core).dwt = setup.settings.touchpad.dwt;
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("keys", move || {
            let reader = KeyReader::new(setup.draw_key, news, core);
            if open {
                reader.run(setup, asker.as_ref(), &stop, &ready);
            } else {
                let _ = ready.send(());
            }
        })?;
        is_ready
            .recv_timeout(deadline.left())
            .map_err(|_| "Reading keyboards and mice took too long to start.".into())
    }

    /// Follows the pointer and the keymap. Returns the seat's name, and a way
    /// to ask the compositor.
    fn follow_wayland(
        &mut self,
        display: Option<PathBuf>,
        output: String,
        news: &Arc<Mutex<DeviceNews>>,
        deadline: Deadline,
    ) -> (String, Option<Asker>) {
        let opened = self.open_wayland(display, output, Arc::clone(news), deadline);
        let opened = opened.unwrap_or_else(|problem| cursor::Opened {
            seat: None,
            problem: Some(problem),
            asker: None,
        });
        if let Some(problem) = opened.problem {
            lock(&self.core).warn(problem);
        }
        let seat = opened.seat.unwrap_or_else(|| "seat0".into());
        (seat, opened.asker)
    }

    fn open_wayland(
        &mut self,
        display: Option<PathBuf>,
        output: String,
        news: Arc<Mutex<DeviceNews>>,
        deadline: Deadline,
    ) -> Result<cursor::Opened, String> {
        let stop = self.stop_signal()?;
        let missing = "Could not connect to the Wayland compositor, \
                       so this recording has no clicks or pointer.";
        let (connection, interrupt) = display
            .and_then(|path| cursor::connect(&path, deadline).ok())
            .ok_or(missing)?;
        let core = Arc::clone(&self.core);
        let on_news: OnNews = Box::new(move |heard| match heard {
            News::Moved(pixels) => {
                update(&core, |core| core.pointer_moved(pixels, monotonic_ns()));
            }
            News::Keymap(keymap) => {
                update(&core, |core| core.keymap_changed(keymap, monotonic_ns()));
            }
            News::Repeat(repeat) => lock(&news).repeat = repeat,
            News::Answered(number) => {
                let mut core = lock(&core);
                core.answered = number;
                core.wake.send();
            }
        });
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("pointer", move || {
            cursor::run(&connection, output, &stop, &ready, on_news);
        })?;
        is_ready.recv_timeout(deadline.left()).map_err(|_| {
            let _ = interrupt.shutdown(Shutdown::Both);
            "The Wayland compositor took too long to answer, \
             so this recording has no clicks or pointer."
                .into()
        })
    }

    /// Pointer, buttons, draw key and shown keys as they happen.
    pub fn feed(&self) -> LiveFeed {
        self.feed.clone()
    }

    /// What this recording goes without as things are now, ready to show.
    /// While it runs more can come up, and what is about keys can pass.
    pub fn warnings(&self) -> Vec<String> {
        lock(&self.core).warnings()
    }

    /// Call before pausing the clock. Nothing that happens until `resume` is
    /// kept, however late it is read.
    pub fn pause(&self) {
        self.pause_at(monotonic_ns());
    }

    /// Pauses as of `at_ns` (`CLOCK_MONOTONIC`), which may be up to half a
    /// second ago: whatever came after it is taken back.
    pub fn pause_at(&self, at_ns: u64) {
        // Ahead of the lock, so that nothing more passes while waiting for it.
        self.feed.cutoff().close(at_ns);
        update(&self.core, |core| core.pause(at_ns));
    }

    /// Call after resuming the clock. False when nothing is recorded still:
    /// the cutoff was closed later than the last pause, or this has stopped.
    pub fn resume(&self) -> bool {
        let mut resumed = false;
        update(&self.core, |core| resumed = core.resume(monotonic_ns()));
        resumed
    }

    /// A way to stop input at once from another thread.
    pub fn cutoff(&self) -> Cutoff {
        self.feed.cutoff().clone()
    }

    pub fn switches(&self) -> Switches {
        let keys = lock(&self.core).keys.clone();
        Switches(Arc::clone(&self.core), keys)
    }

    /// Whether shortcuts can be shown, which can change at any time.
    pub fn readable(&self) -> Readable {
        lock(&self.core).readable.clone()
    }

    /// Everything so far, for saving in case of a crash; recording goes on.
    /// The last half second is left out, as a pause can still take it back.
    /// Input is held up only for a moment, however long the recording is.
    pub fn so_far(&self, clock: &CaptureClock) -> Collected {
        let settled_ns = monotonic_ns().saturating_sub(WITHDRAWABLE_NS);
        let recorded = lock(&self.core).copy(settled_ns);
        recorded.collect(clock)
    }

    pub fn stop(self, clock: &CaptureClock) -> Collected {
        let Self { core, threads, .. } = self;
        // Before the threads end: they may still have input to hand in.
        let now_ns = monotonic_ns();
        update(&core, |core| core.stop(now_ns));
        drop(threads);
        let recorded = lock(&core).copy(now_ns);
        recorded.collect(clock)
    }
}

#[cfg(test)]
#[path = "collector_tests.rs"]
pub(super) mod tests;
