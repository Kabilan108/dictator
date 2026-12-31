use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

use serde_json::json;

use super::super::keymap::{Modifier, keycode};
use super::super::keys::tests::{Calm, a_programs_own, announced, remembers_typing};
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
        let mut bench = Self::closed(display);
        bench.act(|core| core.resume(0));
        bench.look(4);
        bench.feed.drain();
        bench
    }

    /// Before anything is recorded.
    fn closed(display: KeyDisplay) -> Self {
        Self::with(display, Ok(announced("us", "", "")))
    }

    fn with(display: KeyDisplay, keymap: Result<String, String>) -> Self {
        let mut core = Core::new(target(), display, Arc::new(Signal::new()));
        core.space = Some(TargetSpace::new(&target(), (0.0, 0.0)));
        core.keymap_changed(keymap, 0);
        let feed = core.feed.clone();
        let core = Arc::new(Mutex::new(core));
        Self {
            reader: KeyReader::new(DrawKey::default(), Arc::default(), Arc::clone(&core)),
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
        self.reader.take(&mut batch, looked_ns, &Calm);
    }

    /// Nothing more happens for a while.
    fn look(&mut self, ms: u64) {
        self.reader.take(&mut Batch::default(), ms * MS, &Calm);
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

impl Bench {
    fn show_keys(&self, display: KeyDisplay, ms: u64) {
        self.act(|core| core.show_keys(display, ms * MS));
    }
}

#[test]
fn a_modifier_from_before_shortcuts_were_turned_on_makes_none() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(CTRL, Motion::Press, 10);
    bench.show_keys(KeyDisplay::Shortcuts, 50);
    bench.tap(C, 100);
    bench.look(200);
    assert!(bench.live_keys().is_empty());
    bench.key(CTRL, Motion::Release, 210);
    bench.key(CTRL, Motion::Press, 220);
    bench.tap(C, 300);
    bench.look(400);
    assert_eq!(bench.live_keys(), ["Ctrl+C"]);
}

/// They were pressed before the change and are read after it.
#[test]
fn keys_still_on_their_way_at_a_change_show_in_neither_direction() {
    use KeyDisplay::{All, Off, Shortcuts};
    for (before, after) in [(Off, Shortcuts), (Shortcuts, Off), (All, Off)] {
        let mut bench = Bench::new(before);
        bench.show_keys(after, 100);
        for (code, ms) in [(CTRL, 60), (C, 80), (ENTER, 90), (ENTER, 101)] {
            bench.key(code, Motion::Press, ms);
        }
        bench.look(400);
        assert!(bench.live_keys().is_empty(), "{before:?} to {after:?}");
        assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), [""; 0]);
    }
}

#[test]
fn a_shortcut_that_waits_when_keys_are_turned_off_is_dropped() {
    for (turned_off, shown) in [(false, vec!["Ctrl+C"]), (true, vec![])] {
        let mut bench = Bench::new(KeyDisplay::Shortcuts);
        let outside = Outside::default();
        outside.down.replace(vec![(1, vec![CTRL])]);
        let look = |bench: &mut Bench, ms: u64| {
            outside.now.set(ms * MS);
            let mut batch = Batch::default();
            bench.reader.take(&mut batch, ms * MS, &outside);
        };
        bench.key(CTRL, Motion::Press, 10);
        bench.key(C, Motion::Press, 100);
        look(&mut bench, 140);
        assert_eq!(outside.asked.get(), 1, "niri was asked");
        if turned_off {
            bench.show_keys(KeyDisplay::Off, 145);
        }
        bench.act(|core| core.answered = 1);
        look(&mut bench, 160);
        look(&mut bench, 170);
        assert_eq!(bench.live_keys(), shown);
        assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), shown);
    }
}

#[test]
fn off_and_on_again_at_once_forgets_what_was_held_and_what_waited() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.key(C, Motion::Press, 100);
    // The reader gets to run only after both.
    bench.show_keys(KeyDisplay::Off, 110);
    bench.show_keys(KeyDisplay::Shortcuts, 111);
    bench.look(200);
    bench.tap(A, 210);
    bench.look(400);
    assert!(bench.live_keys().is_empty());

    bench.show_keys(KeyDisplay::Off, 500);
    bench.show_keys(KeyDisplay::Shortcuts, 510);
    bench.show_keys(KeyDisplay::Off, 520);
    bench.key(CTRL, Motion::Press, 530);
    bench.tap(C, 600);
    bench.look(700);
    assert!(bench.live_keys().is_empty());
}

/// Pressed at 190 ms, `off` arrives at 200 ms and is made at 240 ms.
#[test]
fn a_key_undecided_when_a_change_is_asked_for_never_shows() {
    for display in [KeyDisplay::Shortcuts, KeyDisplay::All] {
        for refused in [false, true] {
            let mut bench = Bench::new(display);
            let keys = lock(&bench.core).keys.clone();
            bench.key(CTRL, Motion::Press, 10);
            bench.tap(C, 100);
            bench.look(180);
            bench.live_keys();
            bench.read(
                Input::Key(KeyInput {
                    device: 1,
                    code: A,
                    motion: Motion::Press,
                    at_ns: 190 * MS,
                }),
                190 * MS,
            );
            keys.close();
            bench.tap(E, 210);
            bench.look(238);
            assert!(bench.live_keys().is_empty(), "{display:?}");
            if !refused {
                bench.show_keys(KeyDisplay::Off, 200);
            }
            keys.reopen(240 * MS);
            bench.look(400);
            assert!(!bench.live_keys().concat().contains(['A', 'E']));
            bench.key(CTRL, Motion::Release, 410);
            bench.key(CTRL, Motion::Press, 420);
            bench.tap(E, 500);
            let after = refused.then_some("Ctrl+E");
            let shown = key_texts(&bench.finish(&CaptureClock::new(0)));
            let expected: Vec<_> = std::iter::once("Ctrl+C").chain(after).collect();
            assert_eq!(shown, expected, "{display:?} {refused}");
        }
    }
}

/// The real collector without its devices, for tests of the service, and what
/// types on it. Its times are real.
pub(crate) fn typed_on(display: KeyDisplay) -> (Collector, Keyboard) {
    let bench = Bench::closed(display);
    let collector = Collector {
        core: Arc::clone(&bench.core),
        feed: bench.feed.clone(),
        threads: Threads::default(),
    };
    let mut keyboard = Keyboard(bench);
    keyboard.look();
    (collector, keyboard)
}

pub(crate) struct Keyboard(Bench);

impl Keyboard {
    pub(crate) const CTRL: u16 = CTRL;
    pub(crate) const A: u16 = A;
    pub(crate) const C: u16 = C;
    pub(crate) const E: u16 = E;
    pub(crate) const DRAW: u16 = RIGHT_CTRL;

    fn take(&mut self, input: Option<Input>) {
        std::thread::sleep(Duration::from_nanos(2 * MARGIN_NS));
        let mut batch = Batch {
            inputs: input.into_iter().collect(),
            keyboard: true,
            ..Batch::default()
        };
        self.0.reader.take(&mut batch, monotonic_ns(), &Calm);
    }

