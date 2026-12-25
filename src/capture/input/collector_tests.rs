use std::collections::{BTreeMap, VecDeque};

use serde_json::json;

use super::super::keymap::keycode;
use super::super::keys::tests::{keymap, remembers_typing, shortcuts, typing};
use super::super::niri::tests::{fake_niri, window};
use super::*;
use crate::capture::model::{Button, Rect, TargetMode};

const MS: u64 = 1_000_000;
const RIGHT_CTRL: u16 = 97;
const CTRL: u16 = 29;
const SHIFT: u16 = 42;
const LEFT_ALT: u16 = 56;
const SUPER: u16 = 125;
const A: u16 = 30;
const C: u16 = 46;
const E: u16 = 18;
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

/// The core and the key reader, on a clock of their own that starts at 0.
struct Bench {
    reader: KeyReader,
    core: Arc<Mutex<Core>>,
    feed: LiveFeed,
}

impl Bench {
    fn new(display: KeyDisplay) -> Self {
        let bench = Self::closed(display);
        bench.act(|core| core.resume(0));
        bench.feed.drain();
        bench
    }

    /// Before anything is recorded.
    fn closed(display: KeyDisplay) -> Self {
        Self::with(display, || match display {
            KeyDisplay::Off => None,
            KeyDisplay::Shortcuts => Some(shortcuts("us")),
            KeyDisplay::All => Some(typing()),
        })
    }

    fn with(display: KeyDisplay, keys: impl FnOnce() -> Option<Keys>) -> Self {
        let mut core = Core::new(target(), display, Arc::new(Signal::new()));
        core.space = Some(TargetSpace::new(&target(), (0.0, 0.0)));
        core.trust = Trust::Holds;
        core.draw_key = Some(DrawKey::default());
        let feed = core.feed.clone();
        let core = Arc::new(Mutex::new(core));
        Self {
            reader: KeyReader {
                keys: keys(),
                epoch: 0,
                touchpads_on: true,
                news: Arc::default(),
                core: Arc::clone(&core),
            },
            core,
            feed,
        }
    }

    fn key(&mut self, code: u16, motion: Motion, ms: u64) {
        self.key_at(code, motion, ms * MS);
    }

    fn key_at(&mut self, code: u16, motion: Motion, at_ns: u64) {
        self.send(
            Input::Key(KeyInput {
                device: 1,
                code,
                motion,
                at_ns,
            }),
            at_ns,
        );
    }

    /// Something happens, and for the length of the margin nothing else.
    fn send(&mut self, input: Input, at_ns: u64) {
        self.read(input, at_ns + MARGIN_NS);
    }

    fn read(&mut self, input: Input, looked_ns: u64) {
        let mut batch = Batch::default();
        batch.inputs.push(input);
        self.reader.take(&mut batch, looked_ns);
    }

    /// Nothing more happens for a while.
    fn look(&mut self, ms: u64) {
        self.reader.take(&mut Batch::default(), ms * MS);
    }

    fn tap(&mut self, code: u16, ms: u64) {
        self.key(code, Motion::Press, ms);
        self.key(code, Motion::Release, ms + 1);
    }

    fn click(&mut self, ms: u64) {
        for (pressed, at) in [(true, ms), (false, ms + 5)] {
            let input = Input::Button {
                button: Button::Left,
                pressed,
                touchpad: false,
                at_ns: at * MS,
            };
            self.send(input, at * MS);
        }
    }

    fn act<T>(&self, change: impl FnOnce(&mut Core) -> T) -> T {
        change(&mut lock(&self.core))
    }

    fn live_keys(&self) -> Vec<String> {
        let live = self.feed.drain().into_iter();
        live.filter_map(|live| match live {
            Live::Keys(item) => Some(item.text),
            _ => None,
        })
        .collect()
    }

    fn finish(mut self, clock: &CaptureClock) -> Collected {
        const END_MS: u64 = 1_000_000;
        self.look(END_MS);
        self.act(|core| core.stop(END_MS * MS));
        lock(&self.core).copy(END_MS * MS).collect(clock)
    }
}

fn paused(from_ms: u64, to_ms: u64) -> CaptureClock {
    let mut clock = CaptureClock::new(0);
    clock.pause(from_ms * MS);
    clock.resume(to_ms * MS);
    clock
}

fn key_texts(collected: &Collected) -> Vec<String> {
    let texts = collected.events.iter().filter_map(|event| match event {
        Event::Keys { text, .. } => Some(text.clone()),
        _ => None,
    });
    texts.collect()
}

fn draw_key(pressed: bool, ms: u64) -> Live {
    Live::DrawKey {
        pressed,
        at_ns: ms * MS,
    }
}

fn cancelled(ms: u64) -> Live {
    Live::DrawKeyCancelled { at_ns: ms * MS }
}

#[test]
fn a_password_typed_in_a_pause_is_never_kept() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.tap(C, 10);
    bench.look(50);
    bench.act(|core| core.pause(60 * MS));
    for code in 16..=25 {
        bench.tap(code, 70);
    }
    bench.act(|core| core.resume(200 * MS));
    for code in 16..=25 {
        // Read late, and then right at the boundary.
        bench.tap(code, 100);
        bench.key_at(code, Motion::Press, 200 * MS + 1_000);
    }
    bench.tap(C, 300);
    bench.look(400);
    let live = bench.live_keys();
    assert!(live.iter().all(|text| text == "c"), "{}", live.len());
    // This clock knows of no pause: nothing was there to be dropped.
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["c", "c"]);
}

/// A microsecond is all that evdev tells apart.
#[test]
fn keys_around_a_boundary_belong_to_neither_side() {
    for display in [KeyDisplay::Shortcuts, KeyDisplay::All] {
        for offset_us in [-1_999_i64, -1, 0, 1, 1_999] {
            let mut bench = Bench::new(display);
            bench.key(CTRL, Motion::Press, 10);
            let at_ns = (100 * MS).saturating_add_signed(offset_us * 1_000);
            let key = |at_ns| {
                Input::Key(KeyInput {
                    device: 1,
                    code: C,
                    motion: Motion::Press,
                    at_ns,
                })
            };
            bench.read(key(at_ns), 100 * MS);
            bench.act(|core| core.pause(100 * MS));
            bench.look(200);
            bench.act(|core| core.resume(300 * MS));
            bench.send(key(at_ns + 200 * MS), at_ns + 200 * MS);
            bench.look(400);
            assert_eq!(key_texts(&bench.finish(&paused(100, 300))), [""; 0]);
        }
    }
}

