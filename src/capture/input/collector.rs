//! Runs the input sources of one recording and turns what they saw into the
//! bundle's events.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use wayland_client::Connection;

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::{CursorSample, Event, Target, WindowEntry, WindowSnapshot};
use crate::capture::protocol::KeyDisplay;

use super::cursor::{self, OnSeen, Seen, StopSignal};
use super::devices::{Batch, Devices, Input};
use super::display::{KeyItem, KeyLog};
use super::keys::{DrawKey, KeyInput, KeyTracker, Motion, RepeatRate, Showing, Shown};
use super::live::{Live, LiveFeed, PointerPosition};
use super::niri::{self, Change, Desktop, Follower, Layouts};
use super::pointer::PointerLog;
use super::settings::{self, InputSettings, Xkb};
use super::space::{TargetSpace, overlap_fraction};

/// How long starting waits for a source that does not answer.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// Held this long, the draw key draws; the overlay goes by the same time.
const DRAW_HOLD_NS: u64 = 250_000_000;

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

/// Spans of monotonic time, the last one perhaps still going.
#[derive(Default)]
struct Spans(Vec<(u64, Option<u64>)>);

impl Spans {
    fn open(&mut self, at_ns: u64) {
        if !matches!(self.0.last(), Some((_, None))) {
            self.0.push((at_ns, None));
        }
    }

    fn close(&mut self, at_ns: u64) {
        if let Some((_, until @ None)) = self.0.last_mut() {
            *until = Some(at_ns);
        }
    }

    fn contain(&self, at_ns: u64) -> bool {
        self.0
            .iter()
            .any(|&(from, until)| at_ns >= from && until.is_none_or(|until| at_ns < until))
    }
}

/// The draw key while it is down.
struct DrawHold {
    since_ns: u64,
    cancelled: bool,
}

/// Everything is judged by when it happened, not by when it was read: an
/// event from a pause can be read after it.
struct Core {
    target: Target,
    space: Option<TargetSpace>,
    keys: KeyDisplay,
    draw_key: DrawKey,
    draw_hold: Option<DrawHold>,
    paused: Spans,
    drawing: Spans,
    ended_ns: Option<u64>,
    feed: LiveFeed,
    /// Where the pointer is, pause or not.
    here: Option<PointerPosition>,
    pointer: PointerLog,
    shown: KeyLog,
    /// The windows on the target now, pause or not.
    current: Vec<WindowEntry>,
    windows: Vec<(u64, Vec<WindowEntry>)>,
    /// When each window on the target took focus.
    focused: Vec<(u64, WindowEntry)>,
}

impl Core {
    fn new(options: Options, space: Option<TargetSpace>) -> Self {
        Self {
            target: options.target,
            space,
            keys: options.keys,
            draw_key: options.draw_key,
            draw_hold: None,
            paused: Spans::default(),
            drawing: Spans::default(),
            ended_ns: None,
            feed: LiveFeed::default(),
            here: None,
            pointer: PointerLog::default(),
            shown: KeyLog::default(),
            current: Vec::new(),
            windows: Vec::new(),
            focused: Vec::new(),
        }
    }

    fn records(&self, at_ns: u64) -> bool {
        self.ended_ns.is_none_or(|ended| at_ns < ended) && !self.paused.contain(at_ns)
    }

    /// Whether buttons, wheel and keys then were meant for an app.
    fn listens(&self, at_ns: u64) -> bool {
        self.records(at_ns) && !self.drawing.contain(at_ns)
    }

    fn pause(&mut self, at_ns: u64) {
        self.paused.open(at_ns);
        self.pointer.forget();
        self.release_draw_key(at_ns);
        let closed = self.shown.close();
        self.push_item(closed);
    }

    /// Takes stock of what changed unrecorded.
    fn resume(&mut self, at_ns: u64) {
        self.paused.close(at_ns);
        if let Some(here) = self.here {
            self.pointer
                .moved(Some(PointerPosition { at_ns, ..here }), at_ns);
        }
        self.snapshot(at_ns);
    }