    fn strike(&mut self, code: u16, motion: Motion) {
        std::thread::sleep(Duration::from_nanos(6 * CLEAR_ENOUGH_NS));
        let key = KeyInput {
            device: 1,
            code,
            motion,
            at_ns: monotonic_ns(),
        };
        self.take(Some(Input::Key(key)));
    }

    pub(crate) fn press(&mut self, code: u16) {
        self.strike(code, Motion::Press);
    }

    pub(crate) fn release(&mut self, code: u16) {
        self.strike(code, Motion::Release);
    }

    pub(crate) fn tap(&mut self, code: u16) {
        self.press(code);
        self.release(code);
    }

    /// Lets the reader decide on everything so far.
    pub(crate) fn look(&mut self) {
        std::thread::sleep(Duration::from_millis(45));
        self.take(None);
    }

    /// What the overlay finds in its feed: the keys, and `draw key`s.
    pub(crate) fn heard(&self) -> Vec<String> {
        let live = self.0.feed.drain().into_iter();
        live.filter_map(|live| match live {
            Live::Keys(item) if !item.closed => Some(item.text),
            Live::DrawKey { pressed, .. } => Some(format!("draw key {pressed}")),
            _ => None,
        })
        .collect()
    }

    /// Nobody else gets to the core while `during` runs.
    pub(crate) fn hang<T>(&self, during: impl FnOnce() -> T) -> T {
        let _held = lock(&self.0.core);
        during()
    }
}

const CLEAR_ENOUGH_NS: u64 = MS;

#[test]
fn a_reader_that_hangs_leaves_the_shown_keys_as_they_were() {
    let bench = Bench::new(KeyDisplay::Shortcuts);
    let keys = lock(&bench.core).keys.clone();
    let switches = Switches(Arc::clone(&bench.core), keys.clone());
    let held = lock(&bench.core);
    let changed = std::thread::scope(|scope| {
        let change = scope.spawn(|| switches.show_keys(KeyDisplay::Off, 10));
        change.join().unwrap()
    });
    assert!(changed.unwrap_err().contains("does not answer"));
    drop(held);
    assert_eq!(keys.display(), KeyDisplay::Shortcuts);
    assert_eq!(lock(&bench.core).display, KeyDisplay::Shortcuts);
}

#[test]
fn a_change_during_a_pause_holds_once_it_goes_on() {
    for (before, after, shown) in [
        (KeyDisplay::Off, KeyDisplay::Shortcuts, vec!["Ctrl+C"]),
        (KeyDisplay::Shortcuts, KeyDisplay::Off, vec![]),
        (KeyDisplay::All, KeyDisplay::Off, vec![]),
    ] {
        let mut bench = Bench::new(before);
        bench.act(|core| core.pause(50 * MS));
        bench.feed.drain();
        bench.show_keys(after, 60);
        bench.key(CTRL, Motion::Press, 70);
        bench.tap(C, 80);
        bench.act(|core| core.resume(100 * MS));
        bench.tap(C, 120);
        bench.look(200);
        assert!(bench.live_keys().is_empty(), "nothing from the pause");
        bench.key(CTRL, Motion::Press, 220);
        bench.tap(C, 300);
        bench.look(400);
        assert_eq!(bench.live_keys(), shown, "{before:?} to {after:?}");
    }
}

#[test]
fn a_held_draw_key_outlasts_a_change_and_one_key_read_before_still_cancels_it() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    bench.show_keys(KeyDisplay::Shortcuts, 300);
    bench.show_keys(KeyDisplay::Off, 400);
    bench.key(RIGHT_CTRL, Motion::Release, 900);
    let live = |bench: &Bench| {
        let live = bench.feed.drain().into_iter();
        let live = live.filter(|live| !matches!(live, Live::Keys(_)));
        live.collect::<Vec<_>>()
    };
    assert_eq!(live(&bench), [draw_key(true, 10), draw_key(false, 900)]);

    // What the reader has when keys are turned off loses its name only.
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(RIGHT_CTRL, Motion::Press, 10);
    let press = Input::Key(KeyInput {
        device: 1,
        code: A,
        motion: Motion::Press,
        at_ns: 60 * MS,
    });
    bench.read(press, 60 * MS);
    bench.show_keys(KeyDisplay::Off, 61);
    let named = |core: &mut Core| {
        let waiting = core.waiting.iter();
        let mut keys = waiting.filter(|(_, waiting)| {
            matches!(waiting, Waiting::Input(Input::Key(key)) if key.code != RIGHT_CTRL)
        });
        keys.next().is_some()
    };
    assert!(!bench.act(named), "it waits without its name");
    bench.look(100);
    assert_eq!(live(&bench), [draw_key(true, 10), cancelled(60)]);
}

#[test]
fn typed_text_shown_before_keys_are_turned_off_stays_and_ends_there() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.tap(C, 10);
    bench.look(100);
    bench.show_keys(KeyDisplay::Off, 200);
    bench.tap(A, 250);
    bench.show_keys(KeyDisplay::Shortcuts, 300);
    bench.key(CTRL, Motion::Press, 320);
    bench.tap(C, 400);
    bench.look(500);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["c", "Ctrl+C"]);
}

#[test]
fn what_keys_could_not_show_is_said_whenever_they_were_wanted() {
    let mut bench = Bench::with(KeyDisplay::Off, Err("No keymap".into()));
    let warnings = |bench: &Bench| lock(&bench.core).warnings();
    assert_eq!(warnings(&bench), ["No keymap, so the draw key is off."]);
    bench.show_keys(KeyDisplay::Shortcuts, 10);
    let both = "No keymap, so keys stay hidden and the draw key is off.";
    assert_eq!(warnings(&bench), [both]);
    bench.show_keys(KeyDisplay::Off, 20);
    assert_eq!(warnings(&bench), [both], "for a while they were");

    let ok = Ok(announced("us", "", ""));
    bench.act(|core| core.keymap_changed(ok, 30 * MS));
    let mut unseen = Batch {
        unseen: true,
        ..Batch::default()
    };
    bench.reader.take(&mut unseen, 40 * MS, &Calm);
    let [warning] = &warnings(&bench)[..] else {
        panic!("{:?}", warnings(&bench));
    };
    assert!(warning.contains("shortcuts stay hidden"), "{warning}");
}

#[test]
fn keys_can_be_shown_while_a_keyboard_counts_and_its_keymap_is_known() {
    let mut bench = Bench::with(KeyDisplay::Off, Err("No keymap".into()));
    let readable = lock(&bench.core).readable.clone();
    let look = |bench: &mut Bench, keyboard| {
        let mut batch = Batch {
            keyboard,
            ..Batch::default()
        };
        bench.reader.take(&mut batch, 10 * MS, &Calm);
        readable.get()
    };
    assert!(!look(&mut bench, true));
    bench.act(|core| core.keymap_changed(Ok(announced("us", "", "")), 0));
    assert!(look(&mut bench, true));
    assert!(!look(&mut bench, false));
}