#[test]
fn a_modifier_held_across_a_pause_counts_for_nothing() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.act(|core| core.pause(50 * MS));
    bench.act(|core| core.resume(60 * MS));
    bench.tap(C, 100);
    bench.look(200);
    assert!(bench.live_keys().is_empty());
    bench.key(CTRL, Motion::Release, 210);
    bench.key(CTRL, Motion::Press, 220);
    bench.tap(C, 300);
    bench.look(400);
    assert_eq!(bench.live_keys(), ["Ctrl+C"]);
}

#[test]
fn nothing_is_heard_after_the_stop() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.act(|core| core.pointer_moved(Some((200, 200)), 5 * MS));
    bench.tap(C, 40);
    bench.look(80);
    bench.act(|core| core.stop(100 * MS));
    bench.feed.drain();
    bench.tap(C, 90);
    bench.click(150);
    bench.act(|core| {
        core.resume(200 * MS);
        core.pointer_moved(Some((400, 400)), 500 * MS);
        core.windows_changed(&focused_window(1), 500 * MS);
    });
    bench.look(600);
    assert!(bench.feed.drain().is_empty());
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["c"]);
    assert_eq!((collected.events.len(), collected.cursor.len()), (1, 1));
}

/// Trust can go between a press and its decision, and by any of three ways.
#[test]
fn losing_the_trust_ends_shortcuts_at_once_with_one_warning() {
    for undecided in [true, false] {
        let mut bench = Bench::new(KeyDisplay::Shortcuts);
        bench.key(CTRL, Motion::Press, 10);
        bench.tap(C, 100);
        if !undecided {
            bench.look(140);
        }
        bench.act(|core| core.distrust("niri read its config again"));
        bench.act(|core| core.distrust("niri stopped answering"));
        bench.key(CTRL, Motion::Release, 210);
        bench.key(CTRL, Motion::Press, 220);
        bench.tap(C, 300);
        bench.tap(ENTER, 400);
        bench.look(500);
        let shown = bench.live_keys();
        assert_eq!(shown.len(), usize::from(!undecided), "{shown:?}");
        let warnings = lock(&bench.core).warnings.clone();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("read its config again"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("capture.draw_key"), "{warnings:?}");
    }
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let mut batch = Batch {
        config_changed: true,
        ..Batch::default()
    };
    bench.reader.take(&mut batch, 50 * MS);
    assert!(bench.reader.keys.is_none());
}

fn read_with(layout: Result<Xkb, String>, draw_key: DrawKey, display: KeyDisplay) -> KeyReader {
    let core = Core::new(target(), display, Arc::new(Signal::new()));
    let core = Arc::new(Mutex::new(core));
    let repeat = RepeatRate::default();
    KeyReader::new(layout, draw_key, repeat, Arc::default(), core)
}

fn named(layout: &str, variant: &str) -> Result<Xkb, String> {
    Ok(Xkb {
        layout: layout.into(),
        variant: variant.into(),
        ..Xkb::default()
    })
}

#[test]
fn the_draw_key_works_only_where_it_provably_types_nothing() {
    let unknown = || Err("niri's config could not be read".to_owned());
    let right_ctrl = DrawKey::default();
    let f13 = DrawKey::parse("f13").unwrap();
    let cases = [
        (named("us", ""), right_ctrl, true, 0),
        (named("br", "thinkpad"), right_ctrl, false, 1),
        (named("us,br", ",thinkpad"), right_ctrl, false, 1),
        (unknown(), right_ctrl, false, 1),
        (unknown(), f13, true, 0),
        (named("us", ""), f13, true, 0),
    ];
    for (layout, draw_key, works, warned) in cases {
        let reader = read_with(layout, draw_key, KeyDisplay::Off);
        let core = lock(&reader.core);
        assert_eq!(core.draw_key.is_some(), works);
        assert_eq!(core.warnings.len(), warned, "{:?}", core.warnings);
        assert!(core.warnings.iter().all(|w| w.contains("capture.draw_key")));
    }
}

#[test]
fn without_a_trusted_layout_nothing_is_read_from_keys() {
    let unknown = Err("niri's config could not be read".to_owned());
    let reader = read_with(unknown, DrawKey::default(), KeyDisplay::Shortcuts);
    assert!(reader.keys.is_none());
    let warnings = lock(&reader.core).warnings.clone();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("could not be read"), "{warnings:?}");
    assert!(
        warnings[0].contains("shortcuts stay hidden"),
        "{warnings:?}"
    );
    // Taken away before anyone looked at the layout.
    let core = Core::new(target(), KeyDisplay::Shortcuts, Arc::new(Signal::new()));
    let core = Arc::new(Mutex::new(core));
    lock(&core).distrust("niri stopped answering");
    let repeat = RepeatRate::default();
    let reader = KeyReader::new(
        named("us", ""),
        DrawKey::default(),
        repeat,
        Arc::default(),
        core,
    );
    assert!(reader.keys.is_none());
    assert_eq!(lock(&reader.core).warnings.len(), 1);
}

#[test]
fn nothing_hidden_reaches_the_feed_the_events_or_debug_output() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    for code in [16, 17, 18, 30, 31, 32] {
        bench.tap(code, 10);
    }
    bench.look(100);
    assert!(bench.feed.drain().is_empty());
    bench.key(CTRL, Motion::Press, 120);
    bench.tap(C, 130);
    bench.look(170);
    bench.key(CTRL, Motion::Release, 200);
    assert_eq!(bench.live_keys(), ["Ctrl+C"]);
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["Ctrl+C"]);
}

#[test]
fn the_draw_key_reports_once_each_way_in_every_mode() {
    for display in [KeyDisplay::Off, KeyDisplay::Shortcuts, KeyDisplay::All] {
        let mut bench = Bench::new(display);
        bench.key(RIGHT_CTRL, Motion::Press, 10);
        bench.key(RIGHT_CTRL, Motion::Repeat, 300);
        bench.act(|core| core.set_drawing(true, 400 * MS));
        bench.key(RIGHT_CTRL, Motion::Release, 900);
        bench.key(RIGHT_CTRL, Motion::Release, 901);
        assert_eq!(
            bench.feed.drain(),
            [draw_key(true, 10), draw_key(false, 900)]
        );
    }
}

