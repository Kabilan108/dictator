//! Runs the input sources of one recording and turns what they saw into the
//! bundle's events.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::{CursorSample, Event, Target, WindowEntry, WindowSnapshot};
use crate::capture::protocol::KeyDisplay;

use super::cursor::{self, OnMoved, StopSignal};
use super::devices::{Batch, Devices, Input};
use super::display::{KeyItem, KeyLog};
use super::keymap::Keymap;
use super::keys::{Decided, DrawKey, KeyInput, Keys, Motion, Shortcuts, Typing};
use super::live::{Live, LiveFeed, PointerPosition};
use super::niri::{self, Change, Desktop, Follower};
use super::pointer::PointerLog;
use super::settings::{self, InputSettings, RepeatRate, Xkb};
use super::space::{TargetSpace, overlap_fraction};

/// How long starting waits for a source that does not answer.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// Held this long, the draw key draws; the overlay goes by the same time.
const DRAW_HOLD_NS: u64 = 250_000_000;
/// What happened this close to the start, a pause, a resume or the stop
/// belongs to neither side: clocks and threads are not that exact.
const MARGIN_NS: u64 = 2_000_000;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub target: Target,
    pub keys: KeyDisplay,
    pub draw_key: DrawKey,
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

/// Everything recorded and published passes through here, under one lock and
/// behind the gates.
struct Core {
    target: Target,
    space: Option<TargetSpace>,
    draw_key: DrawKey,
    draw_hold: Option<DrawHold>,
    /// Closed in a pause and after the stop.
    recording: Gate,
    /// Closed while drawing as well: buttons, wheel and keys are the pen's.
    listening: Gate,
    drawing: bool,
    ended: bool,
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
    windows: Vec<(u64, Vec<WindowEntry>)>,
}

impl Core {
    fn new(target: Target, draw_key: DrawKey, space: Option<TargetSpace>) -> Self {
        Self {
            target,
            space,
            draw_key,
            draw_hold: None,
            recording: Gate::default(),
            listening: Gate::default(),
            drawing: false,
            ended: false,
            spans: Vec::new(),
            epoch: 0,
            feed: LiveFeed::default(),
            warnings: Vec::new(),
            here: None,
            pointer: PointerLog::default(),
            shown: KeyLog::default(),
            current: Vec::new(),
            windows: Vec::new(),
        }
    }

    fn warn(&mut self, warning: String) {
        tracing::warn!("{warning}");
        self.warnings.push(warning);
    }

    /// Lets go of everything that is under way.
    fn pause(&mut self, at_ns: u64) {
        let Some(since) = self.recording.0.take() else {
            return;
        };
        self.spans.push((since, at_ns));
        self.listening = Gate::default();
        self.epoch += 1;
        self.forget_draw_key(at_ns);
        self.pointer.forget();
        let closed = self.shown.close();
        self.push_item(closed);
    }

    /// Opens the next span, with the pointer and the windows as they are now.
    fn resume(&mut self, at_ns: u64) {
        if self.recording.0.is_some() || self.ended {
            return;
        }
        self.recording = Gate(Some(at_ns));
        if !self.drawing {
            self.listening = self.recording;
        }
        self.epoch += 1;
        self.sample_pointer(at_ns + MARGIN_NS);
        self.feed.push(Live::Pointer(self.here));
        self.sample_windows(at_ns + MARGIN_NS);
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
        self.listening = if drawing || self.recording.0.is_none() {
            Gate::default()
        } else {
            Gate(Some(at_ns))
        };
        if drawing {
            self.pointer.abandon_presses();
            let closed = self.shown.close();
            self.push_item(closed);
        }
    }

    fn sample_pointer(&mut self, at_ns: u64) {
        self.pointer.forget();
        let here = self.here.map(|here| PointerPosition { at_ns, ..here });
        self.pointer.moved(here, at_ns);
    }