#[test]
fn a_pointer_on_the_toolbar_is_not_the_apps_but_the_keyboard_is() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let button = |pressed, ms: u64| Input::Button {
        button: Button::Left,
        pressed,
        touchpad: false,
        at_ns: ms * MS,
    };
    let wheel = |ms: u64| Input::Wheel {
        dx: 0.0,
        dy: 1.0,
        touchpad: false,
        at_ns: ms * MS,
    };
    bench.act(|core| core.pointer_moved(Some((200, 200)), 5 * MS));
    bench.click(20);
    // Ctrl is held across all of it.
    bench.key(CTRL, Motion::Press, 40);
    bench.send(button(true, 50), 50 * MS);
    bench.act(|core| core.set_pointer_taken(true, 60 * MS));
    bench.send(button(false, 70), 70 * MS);
    bench.feed.drain();
    bench.click(100);
    bench.send(wheel(120), 120 * MS);
    bench.tap(C, 200);
    bench.look(300);
    let live = bench.feed.drain();
    assert!(!live.iter().any(|l| matches!(l, Live::Button { .. })));
    assert!(
        live.iter()
            .any(|l| matches!(l, Live::Keys(i) if i.text == "Ctrl+C"))
    );

    // Pressed on the toolbar and let go beside it, and read late.
    bench.send(button(true, 310), 310 * MS);
    bench.act(|core| core.set_pointer_taken(false, 320 * MS));
    bench.send(button(false, 330), 330 * MS);
    bench.send(wheel(315), 335 * MS);
    bench.tap(C, 400);
    bench.click(2_500);
    bench.send(wheel(2_600), 2_600 * MS);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected).concat(), "Ctrl+C ×2");
    let told = collected.events.iter().filter_map(|event| match event {
        Event::Click { t, .. } => Some(("click", *t)),
        Event::Scroll { t, .. } => Some(("scroll", *t)),
        Event::Drag { t, .. } => Some(("drag", *t)),
        _ => None,
    });
    let told: Vec<_> = told.collect();
    assert_eq!(told, [("click", 20), ("click", 2_500), ("scroll", 2_600)]);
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

/// Whatever a new keymap means: what is held, and what still waits, belongs to
/// the old one. The new one then counts from scratch, without a warning.
#[test]
fn a_new_keymap_lets_go_of_everything_and_is_judged_afresh() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.key(RIGHT_CTRL, Motion::Press, 20);
    bench.tap(C, 100);
    bench.act(|core| core.keymap_changed(Ok(a_programs_own()), 120 * MS));
    bench.look(200);
    let told: Vec<_> = bench.feed.drain();
    assert!(!told.iter().any(|live| matches!(live, Live::Keys(_))));
    assert_eq!(told.last(), Some(&draw_key(false, 120)));
    assert_eq!(lock(&bench.core).warnings(), [""; 0]);
    // The keys it shares codes with are Ctrl no more.
    bench.key(CTRL, Motion::Release, 210);
    bench.key(CTRL, Motion::Press, 220);
    bench.tap(C, 300);
    bench.look(400);
    assert_eq!(bench.live_keys(), [""; 0]);
    let swapped = announced("us", "", "ctrl:swapcaps");
    bench.act(|core| core.keymap_changed(Ok(swapped), 500 * MS));
    bench.tap(C, 510);
    // Read late: this Caps Lock went down before it was Ctrl.
    bench.key(58, Motion::Press, 490);
    bench.tap(C, 600);
    bench.look(700);
    assert_eq!(bench.live_keys(), [""; 0]);
    bench.key(58, Motion::Press, 710);
    bench.tap(C, 800);
    bench.look(900);
    assert_eq!(bench.live_keys(), ["Ctrl+C"]);
    assert!(lock(&bench.core).draw_key.is_some());
}

/// A keymap that comes while the reader is judging another, or publishing.
#[test]
fn nothing_shows_between_a_new_keymap_and_its_judgement() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.tap(C, 100);
    bench.act(|core| core.keymap_changed(Err("The connection ended".into()), 131 * MS));
    assert!(lock(&bench.core).draw_key.is_none());
    bench.look(200);
    assert_eq!(bench.live_keys(), [""; 0]);
    assert!(bench.reader.keys.is_none());
    let warnings = lock(&bench.core).warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("keys stay hidden"), "{warnings:?}");
}

#[test]
fn typed_text_and_caps_lock_outlast_a_programs_keymap() {
    let mut bench = Bench::new(KeyDisplay::All);
    bench.tap(58, 10);
    bench.tap(A, 20);
    bench.look(100);
    for (keymap, ms) in [(a_programs_own(), 110), (announced("us", "", ""), 120)] {
        bench.act(|core| core.keymap_changed(Ok(keymap), ms * MS));
        bench.look(ms + 4);
    }
    bench.tap(A, 200);
    bench.look(300);
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["AA"]);
}

#[test]
fn the_draw_key_works_only_where_the_keymap_has_nothing_typed_there() {
    let known = |layout, variant| Ok(announced(layout, variant, ""));
    let f13_types = || {
        let us = announced("us", "", "");
        let start = us.find("key <FK13>").unwrap();
        let end = start + us[start..].find("};").unwrap() + 2;
        us.replace(&us[start..end], "key <FK13> { [ a, A ] };")
    };
    let right_ctrl = DrawKey::default();
    let f13 = DrawKey::parse("f13").unwrap();
    let unknown = || Err("niri's keyboard layout is not known".to_owned());
    let cases = [
        (known("us", ""), right_ctrl, true),
        (known("br", "thinkpad"), right_ctrl, false),
        (known("us,br", ",thinkpad"), right_ctrl, false),
        (known("us", ""), f13, true),
        (Ok(f13_types()), f13, false),
        (unknown(), right_ctrl, false),
        (unknown(), f13, false),
        (Ok("xkb_keymap {".into()), f13, false),
        (Ok(String::new()), f13, false),
    ];
    for (keymap, key, works) in cases {
        for display in [KeyDisplay::Off, KeyDisplay::Shortcuts, KeyDisplay::All] {
            let mut bench = Bench::with(display, Err(String::new()));
            bench.reader.draw_key = key;
            bench.act(|core| {
                core.keymap_changed(keymap.clone(), 0);
                core.resume(0)
            });
            bench.look(4);
            bench.feed.drain();
            bench.key(key.0, Motion::Press, 10);
            let told = bench.feed.drain();
            assert_eq!(told.contains(&draw_key(true, 10)), works);
            let warnings = lock(&bench.core).warnings();
            assert_eq!(warnings.len(), usize::from(!works), "{warnings:?}");
            assert!(warnings.iter().all(|w| w.contains("draw key")));
        }
    }
}

#[test]
fn without_a_keymap_no_key_shows_in_any_mode() {
    for display in [KeyDisplay::Shortcuts, KeyDisplay::All] {
        let core = Core::new(target(), display, Arc::new(Signal::new()));
        let core = Arc::new(Mutex::new(core));
        let reader = KeyReader::new(DrawKey::default(), Arc::default(), core);
        assert!(reader.keys.is_none());
        let warnings = lock(&reader.core).warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("is not known, so keys stay hidden"));
    }
}

