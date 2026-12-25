use serde_json::json;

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
            reader: KeyReader::new(Arc::default(), Arc::clone(&core)),
            core,
            feed,
        }
    }

    fn key(&mut self, code: u16, motion: Motion, ms: u64) {
        self.reader.input(&Input::Key {
            code,
            motion,
            at_ns: ms * MS,
        });
    }

    fn tap(&mut self, code: u16, ms: u64) {
        self.key(code, Motion::Press, ms);
        self.key(code, Motion::Release, ms + 1);
    }

    fn click(&mut self, ms: u64) {
        for (pressed, at) in [(true, ms), (false, ms + 5)] {
            self.reader.input(&Input::Button {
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
    bench.act(|core| {
        core.paused = true;
        core.settle_down();
    });
    for code in 16..=25 {
        bench.tap(code, 20);
    }
    bench.act(|core| core.paused = false);
    bench.tap(C, 40);
    let live: Vec<String> = bench
        .feed
        .drain()
        .into_iter()
        .filter_map(|live| match live {
            Live::Keys(item) => Some(item.text),
            _ => None,
        })
        .collect();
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
    bench.act(|core| core.drawing = true);
    bench.key(RIGHT_CTRL, Motion::Release, 900);
    bench.key(RIGHT_CTRL, Motion::Release, 901);
    let expected = [(true, 10), (false, 900)].map(|(pressed, ms)| Live::DrawKey {
        pressed,
        at_ns: ms * MS,
    });
    assert_eq!(bench.feed.drain(), expected);
}

#[test]
fn drawing_is_not_a_drag_and_its_number_keys_are_not_shortcuts() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.act(|core| core.pointer_moved(Some((350, 250)), 0));
    bench.click(10);
    bench.key(RIGHT_CTRL, Motion::Press, 100);
    bench.act(|core| {
        core.drawing = true;
        core.settle_down();
    });
    bench.click(400);
    bench.tap(2, 450);
    bench.key(RIGHT_CTRL, Motion::Release, 500);
    bench.act(|core| core.drawing = false);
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
    };
    let collector = Collector::start_in(options, places);
    assert_eq!(collector.warnings().len(), 2, "{:?}", collector.warnings());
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

/// Runs against the session it is started in, and prints what it saw. For a
/// throwaway compositor only: it reads every keyboard and mouse.
#[test]
#[ignore = "needs a throwaway niri session with input devices"]
fn live_session() {
    let seconds = std::env::var("CAPTURE_INPUT_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let desktop = Desktop::read().expect("a niri session");
    let output = desktop.focused_output().expect("a focused output").clone();
    println!("desktop {:?}", desktop.windows());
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
    let mut moves = 0;
    for _ in 0..seconds * 20 {
        std::thread::sleep(Duration::from_millis(50));
        for live in feed.drain() {
            match live {
                Live::Pointer(Some(_)) => moves += 1,
                Live::Keys(item) => println!("live keys {:?}", item.label()),
                other => println!("live {other:?}"),
            }
        }
    }
    let collected = collector.stop(&CaptureClock::new(started));
    println!("live moves {moves}");
    let json = |value| serde_json::to_string(&value).expect("plain data");
    println!("events {}", json(json!(collected.events)));
    println!("cursor {}", json(json!(collected.cursor)));
    println!("windows {}", json(json!(collected.windows)));
    println!("finished");
}
