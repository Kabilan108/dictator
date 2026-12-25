use std::collections::{BTreeMap, VecDeque};

use serde_json::json;

use super::super::keys::tests::{remembers_typing, shortcuts, typing};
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
        let space = TargetSpace::new(&target(), (0.0, 0.0));
        let core = Core::new(target(), DrawKey::default(), Some(space));
        let feed = core.feed.clone();
        let core = Arc::new(Mutex::new(core));
        let keys = match display {
            KeyDisplay::Off => None,
            KeyDisplay::Shortcuts => Some(shortcuts("us")),
            KeyDisplay::All => Some(typing()),
        };
        Self {
            reader: KeyReader::new(keys, Arc::default(), Arc::clone(&core)),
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

    fn send(&mut self, input: Input, looked_ns: u64) {
        let mut batch = Batch::default();
        batch.push(input);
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
                at_ns: at * MS,
            };
            self.send(input, at * MS);
        }
    }

    fn act(&self, change: impl FnOnce(&mut Core)) {
        change(&mut lock(&self.core));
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
        let empty = Core::new(Target::default(), DrawKey::default(), None);
        std::mem::replace(&mut *lock(&self.core), empty).finish(clock)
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
            bench.key_at(C, Motion::Press, at_ns);
            bench.act(|core| core.pause(100 * MS));
            bench.look(200);
            bench.act(|core| core.resume(300 * MS));
            bench.key_at(C, Motion::Press, at_ns + 200 * MS);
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

#[test]
fn a_reloaded_config_ends_letter_shortcuts_with_one_warning() {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    bench.key(CTRL, Motion::Press, 10);
    bench.tap(C, 100);
    for ms in [120, 200] {
        lock(&bench.reader.news).layout_in_doubt = true;
        bench.look(ms);
    }
    bench.key(CTRL, Motion::Release, 210);
    bench.key(CTRL, Motion::Press, 220);
    bench.tap(C, 300);
    bench.tap(ENTER, 400);
    bench.look(500);
    assert_eq!(bench.live_keys(), ["Enter"]);
    assert_eq!(lock(&bench.core).warnings.len(), 1);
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
    bench.look(160);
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
    let other = |ms: u64| (Input::AnotherKey { at_ns: ms * MS }, ms * MS);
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

const TYPED: [(u16, char); 3] = [(A, 'A'), (C, 'C'), (E, 'E')];
const MODIFIERS: [(u16, &str); 4] = [
    (CTRL, "Ctrl"),
    (SHIFT, "Shift"),
    (LEFT_ALT, "Alt"),
    (SUPER, "Super"),
];

/// A keyboard as it physically is, and the events of it still on their way.
struct Board {
    device: u32,
    down: BTreeMap<u16, u64>,
    /// The time on its last event.
    stamped_ns: u64,
    /// With when each arrives; `Err` is the loss of a device's events.
    queue: VecDeque<(u64, Result<KeyInput, u32>)>,
}

impl Board {
    fn toggle(&mut self, code: u16, at_ns: u64, history: &mut Vec<(u16, u64, u64)>) -> Motion {
        match self.down.remove(&code) {
            Some(since_ns) => {
                history.push((code, since_ns, at_ns));
                Motion::Release
            }
            None => {
                self.down.insert(code, at_ns);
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
            batch.push(match board.queue.pop_front().unwrap().1 {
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
/// is then checked against what was physically down.
#[test]
fn no_interleaving_shows_or_keeps_a_character_typed_without_a_modifier() {
    let mut chords = 0;
    for seed in 1..=60 {
        chords += interleave(&mut Random(seed));
    }
    assert!(chords > 300, "only {chords} chords were shown");
}

fn interleave(random: &mut Random) -> usize {
    let mut bench = Bench::new(KeyDisplay::Shortcuts);
    let mut now = 100 * MS;
    let mut boards = [1, 2].map(|device| Board {
        device,
        down: BTreeMap::new(),
        stamped_ns: 0,
        queue: VecDeque::new(),
    });
    let mut devices = 2;
    // Code, down and up.
    let mut held: Vec<(u16, u64, u64)> = Vec::new();
    // Code, the time on the event, and when it really was.
    let mut pressed: Vec<(u16, u64, u64)> = Vec::new();
    let mut spans = vec![(0, u64::MAX)];
    let mut shown = Vec::new();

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
                    let (code, _) = MODIFIERS[random.below(4) as usize];
                    board.toggle(code, now, &mut held);
                }
            }
            2 => {
                for code in board.down.keys().copied().collect::<Vec<_>>() {
                    board.toggle(code, now, &mut held);
                }
                board.lose(arrives(random));
                devices += 1;
                board.device = devices;
                // It comes back with something already held.
                if random.one_in(2) {
                    let (code, _) = MODIFIERS[random.below(4) as usize];
                    board.toggle(code, now, &mut held);
                }
            }
            3..=14 => look(&mut bench, &mut boards, now),
            choice => {
                let code = match choice {
                    15..=27 => TYPED[random.below(3) as usize].0,
                    28 => ENTER,
                    _ => MODIFIERS[random.below(4) as usize].0,
                };
                // A keyboard's clock runs up to 2 ms behind, but never back,
                // and evdev rounds down to a microsecond.
                let late = now - 1_000 * random.below(2_000);
                let at_ns = late.max(board.stamped_ns) / 1_000 * 1_000;
                board.stamped_ns = at_ns;
                let motion = board.toggle(code, now, &mut held);
                if motion == Motion::Press {
                    pressed.push((code, at_ns, now));
                }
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
            assert!(next_ns(&mut bench).is_none_or(|next| next > now));
        }
        shown.extend(bench.feed.drain());
    }
    now += 200 * MS;
    look(&mut bench, &mut boards, now);
    shown.extend(bench.feed.drain());
    for board in &mut boards {
        for (code, since_ns) in std::mem::take(&mut board.down) {
            held.push((code, since_ns, u64::MAX));
        }
    }
    let keys = bench.reader.keys.as_ref().unwrap();
    assert!(!remembers_typing(keys), "something typed is still kept");

    let mut chords = 0;
    for live in shown {
        let Live::Keys(item) = live else { continue };
        let at = item.last_ns;
        let mut parts: Vec<&str> = item.text.split('+').collect();
        let key = parts.pop().unwrap();
        let recorded = spans
            .iter()
            .any(|&(from, to)| at >= from + 2 * MS && at + 2 * MS <= to);
        assert!(recorded, "shown from a pause or its edge");
        let code = match key {
            "Enter" => ENTER,
            _ => {
                assert!(parts.iter().any(|part| *part != "Shift"), "typed text");
                chords += 1;
                let mut names = TYPED.iter();
                let typed = names.find(|(_, name)| key == name.to_string());
                typed.expect("only keys that were pressed").0
            }
        };
        let throughout = |part: &str, really: u64| {
            let (code, _) = MODIFIERS.iter().find(|(_, name)| *name == part).unwrap();
            held.iter()
                .any(|&(held, from, to)| held == *code && from <= really && to > really)
        };
        let explained = pressed.iter().any(|&(pressed, stamped, really)| {
            (pressed, stamped) == (code, at) && parts.iter().all(|part| throughout(part, really))
        });
        assert!(explained, "{} at {at} was not held together", item.text);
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
    let mut core = Core::new(target, DrawKey::default(), None);
    core.windows_changed(&desktop, 0);
    core.resume(1);
    core.stop(1_000 * MS);
    let collected = core.finish(&CaptureClock::new(0));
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
    let places = Places {
        niri: None,
        wayland: Some(path),
        devices: directory.path().join("none"),
        config: Some(Vec::new()),
        libinput: false,
    };
    let (done, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        let collector = Collector::start_in(Options::default(), places);
        let warned = collector.warnings().iter().any(|w| w.contains("too long"));
        collector.stop(&CaptureClock::new(0));
        done.send(warned).unwrap();
    });
    assert_eq!(is_done.recv_timeout(Duration::from_secs(8)), Ok(true));
}

/// A niri with one window on the target, told to use `config`.
fn start_with(config: &str, reloads: bool, keys: KeyDisplay) -> (Collector, tempfile::TempDir) {
    let mut focused = window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (350, 500), 0.0);
    focused["is_focused"] = json!(true);
    let outside = window(2, 1, Some((2, 1)), Some((700.0, 0.0)), (200, 500), 0.0);
    let loaded = json!({"ConfigLoaded": {"failed": false}});
    let mut events = vec![
        json!({"WindowsChanged": {"windows": [focused, outside]}}),
        json!({"KeyboardLayoutsChanged":
            {"keyboard_layouts": {"names": ["English (US)"], "current_idx": 0}}}),
        loaded.clone(),
    ];
    if reloads {
        events.push(loaded);
    }
    let (directory, socket) = fake_niri(events);
    let path = directory.path().join("config.kdl");
    std::fs::write(&path, config).unwrap();
    let options = Options {
        target: target(),
        keys,
        ..Options::default()
    };
    let places = Places {
        niri: Some(socket),
        wayland: None,
        devices: directory.path().join("no-devices"),
        config: Some(vec![path]),
        libinput: false,
    };
    (Collector::start_in(options, places), directory)
}

const US: &str = r#"input { keyboard { xkb { layout "us"; }; }; }"#;

#[test]
fn a_recording_without_input_devices_or_wayland_still_collects_windows() {
    let (collector, _directory) = start_with(US, false, KeyDisplay::Shortcuts);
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

#[test]
fn an_unreadable_layout_is_warned_about_once() {
    let about_letters = |collector: &Collector| {
        let warnings = collector.warnings();
        let letters = warnings.iter().filter(|w| w.contains("letters"));
        letters.count()
    };
    for (config, expected) in [(US, 0), ("input {", 1)] {
        let (collector, _directory) = start_with(config, false, KeyDisplay::Shortcuts);
        assert_eq!(about_letters(&collector), expected, "{config}");
    }
    let (collector, _directory) = start_with("input {", false, KeyDisplay::Off);
    assert_eq!(about_letters(&collector), 0);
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
    println!("finished");
}