#[test]
fn an_unread_keyboard_is_warned_of_while_it_is_there() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let warnings = |bench: &Bench| lock(&bench.core).warnings().len();
    let look = |bench: &mut Bench, unseen, ms: u64| {
        let mut batch = Batch {
            unseen,
            ..Batch::default()
        };
        bench.reader.take(&mut batch, ms * MS, &Calm);
    };
    look(&mut bench, true, 50);
    assert_eq!(warnings(&bench), 1);
    look(&mut bench, false, 60);
    assert_eq!(warnings(&bench), 0);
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
    bench.look(54);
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
    bench.reader.take(&mut batch, 60 * MS, &Calm);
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
        bench.reader.take(&mut batch, 110 * MS, &Calm);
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

/// A move made in a pause tells where the pointer is, but not when it moved,
/// and one right after the resume corrects it.
#[test]
fn a_resume_reports_the_pointer_as_of_then_and_only_after_the_margin() {
    let mut bench = Bench::new(KeyDisplay::Off);
    bench.act(|core| {
        core.pause(50 * MS);
        core.pointer_moved(Some((350, 250)), 60 * MS);
        core.resume(100 * MS);
        core.pointer_moved(Some((200, 250)), 101 * MS);
    });
    bench.look(103);
    assert!(bench.feed.drain().is_empty());
    bench.look(104);
    let told = bench.feed.drain();
    assert!(
        matches!(told[..], [Live::Pointer(Some(at))]
            if at.at_ns == 102 * MS && at.global == (200.0, 250.0)),
        "{told:?}"
    );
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

/// The first pause ends "ace", the second one finds that only "a" was typed
/// before it.
#[test]
fn a_second_pause_dated_before_the_first_wins() {
    let bench = typed_across_a_cut();
    bench.act(|core| core.pause(400 * MS));
    bench.act(|core| core.pause(250 * MS));
    let live = bench.feed.drain();
    let texts: Vec<_> = live
        .iter()
        .filter_map(|live| match live {
            Live::Keys(item) => Some((item.text.as_str(), item.closed)),
            _ => None,
        })
        .collect();
    assert_eq!(texts, [("a", true)]);
    let collected = bench.finish(&CaptureClock::new(0));
    assert_eq!(key_texts(&collected), ["a"]);
    assert_eq!(collected.events.len(), 1);
}

/// Chords are items of their own, so several can lie after the earlier pause.
#[test]
fn an_earlier_pause_empties_every_item_that_came_after_it() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.tap(ENTER, 100);
    bench.key(CTRL, Motion::Press, 200);
    for (code, ms) in [(C, 300), (A, 400)] {
        bench.tap(code, ms);
        bench.look(ms + 60);
    }
    assert_eq!(bench.live_keys(), ["Enter", "Ctrl+C", "Ctrl+A"]);
    bench.act(|core| core.pause(500 * MS));
    bench.act(|core| core.pause(250 * MS));
    let emptied = bench.feed.drain();
    assert_eq!(emptied.len(), 2);
    for live in emptied {
        assert!(matches!(live, Live::Keys(item) if item.text.is_empty() && item.closed));
    }
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), ["Enter"]);
}

/// A notice of a pause that is older than the last one, which is over: its
/// pause has not come yet, and the release of Ctrl was cut off.
#[test]
fn a_close_earlier_than_the_last_pause_still_needs_one_of_its_own() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let resume = |bench: &Bench, ms: u64| lock(&bench.core).resume(ms * MS);
    bench.act(|core| core.pause(100 * MS));
    assert!(resume(&bench, 150));
    bench.key(CTRL, Motion::Press, 170);
    bench.feed.cutoff().close(90 * MS);
    bench.key(CTRL, Motion::Release, 190);
    assert!(!resume(&bench, 200));
    bench.tap(A, 210);
    bench.look(300);
    bench.act(|core| core.pause(90 * MS));
    assert!(resume(&bench, 310));
    bench.tap(A, 320);
    bench.look(400);
    assert_eq!(bench.live_keys(), [""; 0]);
    assert_eq!(key_texts(&bench.finish(&CaptureClock::new(0))), [""; 0]);
}

/// Saving cannot be undone, and a pause can still turn out to have come
/// sooner, also one that is over.
#[test]
fn a_snapshot_leaves_out_the_end_of_a_span_that_is_over_too() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    for ms in [400, 900] {
        bench.tap(ENTER, ms);
        bench.look(ms + 60);
    }
    bench.act(|core| core.pause(1_000 * MS));
    bench.act(|core| core.resume(1_050 * MS));
    let saved = |ms: u64| {
        let copy = lock(&bench.core).copy(ms * MS);
        key_texts(&copy.collect(&CaptureClock::new(0))).concat()
    };
    assert_eq!(saved(600), "Enter");
    assert_eq!(saved(1_100), "Enter ×2");
}

/// niri swapped Ctrl and Caps Lock at 0 ms, and only tells at 100 ms.
#[test]
fn a_keymap_told_of_late_still_comes_before_the_chord() {
    struct Slow(Cell<u64>);
    impl Witness for Slow {
        fn now_ns(&self) -> u64 {
            62 * MS
        }
        fn ask(&self) -> Option<u64> {
            self.0.set(self.0.get() + 1);
            Some(self.0.get())
        }
        fn is_down(&self, _: u32, _: u16) -> Option<bool> {
            Some(true)
        }
    }
    for changes in [true, false] {
        let mut bench = Bench::new(KeyDisplay::Shortcuts);
        bench.key(CTRL, Motion::Press, 10);
        bench.key(A, Motion::Press, 30);
        let slow = Slow(Cell::new(0));
        let mut look = |ms: u64| {
            let reader = &mut bench.reader;
            reader.take(&mut Batch::default(), ms * MS, &slow);
            bench.feed.drain().len()
        };
        assert_eq!(look(64) + look(99), 0);
        if changes {
            let swapped = announced("us", "", "ctrl:swapcaps");
            lock(&bench.core).keymap_changed(Ok(swapped), 100 * MS);
        }
        lock(&bench.core).answered = 1;
        assert_eq!(look(101) + look(400), usize::from(!changes));
        assert_eq!(slow.0.get(), 1);
    }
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
    /// Down since before the last change of keymap, and whether pressed again
    /// since on another keyboard. niri does not count that press, but the user
    /// does hold the key, and nothing tells the recorder of the first one.
    stale: BTreeMap<u16, bool>,
    pressed: Vec<Pressed>,
}

/// What a press was to niri.
struct Pressed {
    code: u16,
    /// The time on the event.
    stamped_ns: u64,
    /// Super, Ctrl, Alt and Shift, as they were then.
    mods: [bool; 4],
    /// The same, by the keys that somebody really held.
    really: [bool; 4],
    /// What it is called in a shortcut.
    name: Option<String>,
    types: bool,
}

impl Compositor {
    fn new(keymap: &str) -> Self {
        let keymap = Keymap::read(keymap.to_owned()).unwrap();
        Self {
            state: xkbcommon::xkb::State::new(&keymap.map),
            keymap,
            down: BTreeMap::new(),
            stale: BTreeMap::new(),
            pressed: Vec::new(),
        }
    }

    /// What is down stays down, but does nothing in the new one.
    fn set_keymap(&mut self, keymap: &str) {
        let pressed = std::mem::take(&mut self.pressed);
        let down = std::mem::take(&mut self.down);
        *self = Self {
            pressed,
            stale: down.keys().map(|code| (*code, false)).collect(),
            down,
            ..Self::new(keymap)
        };
    }