#[test]
fn a_shortcut_with_the_draw_key_cancels_it_once_without_naming_the_key() {
    let mut bench = Bench::new(KeyDisplay::Off);
    let other = |ms: u64| {
        (
            Input::AnotherKey {
                types: true,
                at_ns: ms * MS,
            },
            ms * MS,
        )
    };
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    for (input, looked_ns) in [other(60), other(100)] {
        bench.send(input, looked_ns);
    }
    bench.key(RIGHT_CTRL, Motion::Release, 120);
    let first = [draw_key(true, 10), cancelled(60), draw_key(false, 120)];
    assert_eq!(bench.feed.drain(), first);
    // Without the draw key, and once it counts as held, nothing is said.
    let (input, looked_ns) = other(200);
    bench.send(input, looked_ns);
    bench.key(RIGHT_CTRL, Motion::Press, 1_000);
    bench.key(RIGHT_CTRL, Motion::Repeat, 1_100);
    let (input, looked_ns) = other(1_250);
    bench.send(input, looked_ns);
    bench.key(RIGHT_CTRL, Motion::Release, 1_300);
    assert_eq!(
        bench.feed.drain(),
        [draw_key(true, 1_000), draw_key(false, 1_300)]
    );
    // The colour keys belong to the pen, however soon it is taken up.
    bench.key(RIGHT_CTRL, Motion::Press, 2_000);
    bench.act(|core| core.set_drawing(true, 2_050 * MS));
    let (input, looked_ns) = other(2_100);
    bench.send(input, looked_ns);
    assert_eq!(bench.feed.drain(), [draw_key(true, 2_000)]);
}

#[test]
fn a_pause_lets_go_of_the_draw_key_and_a_late_press_is_not_heard() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.act(|core| core.pause(20 * MS));
    let gone = [draw_key(true, 10), cancelled(20), draw_key(false, 20)];
    assert_eq!(bench.feed.drain(), gone);
    bench.key(RIGHT_CTRL, Motion::Release, 30);
    bench.key(RIGHT_CTRL, Motion::Press, 40);
    bench.act(|core| core.resume(50 * MS));
    bench.feed.drain();
    // From before the pause, and from within it.
    bench.key(RIGHT_CTRL, Motion::Press, 15);
    bench.key(RIGHT_CTRL, Motion::Press, 45);
    bench.key(RIGHT_CTRL, Motion::Release, 60);
    assert!(bench.feed.drain().is_empty());
}

#[test]
fn only_the_keyboard_that_started_a_hold_ends_it() {
    let mut bench = Bench::new(KeyDisplay::Off);
    let release = |device| {
        Input::Key(KeyInput {
            device,
            code: RIGHT_CTRL,
            motion: Motion::Release,
            at_ns: 500 * MS,
        })
    };
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.send(release(2), 500 * MS);
    assert_eq!(bench.feed.drain(), [draw_key(true, 10)]);
    bench.send(release(1), 500 * MS);
    assert_eq!(bench.feed.drain(), [draw_key(false, 500)]);
}

/// One late look finds both the chord due and the keyboard gone.
#[test]
fn a_loss_counts_before_anything_is_decided() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.tap(C, 100);
    let lost = Input::Lost {
        device: 1,
        at_ns: 140 * MS,
    };
    bench.read(lost, 140 * MS);
    bench.look(300);
    assert!(bench.live_keys().is_empty());
}

/// Input waits for the margin, so what happens right before a pause is never
/// seen, not even live.
#[test]
fn nothing_is_published_before_its_margin_has_passed() {
    let mut bench = Bench::new(KeyDisplay::Off);
    let press = |ms: u64| Input::Button {
        button: Button::Left,
        pressed: true,
        touchpad: false,
        at_ns: ms * MS,
    };
    bench.act(|core| core.pointer_moved(Some((200, 100)), 10 * MS));
    bench.look(11);
    assert!(bench.feed.drain().is_empty());
    bench.look(12);
    assert_eq!(bench.feed.drain().len(), 1);
    bench.read(press(99), 100 * MS);
    bench.act(|core| {
        core.pointer_moved(Some((210, 100)), 99 * MS);
        core.pause(100 * MS);
    });
    bench.look(200);
    assert!(bench.feed.drain().is_empty());
}

/// Whatever order they are read in, moves and buttons count in the order they
/// happened.
#[test]
fn a_button_read_late_lands_where_the_pointer_was_then() {
    let mut bench = Bench::new(KeyDisplay::Off);
    let button = |pressed, ms: u64| Input::Button {
        button: Button::Left,
        pressed,
        touchpad: false,
        at_ns: ms * MS,
    };
    bench.act(|core| {
        core.pointer_moved(Some((200, 100)), 10 * MS);
        core.pointer_moved(Some((400, 100)), 50 * MS);
    });
    let mut batch = Batch::default();
    batch.inputs.extend([button(false, 30), button(true, 20)]);
    bench.reader.take(&mut batch, 60 * MS);
    let events = bench.finish(&CaptureClock::new(0)).events;
    assert!(matches!(events[..], [Event::Click { t: 20, x, .. }] if x == 0.2));
}

#[test]
fn a_touchpad_rests_while_someone_types_but_not_because_of_a_pause() {
    let tap = |pressed, ms: u64| Input::Button {
        button: Button::Left,
        pressed,
        touchpad: true,
        at_ns: ms * MS,
    };
    for dwt in [false, true] {
        let mut bench = Bench::new(KeyDisplay::Off);
        bench.act(|core| {
            core.dwt = dwt;
            core.pointer_moved(Some((200, 100)), 5 * MS);
        });
        let typed = |ms: u64| Input::AnotherKey {
            types: true,
            at_ns: ms * MS,
        };
        // Read in one go: the tap came first.
        let mut batch = Batch::default();
        batch
            .inputs
            .extend([typed(100), tap(true, 50), tap(false, 60)]);
        bench.reader.take(&mut batch, 110 * MS);
        for (pressed, ms) in [(true, 200), (false, 210)] {
            bench.send(tap(pressed, ms), ms * MS);
        }
        bench.send(typed(290), 290 * MS);
        bench.act(|core| {
            core.pause(300 * MS);
            core.resume(310 * MS);
        });
        for (pressed, ms) in [(true, 320), (false, 330)] {
            bench.send(tap(pressed, ms), ms * MS);
        }
        let events = bench.finish(&CaptureClock::new(0)).events;
        let times: Vec<_> = events.iter().map(Event::time).collect();
        let expected: &[u64] = if dwt { &[50, 320] } else { &[50, 200, 320] };
        assert_eq!(times, expected);
    }
}

