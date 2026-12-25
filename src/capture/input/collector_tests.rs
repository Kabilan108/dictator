use serde_json::json;

use super::super::keys::tests::confirmed;
use super::super::niri::tests::{fake_niri, window};
use super::*;
use crate::capture::model::{Button, Rect, TargetMode};

const MS: u64 = 1_000_000;
const RIGHT_CTRL: u16 = 97;
const CTRL: u16 = 29;
const C: u16 = 46;
const ENTER: u16 = 28;

fn target() -> Target {
    Target {
        mode: TargetMode::Region,
        output: "DP-1".into(),
        frame: Rect {
            x: 100.0,
            y: 0.0,
            width: 500.0,
            height: 500.0,
        },
        scale: 1.0,
        ..Target::default()
    }
}

struct Bench {
    reader: KeyReader,
    core: Arc<Mutex<Core>>,
    feed: LiveFeed,
}

impl Bench {
    fn new(keys: KeyDisplay) -> Self {
        let options = Options {
            target: target(),
            keys,
            draw_key: DrawKey::default(),
        };
        let space = TargetSpace::new(&options.target, (0.0, 0.0));
        let core = Core::new(options, Some(space));
        let feed = core.feed.clone();
        let core = Arc::new(Mutex::new(core));
        Self {
            reader: KeyReader {
                tracker: confirmed("us", ""),
                ..KeyReader::new(Arc::default(), Arc::clone(&core))
            },
            core,
            feed,
        }
    }

    fn key(&mut self, code: u16, motion: Motion, ms: u64) {
        self.key_at(code, motion, ms * MS);
    }

    fn key_at(&mut self, code: u16, motion: Motion, at_ns: u64) {
        self.send(Input::Key(KeyInput {
            device: 1,
            code,
            motion,
            at_ns,
        }));
    }

    fn send(&mut self, input: Input) {
        let mut batch = Batch::default();
        batch.push(input);
        self.reader.take(&mut batch);
    }

    fn tap(&mut self, code: u16, ms: u64) {
        self.key(code, Motion::Press, ms);
        self.key(code, Motion::Release, ms + 1);
    }

    fn click(&mut self, ms: u64) {
        for (pressed, at) in [(true, ms), (false, ms + 5)] {
            self.send(Input::Button {
                button: Button::Left,
                pressed,
                at_ns: at * MS,
            });
        }
    }

    fn act(&self, change: impl FnOnce(&mut Core)) {
        change(&mut lock(&self.core));
    }

    fn finish(self, clock: &CaptureClock) -> Collected {
        let empty = Core::new(Options::default(), None);
        std::mem::replace(&mut *lock(&self.core), empty).finish(clock)
    }
}

fn key_texts(collected: &Collected) -> Vec<String> {
    let texts = collected.events.iter().filter_map(|event| match event {
        Event::Keys { text, .. } => Some(text.clone()),
        _ => None,
    });
    texts.collect()
}

#[test]
fn a_password_typed_in_a_pause_is_never_kept() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.tap(C, 10);
    bench.act(|core| core.pause(15 * MS));
    for code in 16..=25 {
        bench.tap(code, 20);
    }
    bench.act(|core| core.resume(30 * MS));
    bench.tap(C, 40);
    let live = live_keys(&bench.feed);
    assert!(live.iter().all(|text| text == "c"), "{}", live.len());
    // The clock knows of no pause here: nothing was there to be dropped.
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["c", "c"]);
}

#[test]
fn nothing_hidden_reaches_the_feed_the_events_or_debug_output() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    for code in [16, 17, 18, 30, 31, 32] {
        bench.tap(code, 10);
    }
    assert!(bench.feed.drain().is_empty());
    bench.key(CTRL, Motion::Press, 20);
    bench.tap(C, 30);
    bench.key(CTRL, Motion::Release, 40);
    let live = bench.feed.drain();
    assert!(matches!(&live[..], [Live::Keys(item)] if item.text == "Ctrl+C"));
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["Ctrl+C"]);
}

#[test]
fn the_draw_key_reports_once_each_way_in_every_mode() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.key(RIGHT_CTRL, Motion::Repeat, 300);
    bench.act(|core| core.set_drawing(true, 400 * MS));
    bench.key(RIGHT_CTRL, Motion::Release, 900);
    bench.key(RIGHT_CTRL, Motion::Release, 901);
    let expected = [(true, 10), (false, 900)].map(|(pressed, ms)| Live::DrawKey {
        pressed,
        at_ns: ms * MS,
    });
    assert_eq!(bench.feed.drain(), expected);
}