    /// `held` is what is down on every keyboard, also where niri cannot hear.
    fn press(&mut self, code: u16, stamped_ns: u64, held: &[u16]) {
        let mods = [
            ("Mod4", Modifier::Super),
            ("Control", Modifier::Ctrl),
            ("Mod1", Modifier::Alt),
            ("Shift", Modifier::Shift),
        ];
        let really = mods.map(|(_, modifier)| {
            let mut held = held.iter();
            held.any(|code| self.keymap.modifier(*code) == Some(modifier))
        });
        let mods = mods.map(|(name, modifier)| {
            let effective = xkbcommon::xkb::STATE_MODS_EFFECTIVE;
            let mut again = self.stale.iter().filter(|(_, again)| **again);
            self.state.mod_name_is_active(name, effective)
                || again.any(|(code, _)| self.keymap.modifier(*code) == Some(modifier))
        });
        self.pressed.push(Pressed {
            code,
            stamped_ns,
            mods,
            really,
            name: match code {
                ENTER => self.keymap.named(code).map(str::to_owned),
                code => self.keymap.chord_key(code, 0),
            },
            types: self.keymap.types(code),
        });
        if let Some(again) = self.stale.get_mut(&code) {
            *again = true;
        }
        if self.down.insert(code, ()).is_none() {
            let down = xkbcommon::xkb::KeyDirection::Down;
            self.state.update_key(keycode(code), down);
        }
    }

    fn release(&mut self, code: u16) {
        self.stale.remove(&code);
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
    /// Another program has it to itself: neither niri nor the recorder hears.
    grabbed: bool,
    /// What went up unheard, and when.
    let_go: Vec<(u16, u64)>,
}

impl Board {
    fn new(device: u32) -> Self {
        Self {
            device,
            down: Vec::new(),
            stamped_ns: 0,
            queue: VecDeque::new(),
            grabbed: false,
            let_go: Vec::new(),
        }
    }