    fn set_drawing(&mut self, drawing: bool, at_ns: u64) {
        if drawing {
            self.drawing.open(at_ns);
            self.pointer.abandon_presses();
            let closed = self.shown.close();
            self.push_item(closed);
        } else {
            self.drawing.close(at_ns);
        }
    }

    fn pointer_moved(&mut self, pixels: Option<(i32, i32)>, at_ns: u64) {
        let Some(space) = self.space else { return };
        self.here = pixels.map(|(x, y)| space.position(x, y, at_ns));
        self.feed.push(Live::Pointer(self.here));
        if !self.records(at_ns) {
            return;
        }
        for (button, at) in self.pointer.moved(self.here, at_ns) {
            self.feed.push(Live::Button {
                button,
                pressed: true,
                at,
            });
        }
    }

    fn input(&mut self, input: &Input) {
        match *input {
            Input::Button {
                button,
                pressed,
                at_ns,
            } if self.listens(at_ns) => {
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
            Input::Wheel { dx, dy, at_ns } if self.listens(at_ns) => {
                self.pointer.scrolled(dx, dy, at_ns);
            }
            Input::Key(KeyInput {
                code,
                motion,
                at_ns,
                ..
            }) if code == self.draw_key.0 && self.records(at_ns) => match motion {
                Motion::Press if self.draw_hold.is_none() => {
                    self.draw_hold = Some(DrawHold {
                        since_ns: at_ns,
                        cancelled: false,
                    });
                    self.feed.push(Live::DrawKey {
                        pressed: true,
                        at_ns,
                    });
                }
                Motion::Release => self.release_draw_key(at_ns),
                _ => {}
            },
            Input::Key(KeyInput {
                motion: Motion::Press,
                at_ns,
                ..
            }) if self.listens(at_ns) => self.cancel_draw_key(at_ns),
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

    fn release_draw_key(&mut self, at_ns: u64) {
        if self.draw_hold.take().is_some() {
            self.feed.push(Live::DrawKey {
                pressed: false,
                at_ns,
            });
        }
    }

    /// `Off` whenever a key from then must not be kept, so that it is dropped
    /// unread.
    fn key_mode(&self, at_ns: u64) -> KeyDisplay {
        if self.listens(at_ns) {
            self.keys
        } else {
            KeyDisplay::Off
        }
    }

    fn show(&mut self, shown: &Shown, times: u32, at_ns: u64) {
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
        if self.records(at_ns) {
            self.snapshot(at_ns);
        }
    }

    fn snapshot(&mut self, at_ns: u64) {
        if let Some(focused) = self.current.iter().find(|window| window.focused)
            && self
                .focused
                .last()
                .is_none_or(|(_, last)| last.id != focused.id)
        {
            self.focused.push((at_ns, focused.clone()));
        }
        if self
            .windows
            .last()
            .is_none_or(|(_, last)| !same_windows(last, &self.current))
        {
            self.windows.push((at_ns, self.current.clone()));
        }
    }

    fn finish(self, clock: &CaptureClock) -> Collected {
        let (mut events, cursor) = self.pointer.finish(clock);
        events.extend(self.shown.events(clock));
        events.extend(
            settle(self.focused, clock, |a, b| a.id == b.id)
                .into_iter()
                .map(|(t, window)| Event::AppChange {
                    t,
                    app: window.app,
                    title: Some(window.title).filter(|title| !title.is_empty()),
                }),
        );
        events.sort_by_key(Event::time);
        let windows = settle(self.windows, clock, |a, b| same_windows(a, b))
            .into_iter()
            .map(|(t, windows)| WindowSnapshot { t, windows })
            .collect();
        Collected {
            events,
            cursor,
            windows,
        }
    }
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

/// Unlike an event, a state that began before the recording or in a pause
/// still holds when recording goes on, so the last such state moves there.
/// From a pause that never ended nothing is kept.
fn settle<T>(
    states: Vec<(u64, T)>,
    clock: &CaptureClock,
    same: impl Fn(&T, &T) -> bool,
) -> Vec<(u64, T)> {
    let end = clock.elapsed_ms(u64::MAX);
    let mut settled: Vec<(u64, T)> = Vec::with_capacity(states.len());
    for (at_ns, state) in states {
        let t = clock.elapsed_ms(at_ns);
        let in_last_pause = clock.is_paused() && at_ns >= clock.start_ns() && t == end;
        if in_last_pause && clock.at_ns(at_ns).is_none() {
            continue;
        }
        if settled.last().is_some_and(|(last, _)| *last == t) {
            settled.pop();
        }
        if settled.last().is_none_or(|(_, last)| !same(last, &state)) {
            settled.push((t, state));
        }
    }
    settled
}

/// News for the thread that reads devices; xkbcommon's and libinput's state
/// cannot be shared between threads.
#[derive(Default)]
struct DeviceNews {
    /// Every keymap announced since the last look: the last one can be a
    /// virtual keyboard's.
    keymaps: Vec<String>,
    repeat: Option<RepeatRate>,
    layouts: Option<Layouts>,
    /// The layout niri is configured with, once that was looked up.
    configured: Option<Option<Xkb>>,
    /// That is being looked up again.
    doubt: bool,
    lost: bool,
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

/// Feeds devices into the core, on the thread that reads them.
struct KeyReader {
    tracker: KeyTracker,
    layouts: Layouts,
    touchpads_on: bool,
    news: Arc<Mutex<DeviceNews>>,
    core: Arc<Mutex<Core>>,
}

impl KeyReader {
    fn new(news: Arc<Mutex<DeviceNews>>, core: Arc<Mutex<Core>>) -> Self {
        Self {
            tracker: KeyTracker::new(),
            layouts: Layouts::default(),
            touchpads_on: true,
            news,
            core,
        }
    }

    fn catch_up(&mut self) {
        let news = std::mem::take(&mut *lock(&self.news));
        if let Some(repeat) = news.repeat {
            self.tracker.set_repeat(repeat);
        }
        self.touchpads_on = news.touchpads_on.unwrap_or(self.touchpads_on);
        let mut changed = !news.keymaps.is_empty() || news.configured.is_some();
        for keymap in news.keymaps {
            self.tracker.announce(keymap);
        }
        if news.doubt {
            self.tracker.doubt();
        }
        if let Some(configured) = news.configured {
            self.tracker.set_configured(configured);
        }
        if news.lost {
            self.tracker.lose_session();
        }
        if let Some(layouts) = news.layouts {
            self.layouts = layouts;
            changed = true;
        }
        if changed {
            self.tracker
                .set_active_layout(&self.layouts.names, self.layouts.current_idx);
        }
    }

    fn take(&mut self, batch: &mut Batch) {
        self.catch_up();
        let certain = batch.is_certain();
        let tracker = &mut self.tracker;
        update(&self.core, |core| {
            batch.take(|input| {
                core.input(&input);
                match input {
                    Input::Key(key) => {
                        let showing = Showing {
                            mode: core.key_mode(key.at_ns),
                            draw_key: core.draw_key,
                            certain,
                        };
                        if let Some((shown, times)) = tracker.key(key, showing) {
                            core.show(&shown, times, key.at_ns);
                        }
                    }
                    Input::Locks { caps, num } => tracker.set_locks(caps, num),
                    _ => {}
                }
            });
            let closed = core.shown.expire(monotonic_ns());
            core.push_item(closed);
        });
    }

    /// The draw key counts as followed, so that losing its keyboard lets go
    /// of it.
    fn followed(&self) -> Vec<u16> {
        let draw_key = lock(&self.core).draw_key.0;
        self.tracker.modifier_codes().chain([draw_key]).collect()
    }

    /// `config` is where niri's settings may be; without it libinput, which
    /// finds devices by itself, stays out.
    fn run(
        mut self,
        directory: &Path,
        config: Option<&[PathBuf]>,
        stop: &StopSignal,
        ready: &mpsc::Sender<Vec<String>>,
    ) {
        self.catch_up();
        let mut warnings = Vec::new();
        let settings = config.map(|paths| {
            InputSettings::load(paths).unwrap_or_else(|error| {
                if error.kind() != std::io::ErrorKind::NotFound {
                    warnings.push(
                        "Could not read niri's input settings, so touchpad taps and \
                         scrolling follow niri's defaults."
                            .into(),
                    );
                }
                InputSettings::of_niri()
            })
        });
        let mut batch = Batch::default();
        let followed = self.followed().into_iter();
        let mut devices = Devices::open(directory, settings, followed, &mut batch);
        self.take(&mut batch);
        warnings.extend(devices.warning());
        let keys = lock(&self.core).keys;
        if keys != KeyDisplay::Off && !self.tracker.has_layout() {
            warnings.push("Found no keyboard layout, so this recording shows no keys.".into());
        } else if keys == KeyDisplay::Shortcuts && !self.tracker.is_confirmed() {
            warnings.push(
                "Could not confirm the keyboard layout, so shortcuts with letters stay hidden."
                    .into(),
            );
        }
        let _ = ready.send(warnings);
        loop {
            let deadline = lock(&self.core).shown.deadline_ns();
            let timeout =
                deadline.map(|at| Duration::from_nanos(at.saturating_sub(monotonic_ns())));
            if !devices.wait(stop.raw(), timeout, &mut batch) {
                return;
            }
            self.take(&mut batch);
            devices.set_touchpads(self.touchpads_on);
            if devices.follow(self.followed().into_iter(), &mut batch) {
                self.take(&mut batch);
            }
        }
    }
}

/// Where the sources are; tests point these elsewhere.
struct Places {
    niri: Option<PathBuf>,
    wayland: Option<UnixStream>,
    devices: PathBuf,
    /// Where niri's config may be; `None` keeps libinput out of tests.
    config: Option<Vec<PathBuf>>,
    /// Finds out niri's configured layout.
    layout: LayoutSource,
}

type LayoutSource = Box<dyn Fn() -> Option<Xkb> + Send>;

impl Places {
    fn session() -> Self {
        Self {
            niri: niri::socket_path().ok(),
            wayland: cursor::connect().ok(),
            devices: "/dev/input".into(),
            config: Some(settings::config_paths()),
            layout: Box::new(|| settings::physical_layout(&settings::config_paths())),
        }
    }
}

/// The input sources of one recording. Dropping it stops them.
pub struct Collector {
    core: Arc<Mutex<Core>>,
    feed: LiveFeed,
    warnings: Vec<String>,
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
        let output = follower
            .as_ref()
            .and_then(|follower| follower.desktop().output(&options.target.output));
        let space = output
            .map(|output| TargetSpace::new(&options.target, (output.frame.x, output.frame.y)));
        let output_name = options.target.output.clone();
        let core = Core::new(options, space);
        let feed = core.feed.clone();
        let mut collector = Self {
            core: Arc::new(Mutex::new(core)),
            feed,
            warnings,
            threads: Threads::default(),
        };
        let news = Arc::new(Mutex::new(DeviceNews {
            configured: follower.as_ref().map(|_| (places.layout)()),
            ..DeviceNews::default()
        }));
        let started = [
            follower.map_or(Ok(()), |follower| {
                collector.follow_niri(follower, places.layout, &news)
            }),
            collector.follow_devices(
                places.wayland,
                output_name,
                (places.devices, places.config),
                news,
            ),
        ];
        collector
            .warnings
            .extend(started.into_iter().filter_map(Result::err));
        for warning in &collector.warnings {
            tracing::warn!("{warning}");
        }
        collector
    }

    fn follow_niri(
        &mut self,
        mut follower: Follower,
        layout: LayoutSource,
        news: &Arc<Mutex<DeviceNews>>,
    ) -> Result<(), String> {
        update(&self.core, |core| {
            core.windows_changed(follower.desktop(), monotonic_ns());
        });
        lock(news).layouts = Some(follower.desktop().layouts().clone());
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
                    Change::Layouts => {
                        lock(&news).layouts = Some(follower.desktop().layouts().clone());
                    }
                    Change::Touchpad(on) => lock(&news).touchpads_on = Some(on),
                    Change::Config => {
                        {
                            let mut news = lock(&news);
                            news.doubt = true;
                            news.configured = None;
                        }
                        let configured = layout();
                        lock(&news).configured = Some(configured);
                    }
                    Change::Nothing => {}
                }
            }
            lock(&news).lost = true;
        })
    }

