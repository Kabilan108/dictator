//! Runs the input sources of one recording and turns what they saw into the
//! bundle's events.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::Notify;

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::{CursorSample, Event, Target, WindowEntry, WindowSnapshot};
use crate::capture::protocol::KeyDisplay;

use super::cursor::{self, OnMoved, Signal};
use super::devices::{self, Batch, Devices, Input};
use super::display::{KeyItem, KeyLog};
use super::keymap::Keymap;
use super::keys::{Decided, DrawKey, KeyInput, Keys, Motion, Shortcuts, Typing};
use super::live::{Cutoff, Live, LiveFeed, MARGIN_NS, PointerPosition};
use super::log::Log;
use super::niri::{self, Change, Desktop, Follower};
use super::pointer::PointerLog;
use super::settings::{InputSettings, RepeatRate, Xkb};
use super::socket::Deadline;
use super::space::{TargetSpace, overlap_fraction};
use super::trust::{self, ConfigWatch, NiriProcess};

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

/// Whether the layout keys are read with is provably the one niri uses.
enum Trust {
    /// Nobody has looked at the layout yet.
    Undecided,
    Holds,
    /// Gone for good, and why.
    Gone(String),
}

/// Everything recorded and published passes through here, under one lock and
/// behind the gates.
struct Core {
    target: Target,
    space: Option<TargetSpace>,
    /// Wakes the thread that hands out what waits.
    wake: Arc<Signal>,
    waiting: Vec<(u64, Waiting)>,
    trust: Trust,
    display: KeyDisplay,
    /// `None` while it cannot be used.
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
    ended: bool,
    /// Up to when a pause has dealt with the cutoff.
    handled_ns: u64,
    /// The spans that were recorded, from resume to pause.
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
            trust: Trust::Undecided,
            display,
            draw_key: None,
            dwt: false,
            typed_ns: None,
            draw_hold: None,
            recording: Gate::default(),
            listening: Gate::default(),
            drawing: false,
            ended: false,
            handled_ns: 0,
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
        tracing::warn!("{warning}");
        self.warnings.push(warning);
    }

    /// Ends the trust in the layout for good. Whoever publishes keys looks at
    /// it under the same lock.
    fn distrust(&mut self, reason: &str) {
        let trust = std::mem::replace(&mut self.trust, Trust::Gone(reason.to_owned()));
        match trust {
            Trust::Holds => {}
            Trust::Undecided => return,
            Trust::Gone(first) => {
                self.trust = Trust::Gone(first);
                return;
            }
        }
        self.epoch += 1;
        let drew = self.draw_key.is_some();
        if self.draw_key.is_some_and(|key| !key.never_types()) {
            self.forget_draw_key(monotonic_ns());
            self.draw_key = None;
        }
        self.warn_of_keys(reason, drew && self.draw_key.is_none());
        self.wake.send();
    }

    fn warn_of_keys(&mut self, reason: &str, no_draw_key: bool) {
        let shortcuts = (self.display == KeyDisplay::Shortcuts).then_some("shortcuts stay hidden");
        let draw_key = no_draw_key
            .then_some("the draw key (`capture.draw_key`) is off; F13 to F24 would work");
        let lost: Vec<&str> = shortcuts.into_iter().chain(draw_key).collect();
        if !lost.is_empty() {
            self.warn(format!("{reason}, so {}.", lost.join(" and ")));
        }
    }

    /// Lets go of everything that is under way, and takes back what came
    /// after `at_ns` or after the cutoff, whichever is earlier.
    fn pause(&mut self, at_ns: u64) {
        self.handled_ns = self.handled_ns.max(at_ns);
        self.feed.cutoff().close(at_ns);
        let at_ns = self.feed.cutoff().cut_ns();
        let Some(since) = self.recording.0.take() else {
            // Paused already, but it should have been sooner.
            if let Some((since, until)) = self.spans.last_mut() {
                *until = at_ns.clamp(*since, *until);
            }
            return;
        };
        self.spans.push((since, at_ns.max(since)));
        self.listening = Gate::default();
        self.epoch += 1;
        self.waiting.clear();
        self.typed_ns = None;
        self.feed.withdraw();
        self.forget_draw_key(at_ns);
        self.pointer.forget();
        let cut = self.shown.cut(at_ns.saturating_sub(MARGIN_NS));
        self.end_item(cut);
    }

    /// Opens the next span, with the pointer and the windows as they are now.
    /// False if input stays cut off because no pause has dealt with that yet.
    fn resume(&mut self, at_ns: u64) -> bool {
        if self.ended || !self.feed.cutoff().open(self.handled_ns) {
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
        self.sample_pointer(at_ns + MARGIN_NS);
        self.feed.push(at_ns, Live::Pointer(self.here));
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
            let cut = self.shown.cut(at_ns.saturating_sub(MARGIN_NS));
            self.end_item(cut);
        }
    }

    /// Too close to the start of the span to be a change in it.
    fn just_resumed(&self, at_ns: u64) -> bool {
        self.feed.cutoff().passes(at_ns)
            && self
                .recording
                .0
                .is_some_and(|since| (since..since + MARGIN_NS).contains(&at_ns))
    }

    fn sample_pointer(&mut self, at_ns: u64) {
        let here = self.here.map(|here| PointerPosition { at_ns, ..here });
        self.pointer.begin(here);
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
                self.sample_pointer(since + MARGIN_NS);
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
        if self.records(input.at_ns()) {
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
            } if self.listens(at_ns) => {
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
            } if self.listens(at_ns) && !self.rests(touchpad, at_ns) => {
                self.pointer.scrolled(dx, dy, at_ns);
            }
            Input::Key(key) if self.draw_key.is_some_and(|draw| draw.0 == key.code) => {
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

    fn show(&mut self, decided: Decided) {
        let Decided {
            shown,
            times,
            at_ns,
        } = decided;
        if !self.listens(at_ns) {
            return;
        }
        for _ in 0..times {
            for item in self.shown.show(shown.clone(), at_ns) {
                self.feed.push(at_ns, Live::Keys(item));
            }
        }
    }

    /// Publishes that an item is over, whatever is cut off.
    fn end_item(&self, item: Option<KeyItem>) {
        if let Some(item) = item {
            self.feed.push(0, Live::Keys(item));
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
        let until = now_ns.min(self.feed.cutoff().cut_ns());
        let running = self.recording.0.map(|since| (since, until));
        Recorded {
            spans: self.spans.iter().copied().chain(running).collect(),
            pointer: self.pointer.clone(),
            shown: self.shown.clone(),
            windows: self.windows.clone(),
        }
    }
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
        let windows = settle(&self.windows, clock.start_ns() + MARGIN_NS, &kept);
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
/// it, so the last such state moves there.
fn settle(
    states: &Log<(u64, Vec<WindowEntry>)>,
    first_ns: u64,
    kept: &dyn Fn(u64) -> Option<u64>,
) -> Vec<WindowSnapshot> {
    let mut settled: Vec<WindowSnapshot> = Vec::new();
    for &(at_ns, ref windows) in states.iter() {
        let t = if at_ns < first_ns {
            0
        } else if let Some(at) = kept(at_ns) {
            at / 1_000_000
        } else {
            continue;
        };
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
    touchpads_on: Option<bool>,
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

/// What the thread that reads devices starts with.
struct ReaderSetup {
    seat: String,
    settings: InputSettings,
    config: Option<ConfigWatch>,
    draw_key: DrawKey,
    /// The layout niri provably uses, or why there is none.
    layout: Result<Xkb, String>,
    /// libinput and udev find devices by themselves, so tests leave them out.
    devices: bool,
}

/// Feeds devices into the core, on the thread that reads them.
struct KeyReader {
    keys: Option<Keys>,
    epoch: u64,
    touchpads_on: bool,
    news: Arc<Mutex<DeviceNews>>,
    core: Arc<Mutex<Core>>,
}

impl KeyReader {
    /// Decides, once and for all, what the keyboard can be used for.
    fn new(
        layout: Result<Xkb, String>,
        draw_key: DrawKey,
        repeat: RepeatRate,
        news: Arc<Mutex<DeviceNews>>,
        core: Arc<Mutex<Core>>,
    ) -> Self {
        let unusable = || "The keyboard layout could not be understood".to_owned();
        let keymap = layout.and_then(|xkb| Keymap::compile(&xkb).ok_or_else(unusable));
        let mut guard = lock(&core);
        let display = guard.display;
        let keymap = match &guard.trust {
            Trust::Gone(reason) => Err(reason.clone()),
            Trust::Undecided | Trust::Holds => keymap,
        };
        let (keymap, reason) = match keymap {
            Ok(keymap) => (Some(keymap), None),
            Err(reason) => (None, Some(reason)),
        };
        let usable = match &keymap {
            Some(keymap) => !keymap.types(draw_key.0),
            None => draw_key.never_types(),
        };
        guard.trust = match &reason {
            Some(reason) => Trust::Gone(reason.clone()),
            None => Trust::Holds,
        };
        guard.draw_key = usable.then_some(draw_key);
        match reason {
            Some(reason) => guard.warn_of_keys(&reason, !usable),
            None if !usable => guard.warn(
                "The draw key set in `capture.draw_key` types something in one of the \
                 keyboard layouts, so it is off."
                    .into(),
            ),
            None => {}
        }
        drop(guard);
        let keys = match display {
            KeyDisplay::Off => None,
            KeyDisplay::Shortcuts => keymap.map(|keymap| Keys::Shortcuts(Shortcuts::new(keymap))),
            KeyDisplay::All => keymap
                .or_else(|| Keymap::compile(&Xkb::default()))
                .map(|keymap| Keys::All(Box::new(Typing::new(keymap, repeat)))),
        };
        Self {
            keys,
            epoch: 0,
            touchpads_on: true,
            news,
            core,
        }
    }

    /// Hands a batch in and publishes what can be, now that nothing up to
    /// `looked_ns` is missing.
    fn take(&mut self, batch: &mut Batch, looked_ns: u64) {
        let news = std::mem::take(&mut *lock(&self.news));
        self.touchpads_on = news.touchpads_on.unwrap_or(self.touchpads_on);
        let (keys, epoch) = (&mut self.keys, &mut self.epoch);
        update(&self.core, |core| {
            if std::mem::take(&mut batch.config_changed) {
                core.distrust("niri's config was changed");
            }
            if !matches!(core.trust, Trust::Holds) && matches!(keys, Some(Keys::Shortcuts(_))) {
                *keys = None;
            }
            let mut keys = keys.as_mut();
            if let Some(keys) = &mut keys {
                if let Some((count, active)) = news.layout {
                    keys.set_layout(count, active);
                }
                if *epoch != core.epoch {
                    *epoch = core.epoch;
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
                    (Waiting::Input(Input::Key(key)), Some(keys)) if core.listens(key.at_ns) => {
                        keys.input(key);
                    }
                    _ => {}
                }
            }
            // Keys have been handed in only up to the margin.
            let decided = keys.map(|keys| keys.decide(looked_ns.saturating_sub(MARGIN_NS)));
            for decided in decided.into_iter().flatten() {
                core.show(decided);
            }
            if core.records(looked_ns.saturating_sub(MARGIN_NS)) {
                let closed = core.shown.expire(looked_ns);
                core.end_item(closed);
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

    fn run(mut self, setup: devices::Setup, stop: &Signal, ready: &mpsc::Sender<()>) {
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
            self.take(&mut batch, looked_ns);
            devices.set_touchpads(self.touchpads_on);
        }
    }
}

/// Where the sources are; tests point these elsewhere.
struct Places {
    niri: Option<PathBuf>,
    wayland: Option<PathBuf>,
    /// niri's config, for a niri that is not a process of its own.
    config: Option<PathBuf>,
    /// How old niri's config has to be.
    fresh: Duration,
    devices: bool,
}

impl Places {
    fn session() -> Self {
        Self {
            niri: niri::socket_path().ok(),
            wayland: cursor::display_path(),
            config: None,
            fresh: trust::FRESH,
            devices: true,
        }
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
    layout: Option<Arc<Notify>>,
    /// Shut down to end a thread that waits for the other side.
    sockets: Vec<UnixStream>,
    running: Vec<JoinHandle<()>>,
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            stop: Arc::new(Signal::new()),
            layout: None,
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
        if let Some(layout) = &self.layout {
            layout.notify_one();
        }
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
        let niri = follower.as_ref().and_then(Follower::pid);
        let niri = niri.and_then(|pid| NiriProcess::of(pid).ok());
        let niri = niri.unwrap_or_default();
        let mut watch = ConfigWatch::new(places.fresh).ok();
        // After connecting: from here on niri tells when it reads its config.
        let settings = places
            .config
            .map_or_else(|| niri.config(), Ok)
            .and_then(|path| {
                let mut follow = |file: &std::path::Path| {
                    if let Some(watch) = &mut watch {
                        watch.follow(file);
                    }
                };
                InputSettings::load(&path, &mut follow)
                    .map_err(|_| "niri's config could not be read".to_owned())
            });
        let current = follower.as_ref().is_some_and(Follower::config_is_current);
        let layout = settings
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|settings| {
                if !current {
                    return Err("niri is not using its config file as it is".into());
                }
                match &watch {
                    None => return Err("niri's config cannot be watched for changes".into()),
                    Some(watch) => watch
                        .doubt()
                        .map_or(Ok(()), |doubt| Err(doubt.to_owned()))?,
                }
                trust::layout(settings, &niri, || collector.follow_system_layout(deadline))
            });

        let output = lock(&collector.core).target.output.clone();
        if let Some(follower) = &follower
            && let Some(output) = follower.desktop().output(&output)
        {
            let mut core = lock(&collector.core);
            let space = TargetSpace::new(&core.target, (output.frame.x, output.frame.y));
            core.space = Some(space);
        }
        let setup = ReaderSetup {
            seat: niri.seat(),
            settings: settings.unwrap_or_else(|_| InputSettings::of_niri()),
            config: watch,
            draw_key: options.draw_key,
            layout,
            devices: places.devices,
        };
        let started = [
            collector.follow_pointer(places.wayland, output, deadline),
            collector.follow_devices(setup, Arc::clone(&news), deadline),
            // Last, so that it can take the trust in the layout back.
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
        collector
    }

    fn follow_system_layout(&mut self, deadline: Deadline) -> Result<Xkb, String> {
        let stop = Arc::new(Notify::new());
        self.threads.layout = Some(Arc::clone(&stop));
        let core = Arc::clone(&self.core);
        let (layout, is_known) = mpsc::channel();
        self.threads.spawn("layout", move || {
            trust::follow_system_layout(&stop, &layout, || {
                update(&core, |core| {
                    core.distrust("The system's keyboard layout may have changed");
                });
            });
        })?;
        let unknown = || "The system's keyboard layout could not be asked for".to_owned();
        trust::receive(&is_known, deadline).ok_or_else(unknown)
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
                            lock(&news).touchpads_on = Some(on);
                            lock(&core).wake.send();
                        }
                        Change::Config => update(&core, |core| {
                            core.distrust("niri read its config again");
                        }),
                        Change::Nothing => {}
                    }
                }
                update(&core, |core| core.distrust("niri stopped answering"));
            })
        });
        followed.map_err(|error| {
            update(&self.core, |core| core.distrust("niri cannot be followed"));
            format!("Could not follow niri's windows: {error}")
        })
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
        setup: ReaderSetup,
        news: Arc<Mutex<DeviceNews>>,
        deadline: Deadline,
    ) -> Result<(), String> {
        let stop = self.stop_signal()?;
        let core = Arc::clone(&self.core);
        lock(&core).dwt = setup.settings.touchpad.dwt;
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("keys", move || {
            let repeat = setup.settings.repeat;
            let reader = KeyReader::new(setup.layout, setup.draw_key, repeat, news, core);
            let (keys, draw_key) = {
                let core = lock(&reader.core);
                (core.display, core.draw_key)
            };
            if !setup.devices {
                let _ = ready.send(());
                return;
            }
            let setup = devices::Setup {
                seat: setup.seat,
                keys,
                draw_key,
                settings: setup.settings,
                config: setup.config,
            };
            reader.run(setup, &stop, &ready);
        })?;
        trust::receive(&is_ready, deadline)
            .ok_or_else(|| "Reading keyboards and mice took too long to start.".into())
    }

    fn follow_pointer(
        &mut self,
        display: Option<PathBuf>,
        output: String,
        deadline: Deadline,
    ) -> Result<(), String> {
        let stop = self.stop_signal()?;
        let missing = "Could not connect to the Wayland compositor, \
                       so this recording has no clicks or pointer.";
        let (connection, interrupt) = display
            .and_then(|path| cursor::connect(&path, deadline).ok())
            .ok_or(missing)?;
        let core = Arc::clone(&self.core);
        let on_moved: OnMoved = Box::new(move |pixels| {
            update(&core, |core| core.pointer_moved(pixels, monotonic_ns()));
        });
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("pointer", move || {
            cursor::run(&connection, output, &stop, &ready, on_moved);
        })?;
        trust::receive(&is_ready, deadline).unwrap_or_else(|| {
            let _ = interrupt.shutdown(Shutdown::Both);
            Err("The Wayland compositor took too long to answer, \
                 so this recording has no clicks or pointer."
                .into())
        })
    }

    /// Pointer, buttons, draw key and shown keys as they happen.
    pub fn feed(&self) -> LiveFeed {
        self.feed.clone()
    }

    /// What this recording goes without, ready to show. More can come up
    /// while it runs.
    pub fn warnings(&self) -> Vec<String> {
        lock(&self.core).warnings.clone()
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

    /// While drawing, buttons, wheel and keys belong to the overlay's tools:
    /// they are neither recorded nor reported, except the draw key.
    pub fn set_drawing(&self, drawing: bool) {
        update(&self.core, |core| core.set_drawing(drawing, monotonic_ns()));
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