    fn toggle(
        &mut self,
        code: u16,
        stamped_ns: u64,
        niri: &mut Compositor,
        held: &[u16],
    ) -> Option<Motion> {
        match self.down.iter().position(|down| *down == code) {
            Some(index) => {
                self.down.swap_remove(index);
                if self.grabbed {
                    self.let_go.push((code, stamped_ns));
                } else {
                    niri.release(code);
                }
                Some(Motion::Release)
            }
            None => {
                // Nobody lets go, types a letter and presses again in this
                // time.
                let recent = |&(up, at): &(u16, u64)| up == code && stamped_ns < at + 70 * MS;
                if self.let_go.iter().any(recent) {
                    return None;
                }
                self.down.push(code);
                if !self.grabbed {
                    niri.press(code, stamped_ns, held);
                }
                Some(Motion::Press)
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

/// What the compositor sends, in order.
enum Sent {
    Keymap(String),
    Answer(u64),
}

/// The connection to the compositor, and the keyboards' own word on their keys.
#[derive(Default)]
struct Outside {
    now: Cell<u64>,
    /// How long what is sent now takes to be heard.
    delay: Cell<u64>,
    asked: Cell<u64>,
    /// With when each is heard.
    sent: RefCell<VecDeque<(u64, Sent)>>,
    down: RefCell<Vec<(u32, Vec<u16>)>>,
}

impl Outside {
    fn send(&self, sent: Sent) {
        let mut queue = self.sent.borrow_mut();
        let last = queue.back().map_or(0, |(at, _)| *at);
        queue.push_back((last.max(self.now.get() + self.delay.get()), sent));
    }

    fn heard(&self) -> Option<(u64, Sent)> {
        let mut queue = self.sent.borrow_mut();
        queue.pop_front_if(|(at, _)| *at <= self.now.get())
    }
}

impl Witness for Outside {
    fn now_ns(&self) -> u64 {
        self.now.get()
    }

    fn ask(&self) -> Option<u64> {
        self.asked.set(self.asked.get() + 1);
        self.send(Sent::Answer(self.asked.get()));
        Some(self.asked.get())
    }

    fn is_down(&self, device: u32, code: u16) -> Option<bool> {
        let down = self.down.borrow();
        let (_, down) = down.iter().find(|(known, _)| *known == device)?;
        Some(down.contains(&code))
    }
}

/// What may be known of, going by every close and resume there was.
#[derive(Clone, Default)]
struct Spans(Vec<(u64, u64)>);

impl Spans {
    fn hold(&self, at_ns: u64) -> bool {
        let mut spans = self.0.iter();
        spans.any(|&(from, to)| at_ns >= from + 2 * MS && at_ns.saturating_add(2 * MS) <= to)
    }

    /// For times that were cut to a millisecond.
    fn hold_ms(&self, ms: u64) -> bool {
        self.hold(ms * MS) || self.hold((ms + 1) * MS)
    }

    fn cut(&mut self, at_ns: u64) {
        self.0 = until(&self.0, at_ns);
    }
}

/// What the test's two threads share.
struct Common {
    now: AtomicU64,
    spans: Mutex<Spans>,
    over: AtomicBool,
}

impl Common {
    /// What the feed hands out has to be allowed before or after, as both can
    /// change meanwhile.
    fn drain(&self, feed: &LiveFeed) -> Vec<Live> {
        let before = lock(&self.spans).clone();
        let live = feed.drain();
        let after = lock(&self.spans).clone();
        for live in &live {
            let at_ns = match live {
                Live::Keys(item) if !item.text.is_empty() => item.last_ns,
                Live::DrawKey {
                    pressed: true,
                    at_ns,
                } => *at_ns,
                _ => continue,
            };
            let allowed = before.hold(at_ns) || after.hold(at_ns);
            assert!(allowed, "handed out {at_ns} from a pause: {:?}", after.0);
        }
        live
    }

    /// Saves and reads as other threads do, for as long as the test runs.
    fn keep_reading(&self, core: &Mutex<Core>, feed: &LiveFeed) -> (Vec<Live>, Vec<Collected>) {
        let (mut shown, mut saved) = (Vec::new(), Vec::new());
        let clock = CaptureClock::new(0);
        while !self.over.load(SeqCst) {
            shown.extend(self.drain(feed));
            let settled_ns = self.now.load(SeqCst).saturating_sub(WITHDRAWABLE_NS);
            let copy = lock(core).copy(settled_ns);
            saved.push(copy.collect(&clock));
            std::thread::sleep(Duration::from_micros(200));
        }
        (shown, saved)
    }
}

/// Everything that types, and what of it is still on its way to the recorder.
struct World<'a> {
    bench: Bench,
    display: KeyDisplay,
    /// Whether shortcuts are turned off and on as it runs, and what is shown
    /// since when.
    switches: bool,
    shows: Vec<(u64, KeyDisplay)>,
    /// A change that was asked for and is not made: to what, when, and what
    /// was shown by then.
    asked: Option<(KeyDisplay, u64, Vec<Event>)>,
    niri: Compositor,
    boards: [Board; 2],
    /// A keyboard that only niri hears, with what it holds.
    unread: Option<Vec<u16>>,
    /// Whether the recorder knows of that one.
    unseen: bool,
    outside: Outside,
    now: u64,
    /// The recorder's reader does not get to run until then.
    stalled_ns: u64,
    common: &'a Common,
    /// Pauses that the recorder has been told of only by `close`.
    pauses: VecDeque<u64>,
    /// The latest of those with no pause as late yet.
    open_ended: Option<u64>,
    shown: Vec<Live>,
}

impl World<'_> {
    /// Lets the recorder look at every keyboard: only after that can anything
    /// be decided.
    fn look(&mut self) {
        if self.now < self.stalled_ns {
            return;
        }
        self.unseen = self.unread.is_some();
        let mut batch = Batch {
            unseen: self.unseen,
            ..Batch::default()
        };
        let down = self.boards.iter();
        let down = down.map(|board| (board.device, board.down.clone()));
        self.outside.down.replace(down.collect());
        let mode = self.mode();
        for board in &mut self.boards {
            while let Some((_, event)) = board.queue.pop_front_if(|(at, _)| *at <= self.now) {
                batch.inputs.extend(match event {
                    Err(device) => Some(Input::Lost {
                        device,
                        at_ns: self.now,
                    }),
                    // As the decoder has it.
                    Ok(key) if mode == KeyDisplay::Off && key.code != RIGHT_CTRL => {
                        (key.motion == Motion::Press).then_some(Input::AnotherKey {
                            types: true,
                            at_ns: key.at_ns,
                        })
                    }
                    Ok(key) => Some(Input::Key(key)),
                });
            }
        }
        self.bench.reader.take(&mut batch, self.now, &self.outside);
    }

    /// The reader wakes by itself when something can be decided, and then
    /// nothing older may be left.
    fn wake(&mut self) {
        let next_ns = |bench: &mut Bench| bench.reader.keys.as_mut().and_then(Keys::next_ns);
        let runs = self.now >= self.stalled_ns;
        if runs && next_ns(&mut self.bench).is_some_and(|next| next <= self.now) {
            self.look();
            let next = next_ns(&mut self.bench);
            assert!(next.is_none_or(|next| next + MARGIN_NS > self.now));
        }
        self.shown.extend(self.common.drain(&self.bench.feed));
    }

    /// Time passes, and the reader runs whenever it has something to do.
    fn advance(&mut self, by_ns: u64) {
        let end = self.now + by_ns;
        while end - self.now > 4 * MS {
            self.tick(4 * MS);
            self.wake();
        }
        self.tick(end - self.now);
    }

    fn tick(&mut self, by_ns: u64) {
        self.now += by_ns;
        self.outside.now.set(self.now);
        self.common.now.store(self.now, SeqCst);
        let mut answered = false;
        while let Some((at, sent)) = self.outside.heard() {
            match sent {
                Sent::Keymap(keymap) => {
                    self.bench.act(|core| core.keymap_changed(Ok(keymap), at));
                }
                Sent::Answer(number) => {
                    self.bench.act(|core| core.answered = number);
                    answered = true;
                }
            }
        }
        if answered {
            self.look();
        }
    }

    /// A key goes down or up on a keyboard, and that is sent on its way.
    fn strike(&mut self, index: usize, code: u16, random: &mut Random) {
        let held = self.held();
        let board = &mut self.boards[index];
        // A keyboard's clock runs up to 2 ms behind, but never back, and evdev
        // rounds down to a microsecond.
        let late = self.now - 1_000 * random.below(2_000);
        let at_ns = late.max(board.stamped_ns) / 1_000 * 1_000;
        board.stamped_ns = at_ns;
        let motion = board.toggle(code, at_ns, &mut self.niri, &held);
        if let Some(motion) = motion.filter(|_| !board.grabbed) {
            let mut at = self.now + 1_000 * random.below(25_000);
            if let Some((last, _)) = board.queue.back() {
                at = at.max(*last);
            }
            let key = KeyInput {
                device: board.device,
                code,
                motion,
                at_ns,
            };
            board.queue.push_back((at, Ok(key)));
        }
    }

    /// Ctrl goes up unheard, a letter follows, the reader stalls after looking
    /// at the keyboard or before, and Ctrl is pressed again meanwhile.
    fn press_again_in_a_stall(&mut self, random: &mut Random) {
        let pass = |world: &mut Self, ms: u64| {
            for _ in 0..ms.div_ceil(5) {
                world.advance(5 * MS);
                world.look();
                world.wake();
            }
        };
        self.boards[0].grabbed = false;
        if !self.boards[0].down.contains(&CTRL) {
            self.strike(0, CTRL, random);
            pass(self, 50);
        }
        self.boards[0].grabbed = true;
        self.strike(0, CTRL, random);
        self.boards[0].grabbed = false;
        pass(self, 80 + random.below(200));
        self.strike(1, A, random);
        pass(self, random.below(60));
        self.stalled_ns = self.now + MS * random.below(1_000);
        pass(self, random.below(300));
        self.strike(0, CTRL, random);
        pass(self, random.below(200));
        if random.one_in(2) {
            self.strike(0, CTRL, random);
        }
    }

    fn mode(&self) -> KeyDisplay {
        self.shows.last().map_or(self.display, |(_, mode)| *mode)
    }

    /// Asks for a change, which shuts the keys at once, or makes the one that
    /// was asked for. Sometimes it is refused.
    fn switch(&mut self, refused: bool) {
        let mut core = lock(&self.bench.core);
        let shown = |core: &Core| core.shown.events(&|at_ns| Some(at_ns));
        match self.asked.take() {
            None => {
                let mode = match core.display {
                    KeyDisplay::Off => KeyDisplay::Shortcuts,
                    _ => KeyDisplay::Off,
                };
                core.keys.close();
                self.asked = Some((mode, self.now, shown(&core)));
                self.shows.push((self.now, KeyDisplay::Off));
            }
            Some((mode, at_ns, before)) => {
                // Pauses may take back, but nothing can have been added.
                let now = shown(&core);
                let is_new = now.iter().any(|event| {
                    let same = |old: &Event| old.time() == event.time();
                    !before.iter().any(same)
                });
                assert!(!is_new, "a key was added while they were shut");
                if !refused {
                    core.show_keys(mode, at_ns);
                }
                core.keys.reopen(self.now);
                self.shows.push((self.now, core.display));
            }
        }
    }

    fn held(&self) -> Vec<u16> {
        let boards = self.boards.iter().flat_map(|board| &board.down);
        boards
            .chain(self.unread.iter().flatten())
            .copied()
            .collect()
    }

    /// Something closes the recorder, as of a moment that can be past.
    fn close(&mut self, at_ns: u64) {
        self.bench.feed.cutoff().close(at_ns);
        lock(&self.common.spans).cut(at_ns);
        self.pauses.push_back(at_ns);
        self.open_ended = self.open_ended.max(Some(at_ns));
    }

    fn pause(&mut self) {
        if let Some(at_ns) = self.pauses.pop_front() {
            self.bench.act(|core| core.pause(at_ns));
            lock(&self.common.spans).cut(at_ns);
            self.open_ended = self.open_ended.filter(|closed| *closed > at_ns);
        }
    }

    fn resume(&mut self) {
        let resumed = lock(&self.bench.core).resume(self.now);
        assert_eq!(resumed, self.open_ended.is_none());
        let mut spans = lock(&self.common.spans);
        if resumed && spans.0.last().is_none_or(|(_, to)| *to != u64::MAX) {
            spans.0.push((self.now, u64::MAX));
        }
    }
}

const LAYOUTS: [(&str, &str, &str); 8] = [
    ("us", "", ""),
    ("us", "intl", ""),
    ("de", "", ""),
    ("fr", "", ""),
    ("br", "thinkpad", ""),
    ("jp", "", ""),
    ("us,ru", "", "grp:ctrl_shift_toggle"),
    ("us,ru", "", "ctrl:swapcaps"),
];

/// Two keyboards type at random, at intervals from nothing to a tenth of a
/// second, while events get lost, keyboards come and go with keys held, one of
/// them unreadable, other programs grab them, niri changes its keymap, and
/// everything arrives late and in any order, the compositor's word by up to
/// half a second. The recorder's own reader stalls for up to a second. Pauses are told of as late as that too, and an earlier one
/// can follow. Whatever is shown is then checked against what niri made of the
/// same keys and who held which, and what a second thread read and saved
/// against the pauses.
fn check(display: KeyDisplay, switches: bool, layout: (&str, &str, &str)) {
    let own = announced(layout.0, layout.1, layout.2);
    let other = if layout.2.is_empty() {
        announced("us,ru", "", "ctrl:swapcaps")
    } else {
        announced("br", "thinkpad", "")
    };
    let keymaps = [own.clone(), other, own, a_programs_own()];
    let shown: usize = (1..=8)
        .map(|seed| {
            let _named = Named(display, layout, seed);
            interleave(&mut Random(seed), display, switches, &keymaps)
        })
        .sum();
    let enough = if switches { 15 } else { 40 };
    assert!(shown > enough, "only {shown} shown on {layout:?}");
}

/// Says which run it was if that fails.
struct Named<'a>(KeyDisplay, (&'a str, &'a str, &'a str), u64);

impl Drop for Named<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "failed with {:?}, layout {:?}, seed {}",
                self.0, self.1, self.2
            );
        }
    }
}