#[test]
fn a_lost_keyboard_lets_go_of_the_draw_key() {
    let mut bench = Bench::new(KeyDisplay::Off);
    let lost = |device| Input::Lost {
        device,
        at_ns: 500 * MS,
    };
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.feed.drain();
    bench.send(lost(2), 500 * MS);
    assert!(bench.feed.drain().is_empty());
    bench.send(lost(1), 500 * MS);
    assert_eq!(bench.feed.drain(), [cancelled(500), draw_key(false, 500)]);
}

#[test]
fn drawing_is_not_a_drag_and_its_number_keys_are_not_shortcuts() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.act(|core| core.pointer_moved(Some((350, 250)), 5 * MS));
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

#[test]
fn a_click_uses_only_a_position_from_its_own_span() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.act(|core| {
        core.pointer_moved(Some((200, 100)), 10 * MS);
        core.pause(50 * MS);
        core.pointer_moved(Some((350, 250)), 60 * MS);
        core.resume(100 * MS);
    });
    bench.click(110);
    // Pressed before a pause, let go after it.
    let button = |pressed, ms: u64| Input::Button {
        button: Button::Right,
        pressed,
        touchpad: false,
        at_ns: ms * MS,
    };
    bench.send(button(true, 200), 200 * MS);
    bench.act(|core| {
        core.pause(210 * MS);
        core.pointer_moved(None, 220 * MS);
        core.resume(230 * MS);
    });
    bench.send(button(false, 240), 240 * MS);
    bench.click(250);
    let events = bench.finish(&CaptureClock::new(0)).events;
    let clicks: Vec<_> = events
        .iter()
        .map(|event| match event {
            Event::Click { t, x, y, .. } => (*t, *x, *y),
            other => panic!("{:?}", other.time()),
        })
        .collect();
    assert_eq!(clicks, [(110, 0.5, 0.5)]);
}

fn focused_window(id: u64) -> Desktop {
    let mut desktop = Desktop::default();
    let mut window = window(id, 1, None, Some((0.0, 0.0)), (500, 500), 0.0);
    window["is_focused"] = json!(true);
    desktop.load_two_outputs(vec![window]);
    desktop
}

/// When each window took the focus, and the app changes beside them.
fn focuses(collected: &Collected) -> (Vec<(u64, u64)>, Vec<u64>) {
    let windows = collected.windows.iter();
    (
        windows
            .filter_map(|snapshot| Some((snapshot.t, snapshot.windows.first()?.id)))
            .collect(),
        collected.events.iter().map(Event::time).collect(),
    )
}

#[test]
fn windows_from_before_the_first_frame_carry_over_and_from_pauses_do_not() {
    let bench = Bench::new(KeyDisplay::Off);
    bench.act(|core| {
        core.windows_changed(&focused_window(1), 100 * MS);
        core.windows_changed(&focused_window(2), 900 * MS);
        core.windows_changed(&focused_window(3), 1_500 * MS);
        core.pause(2_000 * MS);
        core.windows_changed(&focused_window(4), 3_000 * MS);
        core.windows_changed(&focused_window(5), 4_000 * MS);
        core.pointer_moved(Some((350, 250)), 4_500 * MS);
        core.resume(5_000 * MS);
        core.windows_changed(&focused_window(6), 6_000 * MS);
    });
    let mut clock = CaptureClock::new(1_000 * MS);
    clock.pause(2_000 * MS);
    clock.resume(5_000 * MS);
    let collected = bench.finish(&clock);
    let (windows, apps) = focuses(&collected);
    assert_eq!(windows, [(0, 2), (500, 3), (1_002, 5), (2_000, 6)]);
    assert_eq!(apps, [0, 500, 1_002, 2_000]);
    assert_eq!(collected.cursor[0].t, 1_002);
}

/// Between the clock's pause and the collector's own a window comes and goes.
#[test]
fn what_happened_while_only_the_clock_was_paused_stays_out() {
    for resumed in [false, true] {
        let bench = Bench::new(KeyDisplay::Off);
        let mut clock = CaptureClock::new(0);
        bench.act(|core| {
            core.windows_changed(&focused_window(1), 10 * MS);
            core.windows_changed(&focused_window(66), 101 * MS);
            core.windows_changed(&focused_window(1), 102 * MS);
            core.windows_changed(&focused_window(67), 103 * MS);
            core.pause(104 * MS);
            core.windows_changed(&focused_window(2), 200 * MS);
        });
        clock.pause(100 * MS);
        if resumed {
            clock.resume(300 * MS);
            bench.act(|core| core.resume(301 * MS));
        }
        let (windows, apps) = focuses(&bench.finish(&clock));
        let expected: &[(u64, u64)] = if resumed {
            &[(10, 1), (103, 2)]
        } else {
            &[(10, 1)]
        };
        assert_eq!(windows, expected);
        assert_eq!(apps.len(), expected.len());
    }
}

/// What a pause that is told of late, or a cutoff, has to undo: the letters
/// after it, on their way to the overlay as well as in the record.
fn typed_across_a_cut() -> Bench {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.act(|core| core.pointer_moved(Some((200, 100)), 5 * MS));
    bench.tap(A, 100);
    bench.look(140);
    bench.feed.drain();
    for (code, ms) in [(C, 300), (E, 320)] {
        bench.tap(code, ms);
    }
    bench.click(330);
    bench.look(400);
    bench
}