    /// The Wayland thread goes first: the keymap it finds decides what the
    /// first key means.
    fn follow_devices(
        &mut self,
        wayland: Option<UnixStream>,
        output: String,
        (directory, config): (PathBuf, Option<Vec<PathBuf>>),
        news: Arc<Mutex<DeviceNews>>,
    ) -> Result<(), String> {
        let stop = StopSignal::new()
            .map_err(|error| format!("Could not start following input: {error}."))?;
        let stop = Arc::new(stop);
        self.threads.stop = Some(Arc::clone(&stop));
        if let Err(warning) = self.follow_pointer(wayland, output, &stop, &news) {
            self.warnings.push(warning);
        }
        let reader_core = Arc::clone(&self.core);
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("keys", move || {
            KeyReader::new(news, reader_core).run(&directory, config.as_deref(), &stop, &ready);
        })?;
        match is_ready.recv_timeout(START_TIMEOUT) {
            Ok(warnings) => {
                self.warnings.extend(warnings);
                Ok(())
            }
            Err(_) => Err("Reading keyboards and mice took too long to start.".into()),
        }
    }

    fn follow_pointer(
        &mut self,
        wayland: Option<UnixStream>,
        output: String,
        stop: &Arc<StopSignal>,
        news: &Arc<Mutex<DeviceNews>>,
    ) -> Result<(), String> {
        let missing = "Could not connect to the Wayland compositor, \
                       so this recording has no clicks or pointer.";
        let socket = wayland.ok_or(missing)?;
        let interrupt = socket.try_clone().map_err(|_| missing)?;
        let connection = Connection::from_socket(socket).map_err(|_| missing)?;
        let (core, news, stop) = (Arc::clone(&self.core), Arc::clone(news), Arc::clone(stop));
        let on_seen: OnSeen = Box::new(move |seen| match seen {
            Seen::Pointer(pixels) => update(&core, |core| {
                core.pointer_moved(pixels, monotonic_ns());
            }),
            Seen::Keymap(keymap) => lock(&news).keymaps.push(keymap),
            Seen::Repeat(repeat) => lock(&news).repeat = Some(repeat),
        });
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("pointer", move || {
            cursor::run(&connection, output, stop.raw(), &ready, on_seen);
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

    /// What this recording goes without, ready to show.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Call with the recording's pause. Nothing that happens until `resume`
    /// is kept, however late it is read.
    pub fn pause(&self) {
        update(&self.core, |core| core.pause(monotonic_ns()));
    }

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
        // Before the threads end: they may still have older input to hand in.
        lock(&core).ended_ns = Some(monotonic_ns());
        drop(threads);
        let empty = Core::new(Options::default(), None);
        std::mem::replace(&mut *lock(&core), empty).finish(clock)
    }
}

#[cfg(test)]
#[path = "collector_tests.rs"]
mod tests;