fn check_all(display: KeyDisplay, switches: bool) {
    std::thread::scope(|scope| {
        for layout in LAYOUTS {
            scope.spawn(move || check(display, switches, layout));
        }
    });
}

#[test]
fn no_interleaving_shows_or_keeps_a_character_typed_without_a_modifier() {
    check_all(KeyDisplay::Shortcuts, false);
}

#[test]
fn turning_shortcuts_off_and_on_shows_nothing_that_spans_a_change() {
    check_all(KeyDisplay::Shortcuts, true);
}

#[test]
fn with_keys_off_only_a_draw_key_that_types_nothing_shows() {
    check_all(KeyDisplay::Off, false);
}

#[test]
fn nothing_typed_in_a_pause_shows_or_is_saved_with_all_keys_on() {
    check_all(KeyDisplay::All, false);
}

/// How many items or draw keys showed.
fn interleave(
    random: &mut Random,
    display: KeyDisplay,
    switches: bool,
    keymaps: &[String; 4],
) -> usize {
    let bench = Bench::with(display, Ok(keymaps[0].clone()));
    let (core, feed) = (Arc::clone(&bench.core), bench.feed.clone());
    let common = Common {
        now: AtomicU64::new(0),
        spans: Mutex::default(),
        over: AtomicBool::new(false),
    };
    /// Lets the other thread end, whatever happens.
    struct Over<'a>(&'a AtomicBool);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }
    std::thread::scope(|scope| {
        let reading = scope.spawn(|| common.keep_reading(&core, &feed));
        let over = Over(&common.over);
        let mut world = World {
            bench,
            display,
            switches,
            shows: vec![(0, display)],
            asked: None,
            niri: Compositor::new(&keymaps[0]),
            boards: [Board::new(1), Board::new(2)],
            unread: None,
            unseen: false,
            outside: Outside::default(),
            now: 0,
            stalled_ns: 0,
            common: &common,
            pauses: VecDeque::new(),
            open_ended: None,
            shown: Vec::new(),
        };
        world.resume();
        world.advance(600 * MS);
        run(random, &mut world, keymaps);
        drop(over);
        let (shown, saved) = reading.join().unwrap();
        world.shown.extend(shown);
        judge(world, &saved)
    })
}

fn run(random: &mut Random, world: &mut World<'_>, keymaps: &[String; 4]) {
    let mut devices = 2;
    let modifier = |random: &mut Random| MODIFIERS[random.below(9) as usize];
    for _ in 0..4_000 {
        let by_ns = match random.below(6) {
            0 => 0,
            1 => 1_000,
            2 => 1_000 * random.below(3_000),
            3 | 4 => MS * random.below(12),
            _ => MS * random.below(100),
        };
        world.advance(by_ns);
        let now = world.now;
        // The draw key does not wait for the compositor's word.
        world
            .outside
            .delay
            .set(match (world.display, random.below(60)) {
                (KeyDisplay::Off, _) => 0,
                (_, 0) => MS * random.below(500),
                _ => 1_000 * random.below(3_000),
            });
        let held = world.held();
        match random.below(60) {
            0 => {
                let back = match random.below(3) {
                    0 => 0,
                    1 => MS * random.below(20),
                    _ => MS * random.below(500),
                };
                world.close(now - back);
            }
            1..=20 => world.pause(),
            21..=24 => world.resume(),
            _ => {}
        }
        if world.display == KeyDisplay::Shortcuts && random.one_in(200) {
            world.press_again_in_a_stall(random);
            continue;
        }
        let likely = if world.asked.is_some() { 20 } else { 200 };
        if world.switches && random.one_in(likely) {
            world.switch(random.one_in(4));
            // Sometimes before anyone has looked.
            if random.one_in(3) {
                world.switch(false);
            }
        }
        if random.one_in(200) {
            world.stalled_ns = now + MS * random.below(1_000);
        }
        let index = random.below(2) as usize;
        let board = &mut world.boards[index];
        let niri = &mut world.niri;
        let arrives = |random: &mut Random| now + 1_000 * random.below(25_000);
        match random.below(400) {
            0 | 1 => {
                let keymap = &keymaps[random.below(4) as usize];
                niri.set_keymap(keymap);
                if world.display != KeyDisplay::Off && random.one_in(2) {
                    world.outside.delay.set(MS * random.below(500));
                }
                world.outside.send(Sent::Keymap(keymap.clone()));
            }
            2 => match world.unread.take() {
                None => world.unread = Some(Vec::new()),
                Some(down) => down.into_iter().for_each(|code| niri.release(code)),
            },
            3..=30 => {
                // Nobody types on it before the recorder has heard of it.
                if let Some(down) = world.unread.as_mut().filter(|_| world.unseen) {
                    let code = modifier(random);
                    match down.iter().position(|down| *down == code) {
                        Some(index) => niri.release(down.swap_remove(index)),
                        None => {
                            down.push(code);
                            niri.press(code, now, &held);
                        }
                    }
                }
            }
            31..=36 => board.grabbed = !board.grabbed,
            _ => {}
        }
        match random.below(40) {
            0 => {
                board.lose(arrives(random));
                for _ in 0..random.below(4) {
                    board.toggle(modifier(random), now, niri, &held);
                }
            }
            1 => {
                for code in std::mem::take(&mut board.down) {
                    niri.release(code);
                }
                board.lose(arrives(random));
                devices += 1;
                board.device = devices;
                board.grabbed = false;
                // It comes back with something already held.
                if random.one_in(2) {
                    board.toggle(modifier(random), now, niri, &held);
                }
            }
            2..=14 => world.look(),
            choice => {
                let code = match choice {
                    15..=27 => TYPED[random.below(4) as usize],
                    28 => ENTER,
                    _ => modifier(random),
                };
                world.strike(index, code, random);
            }
        }
        world.wake();
    }
    for _ in 0..4 {
        world.advance(300 * MS);
        world.look();
        world.wake();
    }
}