#[test]
fn a_pause_can_be_dated_back_and_takes_back_what_came_after_it() {
    let bench = typed_across_a_cut();
    bench.act(|core| core.pause(250 * MS));
    let left = bench.feed.drain();
    let texts: Vec<_> = left
        .iter()
        .map(|live| match live {
            Live::Keys(item) => (item.text.as_str(), item.closed),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(texts, [("a", true)]);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["a"]);
    assert_eq!(collected.events.len(), 1);
}

#[test]
fn a_second_pause_dated_before_the_first_wins() {
    let bench = typed_across_a_cut();
    bench.act(|core| core.pause(400 * MS));
    bench.act(|core| core.pause(250 * MS));
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["a"]);
    assert_eq!(collected.events.len(), 1);
}

/// The other thread needs no lock: here the core is locked all along.
#[test]
fn a_cutoff_works_at_once_and_holds_until_a_pause_has_caught_up() {
    let mut bench = typed_across_a_cut();
    let cutoff = bench.feed.cutoff().clone();
    {
        let _busy = lock(&bench.core);
        cutoff.close(250 * MS);
        assert!(bench.feed.drain().is_empty());
    }
    bench.tap(A, 500);
    bench.look(600);
    assert!(bench.feed.drain().is_empty());
    let so_far = lock(&bench.core).copy(600 * MS);
    assert_eq!(key_texts(&so_far.collect(&CaptureClock::new(0))), ["a"]);
    // Commands from before the cutoff, still on their way.
    let resumed = |bench: &Bench, ms: u64| lock(&bench.core).resume(ms * MS);
    bench.act(|core| core.pause(200 * MS));
    assert!(!resumed(&bench, 700));
    bench.tap(A, 750);
    bench.act(|core| core.pause(250 * MS));
    assert!(resumed(&bench, 800));
    bench.tap(C, 900);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["a", "c"]);
}

/// A window that came right before the pause is not kept from then, but it is
/// there when recording goes on.
#[test]
fn a_change_lost_at_the_edge_of_a_pause_is_seen_after_it() {
    let bench = Bench::new(KeyDisplay::Off);
    bench.act(|core| {
        core.windows_changed(&focused_window(1), 10 * MS);
        core.windows_changed(&focused_window(2), 99 * MS);
        core.pause(100 * MS);
        core.resume(200 * MS);
    });
    let (windows, _) = focuses(&bench.finish(&paused(100, 200)));
    assert_eq!(windows, [(10, 1), (102, 2)]);
}

/// Taken in the middle, it holds what the end result will, and taking it
/// changes nothing.
#[test]
fn a_snapshot_holds_everything_up_to_now_and_disturbs_nothing() {
    let record = |snapshots: bool| {
        let mut bench = Bench::closed(KeyDisplay::All);
        let mut taken = Vec::new();
        let clock = paused(500, 700);
        let mut take = |bench: &Bench, ms: u64| {
            if snapshots {
                taken.push(lock(&bench.core).copy(ms * MS).collect(&clock));
            }
        };
        bench.act(|core| {
            core.windows_changed(&focused_window(1), 0);
            core.resume(0)
        });
        bench.act(|core| core.pointer_moved(Some((200, 100)), 10 * MS));
        bench.act(|core| core.pointer_moved(Some((210, 100)), 20 * MS));
        bench.click(100);
        bench.tap(A, 200);
        bench.look(240);
        take(&bench, 300);
        bench.tap(C, 310);
        bench.look(350);
        bench.act(|core| core.pause(500 * MS));
        bench.act(|core| core.windows_changed(&focused_window(2), 600 * MS));
        bench.tap(E, 610);
        bench.look(650);
        take(&bench, 660);
        bench.act(|core| core.resume(700 * MS));
        bench.click(800);
        take(&bench, 900);
        (taken, bench.finish(&clock))
    };
    let (taken, end) = record(true);
    assert!(end == record(false).1);
    let told = |collected: &Collected| {
        let clicks = collected.events.iter();
        let clicks = clicks.filter(|event| matches!(event, Event::Click { .. }));
        (
            clicks.count(),
            key_texts(collected).concat(),
            collected.windows.len(),
        )
    };
    let told: Vec<_> = taken.iter().chain([&end]).map(told).collect();
    let ac = || "ac".to_owned();
    assert_eq!(
        told,
        [(1, "a".into(), 1), (1, ac(), 1), (2, ac(), 2), (2, ac(), 2)]
    );
    assert_eq!(taken[0].cursor.len(), 2);
}

#[test]
fn a_recording_that_starts_paused_hears_nothing_until_resumed() {
    let mut bench = Bench::closed(KeyDisplay::All);
    bench.key(CTRL, Motion::Press, 10);
    bench.key(RIGHT_CTRL, Motion::Press, 20);
    bench.tap(C, 30);
    bench.click(40);
    bench.act(|core| {
        core.pointer_moved(Some((350, 250)), 50 * MS);
        core.windows_changed(&focused_window(1), 60 * MS);
    });
    bench.look(100);
    assert!(bench.feed.drain().is_empty());
    assert!(
        lock(&bench.core)
            .copy(100 * MS)
            .collect(&CaptureClock::new(0))
            == Collected::default()
    );
    bench.act(|core| core.resume(200 * MS));
    bench.tap(C, 300);
    bench.click(400);
    let collected = bench.finish(&CaptureClock::new(200 * MS));
    assert_eq!(key_texts(&collected), ["c"]);
    let clicks = collected.events.iter();
    let clicks: Vec<_> = clicks
        .filter(|event| matches!(event, Event::Click { .. }))
        .map(Event::time)
        .collect();
    assert_eq!(clicks, [200]);
    assert_eq!(collected.windows.len(), 1);
}

#[test]
fn nothing_is_published_in_a_pause() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.act(|core| core.pause(50 * MS));
    bench.feed.drain();
    bench.act(|core| core.pointer_moved(Some((200, 200)), 60 * MS));
    bench.click(70);
    bench.key(RIGHT_CTRL, Motion::Press, 80);
    bench.tap(ENTER, 90);
    bench.look(200);
    assert!(bench.feed.drain().is_empty());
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
    bench.look(100);
    let free = lock(&free);
    assert!(
        !free.is_empty() && free.iter().all(|free| *free),
        "{free:?}"
    );
}

/// xorshift64*: the same cases on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % limit
    }

    fn one_in(&mut self, chance: u64) -> bool {
        self.below(chance) == 0
    }
}

