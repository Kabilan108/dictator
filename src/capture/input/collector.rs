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
use super::devices::{Devices, Input};
use super::display::{KeyItem, KeyLog};
use super::keys::{DrawKey, KeyTracker, Motion, RepeatRate, Shown};
use super::live::{Live, LiveFeed};
use super::niri::{self, Change, Desktop, Follower, Layouts};
use super::pointer::PointerLog;
use super::space::{TargetSpace, overlap_fraction};

/// How long starting waits for a source that does not answer.
const START_TIMEOUT: Duration = Duration::from_secs(2);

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

struct Core {
    target: Target,
    space: Option<TargetSpace>,
    keys: KeyDisplay,
    draw_key: DrawKey,
    draw_down: bool,
    paused: bool,
    drawing: bool,
    feed: LiveFeed,
    pointer: PointerLog,
    shown: KeyLog,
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
            draw_down: false,
            paused: false,
            drawing: false,
            feed: LiveFeed::default(),
            pointer: PointerLog::default(),
            shown: KeyLog::default(),
            windows: Vec::new(),
            focused: Vec::new(),
        }
    }

    fn listening(&self) -> bool {
        !self.paused && !self.drawing
    }

    fn pointer_moved(&mut self, pixels: Option<(i32, i32)>, at_ns: u64) {
        let Some(space) = self.space else { return };
        let position = pixels.map(|(x, y)| space.position(x, y, at_ns));
        let placed = self.pointer.moved(position);
        self.feed.push(Live::Pointer(position));
        for (button, at) in placed {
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
            } if self.listening() => {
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
            Input::Wheel { dx, dy, at_ns } if self.listening() => {
                self.pointer.scrolled(dx, dy, at_ns);
            }
            Input::Key {
                code,
                motion: motion @ (Motion::Press | Motion::Release),
                at_ns,
            } if code == self.draw_key.0 => {
                let pressed = motion == Motion::Press;
                if self.draw_down != pressed {
                    self.draw_down = pressed;
                    self.feed.push(Live::DrawKey { pressed, at_ns });
                }
            }
            _ => {}
        }
    }

    /// `Off` whenever keys must not be kept, so they are dropped unread.
    fn key_mode(&self) -> KeyDisplay {
        if self.listening() {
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
        let windows: Vec<WindowEntry> = desktop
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
        if let Some(focused) = windows.iter().find(|window| window.focused)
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
            .is_none_or(|(_, last)| !same_windows(last, &windows))
        {
            self.windows.push((at_ns, windows));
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
fn settle<T>(
    states: Vec<(u64, T)>,
    clock: &CaptureClock,
    same: impl Fn(&T, &T) -> bool,
) -> Vec<(u64, T)> {
    let mut settled: Vec<(u64, T)> = Vec::with_capacity(states.len());
    for (at_ns, state) in states {
        let t = clock.elapsed_ms(at_ns);
        if settled.last().is_some_and(|(last, _)| *last == t) {
            settled.pop();
        }
        if settled.last().is_none_or(|(_, last)| !same(last, &state)) {
            settled.push((t, state));
        }
    }
    settled
}

/// Layout news for the thread that reads keys; xkbcommon's state cannot be
/// shared between threads.
#[derive(Default)]
struct KeyboardNews {
    keymap: Option<String>,
    repeat: Option<RepeatRate>,
    layouts: Option<Layouts>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Feeds devices into the core, on the thread that reads them.
struct KeyReader {
    tracker: KeyTracker,
    layouts: Layouts,
    news: Arc<Mutex<KeyboardNews>>,
    core: Arc<Mutex<Core>>,
}

impl KeyReader {
    fn new(news: Arc<Mutex<KeyboardNews>>, core: Arc<Mutex<Core>>) -> Self {
        Self {
            tracker: KeyTracker::new(),
            layouts: Layouts::default(),
            news,
            core,
        }
    }

    fn catch_up(&mut self) {
        let news = std::mem::take(&mut *lock(&self.news));
        if let Some(repeat) = news.repeat {
            self.tracker.set_repeat(repeat);
        }
        let new_keymap = news
            .keymap
            .is_some_and(|keymap| self.tracker.set_keymap(keymap));
        let new_layouts = news.layouts.map(|layouts| self.layouts = layouts).is_some();
        if new_keymap || new_layouts {
            self.tracker
                .set_active_layout(&self.layouts.names, self.layouts.current_idx);
        }
    }

    fn input(&mut self, input: &Input) {
        self.catch_up();
        let mut core = lock(&self.core);
        core.input(input);
        match *input {
            Input::Key {
                code,
                motion,
                at_ns,
            } => {
                let (mode, draw_key) = (core.key_mode(), core.draw_key);
                if let Some((shown, times)) = self.tracker.key(code, motion, at_ns, mode, draw_key)
                {
                    core.show(&shown, times, at_ns);
                }
            }
            Input::Locks { caps, num } => self.tracker.set_locks(caps, num),
            _ => {}
        }
    }

    fn run(mut self, directory: &Path, stop: &StopSignal, ready: &mpsc::Sender<Option<String>>) {
        self.catch_up();
        let mut devices = Devices::open(directory, &mut |input| self.input(&input));
        let warning = devices.warning().or_else(|| {
            (!self.tracker.has_layout())
                .then(|| "Found no keyboard layout, so this recording shows no keys.".to_owned())
        });
        let _ = ready.send(warning);
        loop {
            let deadline = lock(&self.core).shown.deadline_ns();
            let timeout =
                deadline.map(|at| Duration::from_nanos(at.saturating_sub(monotonic_ns())));
            if !devices.wait(stop.raw(), timeout, &mut |input| self.input(&input)) {
                return;
            }
            let mut core = lock(&self.core);
            let closed = core.shown.expire(monotonic_ns());
            core.push_item(closed);
        }
    }
}

/// Where the sources are; tests point these elsewhere.
struct Places {
    niri: Option<PathBuf>,
    wayland: Option<Connection>,
    devices: PathBuf,
}

impl Places {
    fn session() -> Self {
        Self {
            niri: niri::socket_path().ok(),
            wayland: Connection::connect_to_env().ok(),
            devices: "/dev/input".into(),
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
    niri: Option<UnixStream>,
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
        if let Some(niri) = &self.niri {
            let _ = niri.shutdown(Shutdown::Both);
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
        let news = Arc::new(Mutex::new(KeyboardNews::default()));
        let started = [
            follower.map_or(Ok(()), |follower| collector.follow_niri(follower, &news)),
            collector.follow_devices(places.wayland, output_name, places.devices, news),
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
        news: &Arc<Mutex<KeyboardNews>>,
    ) -> Result<(), String> {
        lock(&self.core).windows_changed(follower.desktop(), monotonic_ns());
        lock(news).layouts = Some(follower.desktop().layouts().clone());
        self.threads.niri = Some(
            follower
                .stopper()
                .map_err(|error| format!("Could not follow niri's windows: {error}."))?,
        );
        let (core, news) = (Arc::clone(&self.core), Arc::clone(news));
        self.threads.spawn("windows", move || {
            while let Ok(change) = follower.next() {
                match change {
                    Change::Windows => {
                        lock(&core).windows_changed(follower.desktop(), monotonic_ns());
                    }
                    Change::Layouts => {
                        lock(&news).layouts = Some(follower.desktop().layouts().clone());
                    }
                    Change::Nothing => {}
                }
            }
        })
    }

    /// The Wayland thread goes first: the keymap it finds decides what the
    /// first key means.
    fn follow_devices(
        &mut self,
        wayland: Option<Connection>,
        output: String,
        directory: PathBuf,
        news: Arc<Mutex<KeyboardNews>>,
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
            KeyReader::new(news, reader_core).run(&directory, &stop, &ready);
        })?;
        match is_ready.recv_timeout(START_TIMEOUT) {
            Ok(None) => Ok(()),
            Ok(Some(warning)) => Err(warning),
            Err(_) => Err("Reading keyboards and mice took too long to start.".into()),
        }
    }

    fn follow_pointer(
        &mut self,
        wayland: Option<Connection>,
        output: String,
        stop: &Arc<StopSignal>,
        news: &Arc<Mutex<KeyboardNews>>,
    ) -> Result<(), String> {
        let connection = wayland.ok_or(
            "Could not connect to the Wayland compositor, \
             so this recording has no clicks or pointer.",
        )?;
        let (core, news, stop) = (Arc::clone(&self.core), Arc::clone(news), Arc::clone(stop));
        let on_seen: OnSeen = Box::new(move |seen| match seen {
            Seen::Pointer(pixels) => lock(&core).pointer_moved(pixels, monotonic_ns()),
            Seen::Keymap(keymap) => lock(&news).keymap = Some(keymap),
            Seen::Repeat(repeat) => lock(&news).repeat = Some(repeat),
        });
        let (ready, is_ready) = mpsc::channel();
        self.threads.spawn("pointer", move || {
            cursor::run(&connection, output, stop.raw(), &ready, on_seen);
        })?;
        match is_ready.recv_timeout(START_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                Err("The Wayland compositor took too long to report the pointer.".into())
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err("Following the pointer stopped while starting.".into())
            }
        }
    }

    /// Pointer, buttons, draw key and shown keys as they happen.
    pub fn feed(&self) -> LiveFeed {
        self.feed.clone()
    }

    /// What this recording goes without, ready to show.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Call with the recording's pause. Keys pressed until `resume` are never
    /// kept, not even in memory.
    pub fn pause(&self) {
        let mut core = lock(&self.core);
        core.paused = true;
        core.settle_down();
    }

    pub fn resume(&self) {
        lock(&self.core).paused = false;
    }

    /// While drawing, buttons, wheel and keys belong to the overlay's tools:
    /// they are neither recorded nor reported, except the draw key.
    pub fn set_drawing(&self, drawing: bool) {
        let mut core = lock(&self.core);
        core.drawing = drawing;
        if drawing {
            core.settle_down();
        }
    }

    pub fn stop(self, clock: &CaptureClock) -> Collected {
        let Self { core, threads, .. } = self;
        drop(threads);
        let empty = Core::new(Options::default(), None);
        std::mem::replace(&mut *lock(&core), empty).finish(clock)
    }
}

impl Core {
    fn settle_down(&mut self) {
        self.pointer.abandon_presses();
        let closed = self.shown.close();
        self.push_item(closed);
    }
}

#[cfg(test)]
#[path = "collector_tests.rs"]
mod tests;