#[test]
fn a_shortcut_with_the_draw_key_cancels_it_once_without_naming_the_key() {
    let draw_key = |pressed, ms| Live::DrawKey {
        pressed,
        at_ns: ms * MS,
    };
    let cancelled = |ms| Live::DrawKeyCancelled { at_ns: ms * MS };
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.tap(C, 60);
    bench.tap(ENTER, 100);
    bench.key(RIGHT_CTRL, Motion::Release, 120);
    let first = [draw_key(true, 10), cancelled(60), draw_key(false, 120)];
    assert_eq!(bench.feed.drain(), first);
    // Without the draw key, and once it counts as held, nothing is said.
    bench.tap(C, 200);
    bench.key(RIGHT_CTRL, Motion::Press, 1_000);
    bench.key(RIGHT_CTRL, Motion::Repeat, 1_100);
    bench.tap(C, 1_250);
    bench.key(RIGHT_CTRL, Motion::Release, 1_300);
    assert_eq!(
        bench.feed.drain(),
        [draw_key(true, 1_000), draw_key(false, 1_300)]
    );
    // The colour keys belong to the pen, however soon it is taken up.
    bench.key(RIGHT_CTRL, Motion::Press, 2_000);
    bench.act(|core| core.set_drawing(true, 2_050 * MS));
    bench.tap(2, 2_100);
    assert_eq!(bench.feed.drain(), [draw_key(true, 2_000)]);
}

#[test]
fn drawing_is_not_a_drag_and_its_number_keys_are_not_shortcuts() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.act(|core| core.pointer_moved(Some((350, 250)), 0));
    bench.click(10);
    bench.key(RIGHT_CTRL, Motion::Press, 100);
    bench.act(|core| core.set_drawing(true, 350 * MS));
    bench.click(400);
    bench.tap(2, 450);
    bench.key(RIGHT_CTRL, Motion::Release, 500);
    bench.act(|core| core.set_drawing(false, 510 * MS));
    bench.tap(ENTER, 600);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(
        collected.events,
        [
            Event::Click {
                t: 10,
                x: 0.5,
                y: 0.5,
                button: Button::Left
            },
            Event::Keys {
                t: 600,
                t1: 600,
                text: "Enter".into()
            }
        ]
    );
}

fn entry(id: u64, focused: bool) -> WindowEntry {
    WindowEntry {
        id,
        app: format!("app{id}"),
        title: String::new(),
        frame: Rect::default(),
        floating: false,
        focused,
    }
}

#[test]
fn window_states_from_before_the_start_and_from_pauses_carry_over() {
    let mut clock = CaptureClock::new(1_000 * MS);
    clock.pause(2_000 * MS);
    clock.resume(5_000 * MS);
    let states = [
        (500, 1),
        (900, 2),
        (1_500, 3),
        (3_000, 4),
        (4_000, 5),
        (6_000, 6),
    ]
    .map(|(ms, id)| (ms * MS, vec![entry(id, true)]))
    .into();
    let settled: Vec<(u64, u64)> = settle(states, &clock, |a, b| same_windows(a, b))
        .into_iter()
        .map(|(t, windows)| (t, windows[0].id))
        .collect();
    assert_eq!(settled, [(0, 2), (500, 3), (1_000, 5), (2_000, 6)]);
}

/// The other output's window runs left onto the recorded one in global
/// coordinates; the recorded output's own window runs off its left edge.
#[test]
fn snapshots_hold_only_what_the_recorded_output_shows() {
    let mut desktop = Desktop::default();
    desktop.load_two_outputs(vec![
        window(1, 1, Some((1, 1)), Some((-200.0, 0.0)), (500, 1000), 0.0),
        window(2, 2, Some((1, 1)), Some((-600.0, 0.0)), (900, 1000), 0.0),
    ]);
    let target = Target {
        frame: Rect {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 1000.0,
        },
        ..target()
    };
    let mut core = Core::new(
        Options {
            target,
            ..Options::default()
        },
        None,
    );
    core.windows_changed(&desktop, 0);
    let collected = core.finish(&CaptureClock::new(0));
    let seen: Vec<_> = collected.windows[0]
        .windows
        .iter()
        .map(|w| (w.id, w.frame.x, w.frame.width))
        .collect();
    assert_eq!(seen, [(1, 0.0, 0.3)]);
}

fn collector(bench: &Bench) -> Collector {
    Collector {
        core: Arc::clone(&bench.core),
        feed: bench.feed.clone(),
        warnings: Vec::new(),
        threads: Threads::default(),
    }
}