const TYPED: [u16; 4] = [A, C, E, 40];
const MODIFIERS: [u16; 9] = [CTRL, RIGHT_CTRL, SHIFT, 54, LEFT_ALT, 100, SUPER, 58, 69];

/// The keyboard as niri has it: every keyboard's keys in one xkbcommon state,
/// where a key is down from its first press to its first release.
struct Compositor {
    keymap: Keymap,
    state: xkbcommon::xkb::State,
    down: BTreeMap<u16, ()>,
    pressed: Vec<Pressed>,
}

/// What a press was to niri.
struct Pressed {
    code: u16,
    /// The time on the event.
    stamped_ns: u64,
    /// Super, Ctrl, Alt and Shift, as they were then.
    mods: [bool; 4],
}

impl Compositor {
    fn new(keymap: Keymap) -> Self {
        Self {
            state: xkbcommon::xkb::State::new(&keymap.map),
            keymap,
            down: BTreeMap::new(),
            pressed: Vec::new(),
        }
    }

    fn press(&mut self, code: u16, stamped_ns: u64) {
        let names = ["Mod4", "Control", "Mod1", "Shift"];
        let effective = xkbcommon::xkb::STATE_MODS_EFFECTIVE;
        let mods = names.map(|name| self.state.mod_name_is_active(name, effective));
        self.pressed.push(Pressed {
            code,
            stamped_ns,
            mods,
        });
        if self.down.insert(code, ()).is_none() {
            let down = xkbcommon::xkb::KeyDirection::Down;
            self.state.update_key(keycode(code), down);
        }
    }

    fn release(&mut self, code: u16) {
        if self.down.remove(&code).is_some() {
            let up = xkbcommon::xkb::KeyDirection::Up;
            self.state.update_key(keycode(code), up);
        }
    }
}

/// A keyboard as it physically is, and the events of it still on their way.
struct Board {
    device: u32,
    down: Vec<u16>,
    /// The time on its last event.
    stamped_ns: u64,
    /// With when each arrives; `Err` is the loss of a device's events.
    queue: VecDeque<(u64, Result<KeyInput, u32>)>,
}

impl Board {
    fn toggle(&mut self, code: u16, stamped_ns: u64, niri: &mut Compositor) -> Motion {
        match self.down.iter().position(|down| *down == code) {
            Some(index) => {
                self.down.swap_remove(index);
                niri.release(code);
                Motion::Release
            }
            None => {
                self.down.push(code);
                niri.press(code, stamped_ns);
                Motion::Press
            }
        }
    }

    /// Everything still on its way is lost, which shows when the oldest of it
    /// would have been read.
    fn lose(&mut self, arrives_ns: u64) {
        let first = self.queue.front().map(|(at, _)| *at);
        self.queue.retain(|(_, event)| event.is_err());
        let at = first.map_or(arrives_ns, |first| first.min(arrives_ns));
        self.queue.push_back((at, Err(self.device)));
    }
}

/// A look at every keyboard: only after it can anything be decided.
fn look(bench: &mut Bench, boards: &mut [Board], now: u64) {
    let mut batch = Batch::default();
    for board in boards {
        while board.queue.front().is_some_and(|(at, _)| *at <= now) {
            batch.inputs.push(match board.queue.pop_front().unwrap().1 {
                Ok(key) => Input::Key(key),
                Err(device) => Input::Lost { device, at_ns: now },
            });
        }
    }
    bench.reader.take(&mut batch, now);
}

/// Two keyboards type at random, at intervals from nothing to a tenth of a
/// second, while recordings pause, events get lost, keyboards come and go with
/// keys held, and everything arrives late and in any order. Whatever is shown
/// is then checked against what niri made of the same keys.
#[test]
fn no_interleaving_shows_or_keeps_a_character_typed_without_a_modifier() {
    let layouts = [
        ("us", "", ""),
        ("us", "intl", ""),
        ("de", "", ""),
        ("fr", "", ""),
        ("br", "thinkpad", ""),
        ("jp", "", ""),
        ("us,ru", "", "grp:ctrl_shift_toggle"),
        ("us,ru", "", "ctrl:swapcaps"),
    ];
    for (layout, variant, options) in layouts {
        let mut chords = 0;
        for seed in 1..=8 {
            let map = || keymap(layout, variant, options);
            chords += interleave(&mut Random(seed), &map);
        }
        assert!(chords > 40, "only {chords} chords on {layout} {variant}");
    }
}