    fn pointer_moved(&mut self, pixels: Option<(i32, i32)>, at_ns: u64) {
        let Some(space) = self.space else { return };
        self.here = pixels.map(|(x, y)| space.position(x, y, at_ns));
        if !self.recording.admits(at_ns) {
            // Too close to the start of the span to be a move in it: it only
            // corrects where the span starts.
            if let Some(since) = self.recording.0 {
                self.sample_pointer(since + MARGIN_NS);
            }
            return;
        }
        self.feed.push(Live::Pointer(self.here));
        for (button, at) in self.pointer.moved(self.here, at_ns) {
            self.feed.push(Live::Button {
                button,
                pressed: true,
                at,
            });
        }
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Button {
                button,
                pressed,
                at_ns,
            } if self.listening.admits(at_ns) => {
                let at = if pressed {
                    self.pointer.pressed(button, at_ns)
                } else {
                    self.pointer.released(button, at_ns)
                };
                if let Some(at) = at {
                    self.feed.push(Live::Button {
                        button,
                        pressed,
                        at,
                    });
                }
            }
            Input::Wheel { dx, dy, at_ns } if self.listening.admits(at_ns) => {
                self.pointer.scrolled(dx, dy, at_ns);
            }
            Input::Key(KeyInput {
                device,
                code,
                motion,
                at_ns,
            }) if code == self.draw_key.0 && self.recording.admits(at_ns) => match motion {
                Motion::Press if self.draw_hold.is_none() => {
                    self.draw_hold = Some(DrawHold {
                        device,
                        since_ns: at_ns,
                        cancelled: false,
                    });
                    self.feed.push(Live::DrawKey {
                        pressed: true,
                        at_ns,
                    });
                }
                Motion::Release if self.draw_hold.take().is_some() => {
                    self.feed.push(Live::DrawKey {
                        pressed: false,
                        at_ns,
                    });
                }
                _ => {}
            },
            Input::Key(KeyInput {
                motion: Motion::Press,
                at_ns,
                ..
            })
            | Input::AnotherKey { at_ns }
                if self.listening.admits(at_ns) =>
            {
                self.cancel_draw_key(at_ns);
            }
            Input::Lost { device, at_ns } => {
                // It may have held a button down.
                self.pointer.abandon_presses();
                if self
                    .draw_hold
                    .as_ref()
                    .is_some_and(|hold| hold.device == device)
                {
                    self.forget_draw_key(at_ns);
                }
            }
            _ => {}
        }
    }

    fn cancel_draw_key(&mut self, at_ns: u64) {
        if let Some(hold) = &mut self.draw_hold
            && !hold.cancelled
            && at_ns < hold.since_ns + DRAW_HOLD_NS
        {
            hold.cancelled = true;
            self.feed.push(Live::DrawKeyCancelled { at_ns });
        }
    }

    /// Its release will not be heard. The cancel keeps a short press from
    /// being a tap, the release ends a long one.
    fn forget_draw_key(&mut self, at_ns: u64) {
        if let Some(hold) = self.draw_hold.take() {
            if !hold.cancelled {
                self.feed.push(Live::DrawKeyCancelled { at_ns });
            }
            self.feed.push(Live::DrawKey {
                pressed: false,
                at_ns,
            });
        }
    }

    fn show(&mut self, decided: Decided) {
        let Decided {
            shown,
            times,
            at_ns,
        } = decided;
        for _ in 0..times {
            for item in self.shown.show(shown.clone(), at_ns) {
                self.feed.push(Live::Keys(item));
            }
        }
    }

    fn push_item(&self, item: Option<KeyItem>) {
        if let Some(item) = item {
            self.feed.push(Live::Keys(item));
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
        if self.recording.admits(at_ns) {
            self.sample_windows(at_ns);
        } else if let Some(since) = self.recording.0 {
            self.sample_windows(since + MARGIN_NS);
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

    fn finish(self, clock: &CaptureClock) -> Collected {
        let recorded = |at_ns: u64| {
            self.spans
                .iter()
                .any(|&(from, to)| at_ns >= from + MARGIN_NS && at_ns + MARGIN_NS <= to)
        };
        let kept = |at_ns: u64| clear_of_pauses(clock, at_ns).filter(|_| recorded(at_ns));
        let (mut events, cursor) = self.pointer.finish(&kept);
        events.extend(self.shown.events(&kept));
        let windows = settle(self.windows, clock.start_ns() + MARGIN_NS, &kept);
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
    states: Vec<(u64, Vec<WindowEntry>)>,
    first_ns: u64,
    kept: &dyn Fn(u64) -> Option<u64>,
) -> Vec<WindowSnapshot> {
    let mut settled: Vec<WindowSnapshot> = Vec::with_capacity(states.len());
    for (at_ns, windows) in states {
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
            .is_none_or(|last| !same_windows(&last.windows, &windows))
        {
            settled.push(WindowSnapshot { t, windows });
        }
    }
    settled
}

/// News for the thread that reads devices; xkbcommon's and libinput's state
/// cannot be shared between threads.
#[derive(Default)]
struct DeviceNews {
    /// How many layouts niri has, and which is active.
    layout: Option<(usize, u32)>,
    /// niri may use another keyboard layout by now.
    layout_in_doubt: bool,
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

/// How to read keys; what a thread needs to make its `Keys`.
struct KeySetup {
    display: KeyDisplay,
    /// The layout niri gives physical keyboards, when that is known.
    layout: Option<Xkb>,
    repeat: RepeatRate,
}

impl KeySetup {
    fn build(&self) -> Option<Keys> {
        match self.display {
            KeyDisplay::Off => None,
            KeyDisplay::Shortcuts => {
                let keymap = self.layout.as_ref().and_then(Keymap::compile);
                Some(Keys::Shortcuts(Shortcuts::new(keymap)))
            }
            KeyDisplay::All => {
                let keymap = self
                    .layout
                    .as_ref()
                    .and_then(Keymap::compile)
                    .or_else(|| Keymap::compile(&Xkb::default()))?;
                Some(Keys::All(Box::new(Typing::new(keymap, self.repeat))))
            }
        }
    }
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
    fn new(keys: Option<Keys>, news: Arc<Mutex<DeviceNews>>, core: Arc<Mutex<Core>>) -> Self {
        Self {
            keys,
            epoch: 0,
            touchpads_on: true,
            news,
            core,
        }
    }

    /// Hands a batch in and shows what can be decided, now that nothing up to
    /// `looked_ns` is missing.
    fn take(&mut self, batch: &mut Batch, looked_ns: u64) {
        let news = std::mem::take(&mut *lock(&self.news));
        self.touchpads_on = news.touchpads_on.unwrap_or(self.touchpads_on);
        let (keys, epoch) = (&mut self.keys, &mut self.epoch);
        update(&self.core, |core| {
            if let Some(keys) = keys.as_mut() {
                if let Some((count, active)) = news.layout {
                    keys.set_layout(count, active);
                }
                if let Keys::Shortcuts(shortcuts) = keys
                    && news.layout_in_doubt
                    && shortcuts.has_keymap()
                {
                    shortcuts.distrust();
                    core.warn(
                        "niri read its config again, so shortcuts with letters stay hidden \
                         for the rest of this recording."
                            .into(),
                    );
                }
                if *epoch != core.epoch {
                    *epoch = core.epoch;
                    keys.forget();
                }
            }
            batch.take(|input| {
                core.input(input);
                let Some(keys) = keys.as_mut() else {
                    return;
                };
                match input {
                    Input::Key(key) if core.listening.admits(key.at_ns) => keys.input(key),
                    Input::Lost { device, at_ns } => keys.lost(device, at_ns),
                    Input::Locks { caps, num } => {
                        if let Keys::All(typing) = keys {
                            typing.set_locks(caps, num);
                        }
                    }
                    _ => {}
                }
            });
            if let Some(keys) = keys.as_mut() {
                for decided in keys.decide(looked_ns) {
                    core.show(decided);
                }
            }
            let closed = core.shown.expire(looked_ns);
            core.push_item(closed);
        });
    }

    /// `pointers` are niri's settings, or `None` to leave libinput out.
    fn run(
        mut self,
        directory: &Path,
        display: KeyDisplay,
        pointers: Option<InputSettings>,
        stop: &StopSignal,
        ready: &mpsc::Sender<()>,
    ) {
        let mut batch = Batch::default();
        let draw_key = lock(&self.core).draw_key;
        let mut devices = Devices::open(directory, pointers, display, draw_key, &mut batch);
        {
            let mut core = lock(&self.core);
            if let Some(warning) = devices.warning() {
                core.warn(warning);
            }
            if let Some(Keys::Shortcuts(shortcuts)) = &self.keys
                && !shortcuts.has_keymap()
            {
                core.warn(
                    "Could not tell which keyboard layout niri uses, \
                     so shortcuts with letters stay hidden."
                        .into(),
                );
            }
        }
        let _ = ready.send(());
        loop {
            let decide_ns = self.keys.as_mut().and_then(Keys::next_ns);
            let close_ns = lock(&self.core).shown.deadline_ns();
            let timeout = decide_ns
                .into_iter()
                .chain(close_ns)
                .min()
                .map(|at| Duration::from_nanos(at.saturating_sub(monotonic_ns())));
            let Some(looked_ns) = devices.wait(stop.raw(), timeout, &mut batch) else {
                return;
            };
            self.take(&mut batch, looked_ns);
            devices.set_touchpads(self.touchpads_on);
        }
    }
}

/// Where the sources are; tests point these elsewhere.
struct Places {
    niri: Option<PathBuf>,
    wayland: Option<PathBuf>,
    devices: PathBuf,
    /// Where niri's config may be; `None` asks the running niri.
    config: Option<Vec<PathBuf>>,
    /// libinput finds devices by itself, so tests leave it out.
    libinput: bool,
}

impl Places {
    fn session() -> Self {
        Self {
            niri: niri::socket_path().ok(),
            wayland: cursor::display_path(),
            devices: "/dev/input".into(),
            config: None,
            libinput: true,
        }
    }
}

/// The input sources of one recording. Dropping it stops them.
pub struct Collector {
    core: Arc<Mutex<Core>>,
    feed: LiveFeed,
    threads: Threads,
}

#[derive(Default)]
struct Threads {
    stop: Option<Arc<StopSignal>>,
    /// Shut down to end a thread that waits for the other side.
    sockets: Vec<UnixStream>,
    running: Vec<JoinHandle<()>>,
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
        if let Some(stop) = &self.stop {
            stop.send();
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
    /// stops a recording. Blocks briefly, at most a few seconds when a source
    /// does not answer.
    pub fn start(options: Options) -> Self {
        Self::start_in(options, Places::session())
    }

    fn start_in(options: Options, places: Places) -> Self {
        let mut warnings = Vec::new();
        let follower = places
            .niri
            .ok_or_else(|| "NIRI_SOCKET is not set".to_owned())
            .and_then(|socket| Follower::connect(&socket).map_err(|error| error.to_string()))
            .map_err(|error| {
                warnings.push(format!(
                    "Could not follow niri ({error}), \
                     so this recording has no clicks, pointer or windows."
                ));
            })
            .ok();
        // After connecting: from here on niri tells when its config changes.
        let config = places
            .config
            .unwrap_or_else(|| settings::config_paths(follower.as_ref().and_then(Follower::pid)));
        let settings = InputSettings::load(&config);
        if let Err(error) = &settings
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warnings.push(
                "Could not read niri's config, so touchpad taps and scrolling follow \
                 niri's defaults."
                    .into(),
            );
        }
        let layout = settings
            .as_ref()
            .ok()
            .filter(|_| options.keys != KeyDisplay::Off)
            .filter(|_| follower.as_ref().is_some_and(Follower::config_is_current))
            .and_then(InputSettings::physical_layout);
        let settings = settings.unwrap_or_else(|_| InputSettings::of_niri());
        let keys = KeySetup {
            display: options.keys,
            layout,
            repeat: settings.repeat,
        };

        let output = follower
            .as_ref()
            .and_then(|follower| follower.desktop().output(&options.target.output));
        let space = output
            .map(|output| TargetSpace::new(&options.target, (output.frame.x, output.frame.y)));
        let output_name = options.target.output.clone();
        let core = Core::new(options.target, options.draw_key, space);
        let mut collector = Self {
            feed: core.feed.clone(),
            core: Arc::new(Mutex::new(core)),
            threads: Threads::default(),
        };
        let news = Arc::new(Mutex::new(DeviceNews::default()));
        let pointers = places.libinput.then_some(settings);
        let started = [
            follower.map_or(Ok(()), |follower| collector.follow_niri(follower, &news)),
            collector.follow_devices(
                (places.wayland, output_name),
                (places.devices, pointers),
                keys,
                news,
            ),
        ];
        warnings.extend(started.into_iter().filter_map(Result::err));
        update(&collector.core, |core| {
            for warning in warnings {
                core.warn(warning);
            }
            core.resume(monotonic_ns());
        });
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
        self.threads.sockets.push(
            follower
                .stopper()
                .map_err(|error| format!("Could not follow niri's windows: {error}."))?,
        );
        let (core, news) = (Arc::clone(&self.core), Arc::clone(news));
        self.threads.spawn("windows", move || {
            while let Ok(change) = follower.next() {
                match change {
                    Change::Windows => update(&core, |core| {
                        core.windows_changed(follower.desktop(), monotonic_ns());
                    }),
                    Change::Layouts => lock(&news).layout = layout(follower.desktop()),
                    Change::Touchpad(on) => lock(&news).touchpads_on = Some(on),
                    Change::Config => lock(&news).layout_in_doubt = true,
                    Change::Nothing => {}
                }
            }
            // Nobody would tell of a new config any more.
            lock(&news).layout_in_doubt = true;
        })
    }

    fn follow_devices(
        &mut self,
        (display, output): (Option<PathBuf>, String),
        (directory, pointers): (PathBuf, Option<InputSettings>),
        keys: KeySetup,
        news: Arc<Mutex<DeviceNews>>,
    ) -> Result<(), String> {
        let stop = StopSignal::new()
            .map_err(|error| format!("Could not start following input: {error}."))?;
        let stop = Arc::new(stop);
        self.threads.stop = Some(Arc::clone(&stop));
        if let Err(warning) = self.follow_pointer(display, output, &stop) {
            lock(&self.core).warn(warning);
        }
        let core = Arc::clone(&self.core);
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("keys", move || {
            let reader = KeyReader::new(keys.build(), news, core);
            reader.run(&directory, keys.display, pointers, &stop, &ready);
        })?;
        is_ready
            .recv_timeout(START_TIMEOUT)
            .map_err(|_| "Reading keyboards and mice took too long to start.".into())
    }

    fn follow_pointer(
        &mut self,
        display: Option<PathBuf>,
        output: String,
        stop: &Arc<StopSignal>,
    ) -> Result<(), String> {
        let missing = "Could not connect to the Wayland compositor, \
                       so this recording has no clicks or pointer.";
        let (connection, interrupt) = display
            .and_then(|path| cursor::connect(&path, START_TIMEOUT).ok())
            .ok_or(missing)?;
        let (core, stop) = (Arc::clone(&self.core), Arc::clone(stop));
        let on_moved: OnMoved = Box::new(move |pixels| {
            update(&core, |core| core.pointer_moved(pixels, monotonic_ns()));
        });
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("pointer", move || {
            cursor::run(&connection, output, stop.raw(), &ready, on_moved);
        })?;
        let result = match is_ready.recv_timeout(START_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                let _ = interrupt.shutdown(Shutdown::Both);
                Err("The Wayland compositor took too long to answer, \
                     so this recording has no clicks or pointer."
                    .into())
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err("Following the pointer stopped while starting.".into())
            }
        };
        self.threads.sockets.push(interrupt);
        result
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
        update(&self.core, |core| core.pause(monotonic_ns()));
    }

    /// Call after resuming the clock.
    pub fn resume(&self) {
        update(&self.core, |core| core.resume(monotonic_ns()));
    }

    /// While drawing, buttons, wheel and keys belong to the overlay's tools:
    /// they are neither recorded nor reported, except the draw key.
    pub fn set_drawing(&self, drawing: bool) {
        update(&self.core, |core| core.set_drawing(drawing, monotonic_ns()));
    }

    pub fn stop(self, clock: &CaptureClock) -> Collected {
        let Self { core, threads, .. } = self;
        // Before the threads end: they may still have input to hand in.
        update(&core, |core| core.stop(monotonic_ns()));
        drop(threads);
        let empty = Core::new(Target::default(), DrawKey::default(), None);
        std::mem::replace(&mut *lock(&core), empty).finish(clock)
    }
}

#[cfg(test)]
#[path = "collector_tests.rs"]
mod tests;