fn live_keys(feed: &LiveFeed) -> Vec<String> {
    let live = feed.drain().into_iter();
    live.filter_map(|live| match live {
        Live::Keys(item) => Some(item.text),
        _ => None,
    })
    .collect()
}

#[test]
fn a_key_from_a_pause_is_refused_even_when_read_after_it() {
    let mut bench = Bench::new(KeyDisplay::All);
    let collector = collector(&bench);
    let before = monotonic_ns();
    collector.pause();
    let during = monotonic_ns();
    collector.resume();
    bench.key_at(C, Motion::Press, during);
    assert!(live_keys(&bench.feed).is_empty());
    bench.key_at(C, Motion::Press, before);
    assert_eq!(live_keys(&bench.feed), ["c"]);
}

#[test]
fn input_read_after_stop_is_refused() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.act(|core| {
        core.pointer_moved(Some((200, 200)), 5 * MS);
        core.ended_ns = Some(50 * MS);
    });
    bench.tap(C, 40);
    bench.tap(C, 50);
    bench.click(60);
    bench.act(|core| core.pointer_moved(Some((400, 400)), 500 * MS));
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["c"]);
    assert_eq!((collected.events.len(), collected.cursor.len()), (1, 1));
}

fn focused_window(id: u64) -> Desktop {
    let mut desktop = Desktop::default();
    let mut window = window(id, 1, None, Some((0.0, 0.0)), (500, 500), 0.0);
    window["is_focused"] = json!(true);
    desktop.load_two_outputs(vec![window]);
    desktop
}

#[test]
fn what_happened_in_a_pause_that_never_ended_stays_out() {
    let bench = Bench::new(KeyDisplay::Shortcuts);
    let collector = collector(&bench);
    let mut clock = CaptureClock::new(monotonic_ns());
    clock.pause(monotonic_ns());
    // Between the clock's pause and the collector's own.
    bench.act(|core| core.windows_changed(&focused_window(6), monotonic_ns()));
    collector.pause();
    bench.act(|core| {
        core.windows_changed(&focused_window(7), monotonic_ns());
        core.pointer_moved(Some((200, 200)), monotonic_ns());
    });
    let collected = collector.stop(&clock);
    assert_eq!(collected.windows.len(), 0);
    assert_eq!(collected.events.len(), 0);
    assert_eq!(collected.cursor.len(), 0);
}

#[test]
fn resuming_takes_stock_of_the_windows_and_the_pointer() {
    let bench = Bench::new(KeyDisplay::Shortcuts);
    let mut clock = CaptureClock::new(0);
    bench.act(|core| {
        core.windows_changed(&focused_window(1), 10 * MS);
        core.pause(100 * MS);
        core.windows_changed(&focused_window(2), 200 * MS);
        core.windows_changed(&focused_window(3), 300 * MS);
        core.pointer_moved(Some((350, 250)), 400 * MS);
        core.resume(500 * MS);
    });
    clock.pause(100 * MS);
    clock.resume(500 * MS);
    let collected = bench.finish(&clock);
    let windows: Vec<_> = collected
        .windows
        .iter()
        .map(|snapshot| (snapshot.t, snapshot.windows[0].id))
        .collect();
    assert_eq!(windows, [(10, 1), (100, 3)]);
    let apps: Vec<_> = collected.events.iter().map(Event::time).collect();
    assert_eq!(apps, [10, 100]);
    assert_eq!(collected.cursor[0].t, 100);
}

#[test]
fn a_pause_lets_go_of_the_draw_key_and_hears_nothing_of_it() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.act(|core| core.pause(20 * MS));
    bench.key(RIGHT_CTRL, Motion::Release, 30);
    bench.key(RIGHT_CTRL, Motion::Press, 40);
    bench.act(|core| core.resume(50 * MS));
    bench.key(RIGHT_CTRL, Motion::Release, 60);
    let expected = [(true, 10), (false, 20)].map(|(pressed, ms)| Live::DrawKey {
        pressed,
        at_ns: ms * MS,
    });
    assert_eq!(bench.feed.drain(), expected);
}

#[test]
fn the_waker_never_runs_under_the_core_lock() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let core = Arc::clone(&bench.core);
    let free = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&free);
    bench.feed.set_waker(Arc::new(move || {
        lock(&seen).push(core.try_lock().is_ok());
    }));
    bench.tap(ENTER, 10);
    let free = lock(&free);
    assert!(
        !free.is_empty() && free.iter().all(|free| *free),
        "{free:?}"
    );
}