fn interleave(random: &mut Random, keymap: &dyn Fn() -> Keymap) -> usize {
    let mut bench = Bench::with(KeyDisplay::Shortcuts, || {
        Some(Keys::Shortcuts(Shortcuts::new(keymap())))
    });
    bench.act(|core| core.resume(0));
    let mut niri = Compositor::new(keymap());
    let mut now = 100 * MS;
    let mut boards = [1, 2].map(|device| Board {
        device,
        down: Vec::new(),
        stamped_ns: 0,
        queue: VecDeque::new(),
    });
    let mut devices = 2;
    let mut spans = vec![(0, u64::MAX)];
    let mut shown = Vec::new();
    let modifier = |random: &mut Random| MODIFIERS[random.below(9) as usize];

    for _ in 0..2_500 {
        now += match random.below(6) {
            0 => 0,
            1 => 1_000,
            2 => 1_000 * random.below(3_000),
            3 | 4 => MS * random.below(12),
            _ => MS * random.below(100),
        };
        let board = &mut boards[random.below(2) as usize];
        let arrives = |random: &mut Random| now + 1_000 * random.below(25_000);
        match random.below(40) {
            0 => {
                let paused = spans.last().is_some_and(|span| span.1 != u64::MAX);
                if paused {
                    spans.push((now, u64::MAX));
                    bench.act(|core| core.resume(now));
                } else {
                    spans.last_mut().unwrap().1 = now;
                    bench.act(|core| core.pause(now));
                }
            }
            1 => {
                board.lose(arrives(random));
                for _ in 0..random.below(4) {
                    board.toggle(modifier(random), now, &mut niri);
                }
            }
            2 => {
                for code in std::mem::take(&mut board.down) {
                    niri.release(code);
                }
                board.lose(arrives(random));
                devices += 1;
                board.device = devices;
                // It comes back with something already held.
                if random.one_in(2) {
                    board.toggle(modifier(random), now, &mut niri);
                }
            }
            3..=14 => look(&mut bench, &mut boards, now),
            choice => {
                let code = match choice {
                    15..=27 => TYPED[random.below(4) as usize],
                    28 => ENTER,
                    _ => modifier(random),
                };
                // A keyboard's clock runs up to 2 ms behind, but never back,
                // and evdev rounds down to a microsecond.
                let late = now - 1_000 * random.below(2_000);
                let at_ns = late.max(board.stamped_ns) / 1_000 * 1_000;
                board.stamped_ns = at_ns;
                let motion = board.toggle(code, at_ns, &mut niri);
                let mut at = arrives(random);
                if let Some((last, _)) = board.queue.back() {
                    at = at.max(*last);
                }
                board.queue.push_back((
                    at,
                    Ok(KeyInput {
                        device: board.device,
                        code,
                        motion,
                        at_ns,
                    }),
                ));
            }
        }
        // The reader wakes by itself when something can be decided, and then
        // nothing older may be left.
        let next_ns = |bench: &mut Bench| bench.reader.keys.as_mut().and_then(Keys::next_ns);
        if next_ns(&mut bench).is_some_and(|next| next <= now) {
            look(&mut bench, &mut boards, now);
            assert!(next_ns(&mut bench).is_none_or(|next| next + MARGIN_NS > now));
        }
        shown.extend(bench.feed.drain());
    }
    now += 200 * MS;
    look(&mut bench, &mut boards, now);
    shown.extend(bench.feed.drain());
    let keys = bench.reader.keys.as_ref().unwrap();
    assert!(!remembers_typing(keys), "something typed is still kept");

    let mut chords = 0;
    for live in shown {
        let Live::Keys(item) = live else { continue };
        let at = item.last_ns;
        let (mods, key) = match item.text.rsplit_once('+') {
            Some((mods, key)) => (mods, key),
            None => ("", item.text.as_str()),
        };
        let recorded = spans
            .iter()
            .any(|&(from, to)| at >= from + 2 * MS && at + 2 * MS <= to);
        assert!(recorded, "shown from a pause or its edge");
        let said = ["Super", "Ctrl", "Alt", "Shift"].map(|name| mods.split('+').any(|m| m == name));
        if key != "Enter" {
            assert!(said[..3].contains(&true), "typed text");
            chords += 1;
        }
        let explained = niri.pressed.iter().any(|pressed| {
            let name = match pressed.code {
                ENTER => Some("Enter".to_owned()),
                code => niri.keymap.chord_key(code, 0),
            };
            pressed.stamped_ns == at
                && name.as_deref() == Some(key)
                && said
                    .iter()
                    .zip(pressed.mods)
                    .all(|(said, was)| !said || was)
        });
        let near = niri.pressed.iter();
        let near = near.filter(|p| p.stamped_ns.abs_diff(at) < 400 * MS);
        let near: Vec<_> = near.map(|p| (p.code, p.stamped_ns, p.mods)).collect();
        assert!(
            explained,
            "{} at {at} was something else to niri: {near:?}",
            item.text
        );
    }
    chords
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
    let mut core = Core::new(target, KeyDisplay::Off, Arc::new(Signal::new()));
    core.windows_changed(&desktop, 0);
    core.resume(1);
    core.stop(1_000 * MS);
    let collected = core.copy(1_000 * MS).collect(&CaptureClock::new(0));
    let seen: Vec<_> = collected.windows[0]
        .windows
        .iter()
        .map(|w| (w.id, w.frame.x, w.frame.width))
        .collect();
    assert_eq!(seen, [(1, 0.0, 0.3)]);
}

#[test]
fn a_silent_compositor_delays_neither_start_nor_stop_for_long() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wayland");
    let _silent = std::os::unix::net::UnixListener::bind(&path).unwrap();
    // One deadline for both, not one after the other.
    let niri = directory.path().join("niri");
    let _silent_too = std::os::unix::net::UnixListener::bind(&niri).unwrap();
    let places = Places {
        niri: Some(niri),
        wayland: Some(path),
        config: Some(directory.path().join("none")),
        fresh: Duration::ZERO,
        devices: false,
    };
    let (done, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        let collector = Collector::start_in(Options::default(), places);
        let warnings = collector.warnings().len();
        collector.stop(&CaptureClock::new(0));
        done.send(warnings).unwrap();
    });
    let limit = START_TIMEOUT * 2 - Duration::from_millis(500);
    assert!(
        is_done
            .recv_timeout(limit)
            .is_ok_and(|warnings| warnings > 1)
    );
}

/// What a niri with one window on the target says when it starts.
fn hello() -> Vec<serde_json::Value> {
    let mut focused = window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (350, 500), 0.0);
    focused["is_focused"] = json!(true);
    let outside = window(2, 1, Some((2, 1)), Some((700.0, 0.0)), (200, 500), 0.0);
    vec![
        json!({"WindowsChanged": {"windows": [focused, outside]}}),
        json!({"KeyboardLayoutsChanged":
            {"keyboard_layouts": {"names": ["English (US)"], "current_idx": 0}}}),
        json!({"ConfigLoaded": {"failed": false}}),
    ]
}

fn start_with(
    config: &str,
    fresh: Duration,
    events: Vec<serde_json::Value>,
    keys: KeyDisplay,
) -> (Collector, tempfile::TempDir) {
    let options = Options {
        target: target(),
        keys,
        ..Options::default()
    };
    start_options(options, config, fresh, events)
}

fn start_options(
    options: Options,
    config: &str,
    fresh: Duration,
    events: Vec<serde_json::Value>,
) -> (Collector, tempfile::TempDir) {
    let (directory, socket) = fake_niri(events);
    let path = directory.path().join("config.kdl");
    std::fs::write(&path, config).unwrap();
    let places = Places {
        niri: Some(socket),
        wayland: None,
        config: Some(path),
        fresh,
        devices: false,
    };
    (Collector::start_in(options, places), directory)
}

/// The real collector over a simulated niri with one window, and no devices,
/// for tests of what is built on it. The folder has to outlive it.
pub(crate) fn simulated(options: Options) -> (Collector, tempfile::TempDir) {
    let options = Options {
        target: target(),
        ..options
    };
    start_options(options, US, Duration::ZERO, hello())
}