fn judge(world: World<'_>, saved: &[Collected]) -> usize {
    let keys = world.bench.reader.keys.as_ref();
    assert!(
        world.display != KeyDisplay::Shortcuts || !keys.is_some_and(remembers_typing),
        "something typed is still kept"
    );
    let spans = lock(&world.common.spans).clone();
    let recorded = lock(&world.bench.core).copy(world.now);
    let end = recorded.collect(&CaptureClock::new(0));
    for event in saved.iter().chain([&end]).flat_map(|c| &c.events) {
        let Event::Keys { t, t1, .. } = event else {
            continue;
        };
        let kept = spans.hold_ms(*t) && spans.hold_ms(*t1);
        assert!(kept, "saved {t} to {t1} from a pause: {:?}", spans.0);
    }
    let pressed = |at: u64| {
        let pressed = world.niri.pressed.iter();
        pressed.filter(move |p| p.stamped_ns == at)
    };
    let mut count = 0;
    for live in world.shown {
        match live {
            Live::Keys(item) if world.display == KeyDisplay::Shortcuts => {
                if item.text.is_empty() {
                    continue;
                }
                let at = item.last_ns;
                let (mods, key) = item.text.rsplit_once('+').unwrap_or(("", &item.text));
                let said = ["Super", "Ctrl", "Alt", "Shift"];
                let said = said.map(|name| mods.split('+').any(|m| m == name));
                let shows = world.shows.iter().rfind(|(from, _)| *from <= at);
                let &(from, mode) = shows.unwrap();
                assert!(mode == KeyDisplay::Shortcuts, "shown while off at {at}");
                assert!(at >= from + 2 * MS, "shown from before the change");
                let struck = |p: &Pressed| MODIFIERS.contains(&p.code) && p.stamped_ns <= at;
                let fresh = |p: &Pressed| struck(p) && p.stamped_ns >= from;
                assert!(
                    said == [false; 4] || world.niri.pressed.iter().any(fresh),
                    "{} at {at} rests on a modifier from before {from}",
                    item.text
                );
                if key != "Enter" {
                    assert!(said[..3].contains(&true), "typed text");
                    count += 1;
                }
                let explained = pressed(at).any(|pressed| {
                    // A named key by itself does not wait to hear whether the
                    // keymap has just changed.
                    if item.text == "Enter" {
                        return pressed.code == ENTER;
                    }
                    let was = pressed.mods.iter().zip(pressed.really);
                    let mut mods = said.iter().zip(was.map(|(niri, really)| *niri && really));
                    pressed.name.as_deref() == Some(key) && mods.all(|(said, was)| !said || was)
                });
                let near = world.niri.pressed.iter();
                let near = near.filter(|p| p.stamped_ns.abs_diff(at) < 400 * MS);
                let near: Vec<_> = near
                    .map(|p| (p.code, p.stamped_ns, p.mods, p.really))
                    .collect();
                assert!(
                    explained,
                    "{} at {at} was something else to niri: {near:?}",
                    item.text
                );
            }
            Live::Keys(_) => {
                assert!(world.display == KeyDisplay::All, "a key with keys off");
                count += 1;
            }
            Live::DrawKey {
                pressed: true,
                at_ns,
            } if world.display == KeyDisplay::Off => {
                let silent = |p: &Pressed| p.code == RIGHT_CTRL && !p.types;
                assert!(pressed(at_ns).any(silent), "a draw key that types");
                count += 1;
            }
            Live::Button { .. } => panic!("there is no mouse"),
            Live::Pointer(_) | Live::DrawKey { .. } | Live::DrawKeyCancelled { .. } => {}
        }
    }
    count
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
        config: directory.path().join("none"),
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
    ]
}

fn start(options: Options, events: Vec<serde_json::Value>) -> (Collector, tempfile::TempDir) {
    let (directory, socket) = fake_niri(events);
    let places = Places {
        niri: Some(socket),
        wayland: None,
        config: directory.path().join("none"),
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
    start(options, hello())
}

fn shortcuts() -> Options {
    Options {
        target: target(),
        keys: KeyDisplay::Shortcuts,
        ..Options::default()
    }
}

#[test]
fn a_recording_without_input_devices_or_wayland_still_collects_windows() {
    let (collector, _directory) = start(shortcuts(), hello());
    let warnings = collector.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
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
            paused: true,
            ..shortcuts()
        };
        start(options, hello())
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

/// The reader sleeps until something happens, and a switched touchpad or
/// layout is something.
#[test]
fn a_changed_device_setting_wakes_the_reader() {
    for change in [
        json!({"TouchpadToggled": {"on": false}}),
        json!({"KeyboardLayoutSwitched": {"idx": 0}}),
    ] {
        let events = hello().into_iter().chain([json!("wait"), change]);
        let (collector, _directory) = start(shortcuts(), events.collect());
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
    let (wake, woken) = mpsc::channel();
    feed.set_waker(Arc::new(move || {
        let _ = wake.send(());
    }));
    let (mut moves, mut items) = (0, 0);
    // How long after a chord its label is there.
    let mut later_ms = Vec::new();
    let mut known = 0;
    let stop = std::env::var_os("CAPTURE_INPUT_STOP").map(PathBuf::from);
    let end = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < end {
        if stop.as_ref().is_some_and(|stop| stop.exists()) {
            break;
        }
        let _ = woken.recv_timeout(Duration::from_millis(50));
        let now_ns = monotonic_ns();
        for live in feed.drain() {
            match live {
                Live::Pointer(Some(_)) => moves += 1,
                Live::Keys(item) => {
                    items += 1;
                    if item.id > known {
                        known = item.id;
                        later_ms.push((now_ns - item.last_ns) as f64 / MS as f64);
                    }
                }
                other => println!("live {other:?}"),
            }
        }
    }
    let warnings = collector.warnings();
    let collected = collector.stop(&CaptureClock::new(started));
    println!("moves {moves} key items {items}");
    later_ms.sort_by(f64::total_cmp);
    if let (Some(first), Some(last)) = (later_ms.first(), later_ms.last()) {
        let middle = later_ms[later_ms.len() / 2];
        let count = later_ms.len();
        println!("labels after {first:.1} {middle:.1} {last:.1} ms, of {count}");
    }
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
    if keys != expected {
        let same = keys.iter().zip(&expected).take_while(|(a, b)| a == *b);
        println!("the first {} are", same.count());
    }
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