#[test]
fn a_silent_compositor_delays_neither_start_nor_stop_for_long() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wayland");
    let _silent = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let stream = UnixStream::connect(&path).unwrap();
    let devices = directory.path().join("none");
    let (done, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        let places = Places {
            niri: None,
            wayland: Some(stream),
            devices,
            config: None,
            layout: Box::new(|| None),
        };
        let collector = Collector::start_in(Options::default(), places);
        let warned = collector.warnings().iter().any(|w| w.contains("too long"));
        collector.stop(&CaptureClock::new(0));
        done.send(warned).unwrap();
    });
    assert_eq!(is_done.recv_timeout(Duration::from_secs(8)), Ok(true));
}

#[test]
fn a_recording_without_input_devices_or_wayland_still_collects_windows() {
    let mut focused = window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (350, 500), 0.0);
    focused["is_focused"] = json!(true);
    let outside = window(2, 1, Some((2, 1)), Some((700.0, 0.0)), (200, 500), 0.0);
    let layouts = json!({"KeyboardLayoutsChanged":
        {"keyboard_layouts": {"names": ["English (US)"], "current_idx": 0}}});
    let (directory, socket) = fake_niri(vec![
        json!({"WindowsChanged": {"windows": [focused, outside]}}),
        layouts,
    ]);
    let options = Options {
        target: target(),
        ..Options::default()
    };
    let places = Places {
        niri: Some(socket),
        wayland: None,
        devices: directory.path().join("no-devices"),
        config: None,
        layout: Box::new(|| None),
    };
    let collector = Collector::start_in(options, places);
    assert_eq!(collector.warnings().len(), 3, "{:?}", collector.warnings());
    let collected = collector.stop(&CaptureClock::new(monotonic_ns()));
    assert_eq!(collected.windows.len(), 1);
    let windows = &collected.windows[0].windows;
    assert_eq!(windows.len(), 1);
    assert_eq!((windows[0].frame.x, windows[0].frame.width), (-0.2, 0.7));
    assert!(matches!(
        &collected.events[..],
        [Event::AppChange { t: 0, app, .. }] if app == "app1"
    ));
}

/// Runs against the session it is started in. For a throwaway compositor
/// only: it reads every keyboard and mouse. It prints ids, geometry and
/// counts; which keys it saw it only compares with what was expected.
#[test]
#[ignore = "needs a throwaway niri session with input devices"]
fn live_session() {
    let seconds = std::env::var("CAPTURE_INPUT_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let desktop = Desktop::read().expect("a niri session");
    let output = desktop.focused_output().expect("a focused output").clone();
    for window in desktop.windows() {
        println!("window {} {:?}", window.id, window.frame);
    }
    let started = monotonic_ns();
    let collector = Collector::start(Options {
        target: Target {
            mode: TargetMode::Display,
            output: output.name,
            frame: output.frame,
            scale: output.scale,
            ..Target::default()
        },
        keys: match std::env::var("CAPTURE_INPUT_KEYS").as_deref() {
            Ok("all") => KeyDisplay::All,
            _ => KeyDisplay::Shortcuts,
        },
        draw_key: DrawKey::default(),
    });
    println!("warnings {:?}", collector.warnings());
    println!("ready");
    let feed = collector.feed();
    let (mut moves, mut items) = (0, 0);
    for _ in 0..seconds * 20 {
        std::thread::sleep(Duration::from_millis(50));
        for live in feed.drain() {
            match live {
                Live::Pointer(Some(_)) => moves += 1,
                Live::Keys(_) => items += 1,
                other => println!("live {other:?}"),
            }
        }
    }
    let collected = collector.stop(&CaptureClock::new(started));
    println!("moves {moves} key items {items}");
    println!("cursor samples {}", collected.cursor.len());
    for snapshot in &collected.windows {
        let ids: Vec<_> = snapshot.windows.iter().map(|w| (w.id, w.focused)).collect();
        println!("windows at {} {ids:?}", snapshot.t);
    }
    for event in &collected.events {
        match event {
            Event::AppChange { t, .. } => println!("focus at {t}"),
            Event::Keys { .. } => {}
            pointer => println!("event {pointer:?}"),
        }
    }
    let keys = key_texts(&collected);
    let expected = std::env::var("CAPTURE_INPUT_EXPECT").unwrap_or_default();
    let expected: Vec<&str> = expected.split_terminator('|').collect();
    println!("keys {} as expected {}", keys.len(), keys == expected);
    println!("finished");
}