const US: &str = r#"input { keyboard { xkb { layout "us"; }; }; }"#;

#[test]
fn a_recording_without_input_devices_or_wayland_still_collects_windows() {
    let (collector, _directory) = start_with(US, Duration::ZERO, hello(), KeyDisplay::Shortcuts);
    let warnings = collector.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let clock = CaptureClock::new(monotonic_ns());
    std::thread::sleep(Duration::from_millis(5));
    let collected = collector.stop(&clock);
    assert_eq!(collected.windows.len(), 1);
    let windows = &collected.windows[0].windows;
    assert_eq!(windows.len(), 1);
    assert_eq!((windows[0].frame.x, windows[0].frame.width), (-0.2, 0.7));
    assert!(matches!(
        &collected.events[..],
        [Event::AppChange { t: 0, app, .. }] if app == "app1"
    ));
}

/// Waits for what the other threads do, but not for long.
fn soon(mut done: impl FnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn starting_paused_keeps_even_the_windows_out_until_resume() {
    let clock = CaptureClock::new(monotonic_ns());
    let start = || {
        let options = Options {
            target: target(),
            keys: KeyDisplay::Shortcuts,
            paused: true,
            ..Options::default()
        };
        start_options(options, US, Duration::ZERO, hello())
    };
    let (collector, _directory) = start();
    std::thread::sleep(Duration::from_millis(5));
    assert!(collector.so_far(&clock) == Collected::default());
    assert!(collector.resume());
    std::thread::sleep(Duration::from_millis(10));
    // It could still be taken back.
    assert!(collector.so_far(&clock) == Collected::default());
    std::thread::sleep(Duration::from_nanos(WITHDRAWABLE_NS));
    assert_eq!(collector.so_far(&clock).windows.len(), 1);
    assert_eq!(collector.stop(&clock).windows.len(), 1);
    let (collector, _directory) = start();
    assert!(collector.stop(&clock) == Collected::default());
}

/// Each of these leaves it open whether niri uses the layout in the file.
#[test]
fn whatever_leaves_the_layout_in_doubt_ends_the_trust() {
    let reloaded = json!({"ConfigLoaded": {"failed": false}});
    let refused = json!({"ConfigLoaded": {"failed": true}});
    let with = |last: serde_json::Value| hello().into_iter().chain([last]).collect::<Vec<_>>();
    let failed = hello()
        .into_iter()
        .take(2)
        .chain([refused])
        .collect::<Vec<_>>();
    let cases = [
        ("an unreadable config", "input {", Duration::ZERO, hello()),
        ("a config niri refused", US, Duration::ZERO, failed),
        ("a config from just now", US, trust::FRESH, hello()),
        ("a reload", US, Duration::ZERO, with(reloaded)),
        (
            "the end of niri",
            US,
            Duration::ZERO,
            with(json!("hang up")),
        ),
    ];
    for (case, config, fresh, events) in cases {
        let (collector, _directory) = start_with(config, fresh, events, KeyDisplay::Shortcuts);
        let hidden = || {
            let warnings = collector.warnings();
            warnings
                .iter()
                .filter(|w| w.contains("shortcuts stay hidden"))
                .count()
        };
        assert!(soon(|| hidden() == 1), "{case}: {:?}", collector.warnings());
        assert!(
            !matches!(lock(&collector.core).trust, Trust::Holds),
            "{case}"
        );
    }
    let (collector, _directory) = start_with(US, Duration::ZERO, hello(), KeyDisplay::Shortcuts);
    assert!(matches!(lock(&collector.core).trust, Trust::Holds));
}

/// The reader sleeps until something happens, and a switched touchpad or
/// layout is something.
#[test]
fn a_changed_device_setting_wakes_the_reader() {
    for change in [
        json!({"TouchpadToggled": {"on": false}}),
        json!({"KeyboardLayoutSwitched": {"idx": 0}}),
    ] {
        let events = hello().into_iter().chain([json!("wait"), change]);
        let (collector, _directory) =
            start_with(US, Duration::ZERO, events.collect(), KeyDisplay::Shortcuts);
        let wake = Arc::clone(&lock(&collector.core).wake);
        let woken = || {
            let mut polled = libc::pollfd {
                fd: wake.raw(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid entry.
            unsafe { libc::poll(&mut polled, 1, 0) == 1 }
        };
        wake.clear();
        assert!(!woken());
        assert!(soon(woken));
    }
}

/// Says whether shortcuts and the draw key would work in this session. It asks
/// niri and locale1, opens no device and prints no title.
#[test]
#[ignore = "asks the niri session it is started in"]
fn is_this_session_trusted() {
    let options = Options {
        keys: KeyDisplay::Shortcuts,
        ..Options::default()
    };
    let places = Places {
        wayland: None,
        devices: false,
        ..Places::session()
    };
    let collector = Collector::start_in(options, places);
    let core = lock(&collector.core);
    println!("trusted {}", matches!(core.trust, Trust::Holds));
    println!("draw key works {}", core.draw_key.is_some());
    println!("warnings {:?}", core.warnings);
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
            Ok("off") => KeyDisplay::Off,
            _ => KeyDisplay::Shortcuts,
        },
        draw_key: DrawKey::default(),
        paused: false,
    });
    println!("warnings {:?}", collector.warnings());
    println!("ready");
    let feed = collector.feed();
    let (mut moves, mut items) = (0, 0);
    let stop = std::env::var_os("CAPTURE_INPUT_STOP").map(PathBuf::from);
    for _ in 0..seconds * 20 {
        if stop.as_ref().is_some_and(|stop| stop.exists()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        for live in feed.drain() {
            match live {
                Live::Pointer(Some(_)) => moves += 1,
                Live::Keys(_) => items += 1,
                other => println!("live {other:?}"),
            }
        }
    }
    let warnings = collector.warnings();
    let collected = collector.stop(&CaptureClock::new(started));
    println!("moves {moves} key items {items}");
    println!("warnings by the end {warnings:?}");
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
    let mut times = collected.events.iter().filter_map(|event| match event {
        Event::Keys { t, .. } => Some(t),
        _ => None,
    });
    println!(
        "last key at {:?} of {}",
        times.next_back(),
        (monotonic_ns() - started) / MS
    );
    println!("finished");
}
