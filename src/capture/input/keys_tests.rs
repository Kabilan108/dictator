use std::cell::{Cell, RefCell};

use super::*;
use Motion::{Press, Release, Repeat};

const CTRL: u16 = 29;
const SHIFT: u16 = 42;
const LEFT_ALT: u16 = 56;
const RIGHT_ALT: u16 = 100;
const SUPER: u16 = 125;
const CAPS: u16 = 58;
const F13: u16 = 183;
const A: u16 = 30;
const C: u16 = 46;
const E: u16 = 18;
const P: u16 = 25;
const Y: u16 = 21;
const ENTER: u16 = 28;
const TAB: u16 = 15;
const BACKSPACE: u16 = 14;
const SPACE: u16 = 57;
const KP1: u16 = 79;
const KP_PLUS: u16 = 78;

/// Every key of a full keyboard that types something on some layout.
fn typing_keys() -> impl Iterator<Item = u16> {
    (2..=13)
        .chain(16..=27)
        .chain(30..=41)
        .chain(43..=53)
        .chain([55, 57, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83])
        .chain([86, 98])
}

/// What niri announces for a layout.
pub(crate) fn announced(layout: &str, variant: &str, options: &str) -> String {
    let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
    let map = xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        layout,
        variant,
        Some(options.into()),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    );
    let map = map.expect("xkeyboard-config has this layout");
    map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
}

/// What wtype brings: only the keys it needs, and no names.
pub(crate) fn a_programs_own() -> String {
    r#"xkb_keymap {
        xkb_keycodes "(unnamed)" { minimum = 8; maximum = 39; <K1> = 38; <K2> = 37; };
        xkb_types "(unnamed)" { include "complete" };
        xkb_compatibility "(unnamed)" { include "complete" };
        xkb_symbols "(unnamed)" { key <K1> { [ s ] }; key <K2> { [ e ] }; };
    };"#
    .to_owned()
}

fn keymap(layout: &str, variant: &str, options: &str) -> Keymap {
    Keymap::read(announced(layout, variant, options)).expect("niri's own text")
}

/// A US keymap with some keys replaced.
fn changed(changes: &[(&str, &str)]) -> Keymap {
    let mut text = announced("us", "", "");
    for (key, symbols) in changes {
        let start = text.find(&format!("key <{key}>")).expect("the key");
        let end = start + text[start..].find("};").expect("its end") + 2;
        text.replace_range(start..end, symbols);
    }
    Keymap::read(text).expect("still a keymap")
}

fn shortcuts(layout: &str) -> Keys {
    Keys::Shortcuts(Shortcuts::new(keymap(layout, "", "")))
}

fn typing() -> Keys {
    Keys::All(Box::new(plain(keymap("us", "", ""))))
}

/// Without the machine's own compose table.
fn plain(keymap: Keymap) -> Typing {
    let mut typing = Typing::new(keymap);
    typing.compose = None;
    typing
}

/// Every modifier is still down, and the compositor answers at once.
pub(crate) struct Calm;

impl Witness for Calm {
    fn now_ns(&self) -> u64 {
        0
    }

    fn ask(&self) -> Option<u64> {
        Some(0)
    }

    fn is_down(&self, _: u32, _: u16) -> Option<bool> {
        Some(true)
    }
}

/// Whether the keys keep anything that a key without a modifier left.
pub(crate) fn remembers_typing(keys: &Keys) -> bool {
    let Keys::Shortcuts(keys) = keys else {
        return true;
    };
    let mut held = keys.held.iter();
    !keys.pending.is_empty() || held.any(|held| keys.keymap.modifier(held.code).is_none())
}

struct Board {
    keys: Keys,
    now_ms: u64,
}

impl Board {
    fn new(keys: Keys) -> Self {
        Self {
            keys,
            now_ms: 1_000,
        }
    }

    fn at(&mut self, device: u32, code: u16, motion: Motion, us: u64) {
        self.keys.input(KeyInput {
            device,
            code,
            motion,
            at_ns: us * 1_000,
        });
    }

    fn send(&mut self, code: u16, motion: Motion) {
        self.now_ms += 20;
        self.at(1, code, motion, self.now_ms * 1_000);
    }

    /// Everything that can be decided a while later.
    fn shown(&mut self) -> Vec<String> {
        self.now_ms += 100;
        let decided = self.keys.decide(self.now_ms * MS, 0, &Calm);
        decided
            .into_iter()
            .map(|decided| match decided.shown {
                Shown::Chord(label) => label,
                Shown::Text(text) => format!("text:{text}"),
                Shown::Erase => "erase".into(),
            })
            .collect()
    }

    fn tap(&mut self, code: u16) -> Vec<String> {
        self.send(code, Press);
        let shown = self.shown();
        self.send(code, Release);
        shown
    }

    fn with_held(&mut self, held: &[u16], code: u16) -> Vec<String> {
        for &modifier in held {
            self.send(modifier, Press);
        }
        let shown = self.tap(code);
        for &modifier in held {
            self.send(modifier, Release);
        }
        shown
    }

    #[track_caller]
    fn assert_typing_is_hidden(&mut self) {
        for code in typing_keys() {
            self.send(code, Press);
            assert!(!remembers_typing(&self.keys), "{code} is kept");
            self.send(code, Repeat);
            self.send(code, Release);
            assert_eq!(self.shown(), [""; 0], "{code}");
        }
    }
}

#[test]
fn shortcuts_hide_typing_on_every_layout_and_level() {
    let plain = [
        "us", "de", "fr", "ru", "gr", "br", "us,ru", "us,de", "jp", "pl",
    ];
    let plain = plain.map(|layout| (layout, "", ""));
    let odd = [
        ("us", "intl", ""),
        ("br", "thinkpad", ""),
        ("us,ru", "", "grp:ctrl_shift_toggle"),
        ("us,ru", "", "ctrl:swapcaps"),
    ];
    for (layout, variant, options) in plain.into_iter().chain(odd) {
        let keys = Shortcuts::new(keymap(layout, variant, options));
        let mut board = Board::new(Keys::Shortcuts(keys));
        board.assert_typing_is_hidden();
        board.with_held(&[], CAPS);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Press);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Release);
        let right_alt_is_alt = ["us", "ru", "us,ru", "jp"].contains(&layout) && variant.is_empty();
        if !right_alt_is_alt {
            board.send(RIGHT_ALT, Press);
            board.assert_typing_is_hidden();
            board.send(SHIFT, Press);
            board.assert_typing_is_hidden();
        }
    }
}

#[test]
fn chords_are_named_with_their_modifiers() {
    let mut board = Board::new(shortcuts("us"));
    let cases: [(&[u16], u16, &str); 10] = [
        (&[CTRL, SHIFT], P, "Ctrl+Shift+P"),
        (&[97], C, "Ctrl+C"),
        (&[SUPER], ENTER, "Super+Enter"),
        (&[LEFT_ALT], 62, "Alt+F4"),
        (&[RIGHT_ALT], A, "Alt+A"),
        (&[CTRL, SHIFT], 2, "Ctrl+Shift+1"),
        (&[CTRL], SPACE, "Ctrl+Space"),
        (&[SHIFT], TAB, "Shift+Tab"),
        (&[CTRL, LEFT_ALT], 59, "Ctrl+Alt+F1"),
        (&[], 105, "Left"),
    ];
    for (held, code, label) in cases {
        assert_eq!(board.with_held(held, code), [label]);
    }
}

#[test]
fn chords_on_other_layouts_use_the_key_apps_match() {
    let chord = |layout, code| Board::new(shortcuts(layout)).with_held(&[CTRL], code);
    assert_eq!(chord("ru,us", C), ["Ctrl+C"]);
    assert_eq!(chord("ru", C), ["Ctrl+С"]);
    let mut board = Board::new(shortcuts("us,de"));
    assert_eq!(board.with_held(&[CTRL], Y), ["Ctrl+Y"]);
    board.keys.set_layout(2, 1);
    assert_eq!(board.with_held(&[CTRL], Y), ["Ctrl+Z"]);
    // A paste's keymap has one layout.
    board.keys.set_layout(1, 0);
    assert_eq!(board.with_held(&[CTRL], Y), ["Ctrl+Z"]);
}

/// Each line is a leak a review reproduced: Ctrl goes up on one keyboard and
/// `c` down on another so close together that their order means nothing.
#[test]
fn a_release_around_the_key_leaves_no_chord_in_either_order() {
    for release_us in [95_000, 96_000, 99_999, 100_000, 100_001, 105_000, 120_000] {
        for release_first in [true, false] {
            let mut board = Board::new(shortcuts("us"));
            board.at(1, CTRL, Press, 10_000);
            if release_first {
                board.at(1, CTRL, Release, release_us);
            }
            board.at(2, C, Press, 100_000);
            if !release_first {
                board.at(1, CTRL, Release, release_us);
            }
            assert_eq!(board.shown(), [""; 0], "{release_us} {release_first}");
            assert!(!remembers_typing(&board.keys));
        }
    }
}

#[test]
fn a_modifier_must_be_down_well_before_the_key() {
    let chord = |press_us| {
        let mut board = Board::new(shortcuts("us"));
        board.at(1, CTRL, Press, press_us);
        board.at(1, C, Press, 100_000);
        board.shown()
    };
    assert_eq!(chord(94_999), ["Ctrl+C"]);
    for press_us in [95_000, 99_000, 100_000, 100_500] {
        assert_eq!(chord(press_us), [""; 0], "{press_us}");
    }
    // Another modifier goes down right beside the key.
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(2, C, Press, 100_000);
    board.at(1, SHIFT, Press, 97_000);
    assert_eq!(board.shown(), [""; 0]);
}

#[test]
fn nothing_shows_before_its_time() {
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(1, C, Press, 100_000);
    assert_eq!(board.keys.next_ns(), Some(130 * MS));
    assert!(board.keys.decide(130 * MS - 1, 0, &Calm).is_empty());
    assert_eq!(board.keys.decide(130 * MS, 0, &Calm).len(), 1);
    assert_eq!(board.keys.next_ns(), None);
}

/// Answers nothing by itself.
struct Told {
    now_ms: Cell<u64>,
    asked: Cell<u64>,
    reachable: bool,
    down: RefCell<Vec<(u32, u16)>>,
    unknown: bool,
    /// How long a look at a keyboard takes.
    look_ms: u64,
}

impl Told {
    fn new(down: &[(u32, u16)]) -> Self {
        Self {
            now_ms: Cell::new(0),
            asked: Cell::new(0),
            reachable: true,
            down: RefCell::new(down.to_vec()),
            unknown: false,
            look_ms: 0,
        }
    }
}

impl Witness for Told {
    fn now_ns(&self) -> u64 {
        self.now_ms.get() * MS
    }

    fn ask(&self) -> Option<u64> {
        self.asked.set(self.asked.get() + 1);
        self.reachable.then_some(self.asked.get())
    }

    fn is_down(&self, device: u32, code: u16) -> Option<bool> {
        self.now_ms.set(self.now_ms.get() + self.look_ms);
        (!self.unknown).then(|| self.down.borrow().contains(&(device, code)))
    }
}

impl Board {
    fn told(&mut self, told: &Told, ms: u64, answered: u64) -> Vec<String> {
        self.told_up_to(told, ms, ms, answered)
    }

    /// As it is in use: only events up to `looked_ms` are in.
    fn told_up_to(&mut self, told: &Told, looked_ms: u64, ms: u64, answered: u64) -> Vec<String> {
        told.now_ms.set(ms);
        let decided = self.keys.decide(looked_ms * MS, answered, told);
        let texts = decided.into_iter().map(|decided| match decided.shown {
            Shown::Chord(label) => label,
            Shown::Text(_) | Shown::Erase => unreachable!(),
        });
        texts.collect()
    }
}

/// Ctrl at 10 ms, then a key at 100 ms on another keyboard.
fn chord_with(code: u16) -> Board {
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(2, code, Press, 100_000);
    board
}

#[test]
fn a_chord_shows_once_the_compositor_has_answered() {
    let told = Told::new(&[(1, CTRL)]);
    let mut board = chord_with(C);
    board.at(2, ENTER, Press, 110_000);
    assert_eq!(board.told(&told, 129, 0), [""; 0]);
    assert_eq!(told.asked.get(), 0);
    // Asked about once, and nothing overtakes it.
    for ms in [130, 150, 300] {
        assert_eq!(board.told(&told, ms, 0), [""; 0]);
    }
    assert_eq!(told.asked.get(), 2);
    assert_eq!(board.keys.next_ns(), Some(380 * MS));
    assert_eq!(board.told(&told, 301, 1), ["Ctrl+C"]);
    assert_eq!(board.told(&told, 302, 2), ["Ctrl+Enter"]);
    assert_eq!(board.keys.next_ns(), None);
}

#[test]
fn without_an_answer_only_a_named_key_is_left() {
    for reachable in [true, false] {
        for (code, left) in [(C, &[][..]), (ENTER, &["Enter"][..])] {
            let told = Told {
                reachable,
                ..Told::new(&[(1, CTRL)])
            };
            let mut board = chord_with(code);
            let mut shown = board.told(&told, 130, 0);
            assert!(shown.is_empty() || !reachable);
            shown.extend(board.told(&told, 379, 0));
            assert!(shown.is_empty() || !reachable);
            shown.extend(board.told(&told, 380, 0));
            assert_eq!(shown, left);
            assert_eq!(board.keys.next_ns(), None);
        }
    }
}

/// Another program has the keyboard to itself, and Ctrl went up there.
#[test]
fn a_modifier_that_is_not_down_any_more_takes_its_chord_along() {
    for unknown in [false, true] {
        let told = Told {
            unknown,
            ..Told::new(&[])
        };
        let mut board = chord_with(C);
        let mut shown = board.told(&told, 130, 1);
        shown.extend(board.told(&told, 132, 1));
        assert_eq!(shown, [""; 0]);
        assert!(!remembers_typing(&board.keys));
        // It holds nothing any more, whatever is asked next.
        board.at(2, C, Press, 200_000);
        assert!(!remembers_typing(&board.keys));
        // Pressed again it counts again.
        board.at(1, CTRL, Press, 300_000);
        board.at(2, C, Press, 400_000);
        let told = Told::new(&[(1, CTRL)]);
        assert_eq!(board.told(&told, 430, 1), ["Ctrl+C"]);
    }
}

/// The keyboard already says it is up while its release is still being read.
#[test]
fn a_quick_chord_shows_although_its_modifier_is_up_by_then() {
    for (release_us, heard) in [(130_500, true), (131_500, true), (125_000, false)] {
        let told = Told::new(&[]);
        let mut board = chord_with(C);
        if release_us < 130_000 {
            board.at(1, CTRL, Release, release_us);
        }
        assert_eq!(board.told(&told, 130, 1), [""; 0]);
        if release_us > 130_000 {
            assert_eq!(board.keys.next_ns(), Some(132 * MS));
            board.at(1, CTRL, Release, release_us);
        }
        let shown = board.told(&told, 132, 1);
        assert_eq!(shown.len(), usize::from(heard), "{release_us}");
    }
    // Another keyboard's Ctrl going up does not explain it.
    let told = Told::new(&[]);
    let mut board = chord_with(C);
    assert_eq!(board.told(&told, 130, 1), [""; 0]);
    board.at(3, CTRL, Release, 131_000);
    assert_eq!(board.told(&told, 132, 1), [""; 0]);
}

/// Ctrl went up unheard before the letter, which the look at the keyboard
/// shows. Nothing that is heard later makes up for that.
#[test]
fn a_failed_look_is_final_whatever_comes_after_it() {
    let later: [&[(Motion, u64)]; 4] = [
        &[(Press, 600_000), (Release, 690_000)],
        &[(Release, 690_000)],
        &[(Release, 545_000)],
        &[(Press, 531_000), (Release, 531_500)],
    ];
    for events in later {
        let told = Told::new(&[]);
        let mut board = Board::new(shortcuts("us"));
        board.at(1, CTRL, Press, 10_000);
        board.at(2, A, Press, 500_000);
        assert_eq!(board.told(&told, 530, 0), [""; 0]);
        for &(motion, us) in events {
            board.at(1, CTRL, motion, us);
        }
        assert_eq!(board.told(&told, 705, 1), [""; 0]);
        assert_eq!(board.told(&told, 900, 1), [""; 0]);
        assert!(!remembers_typing(&board.keys));
    }
}

/// Down when the keyboard is looked at, but it had to be pressed again for
/// that: the first press went up unheard.
#[test]
fn a_modifier_pressed_anew_confirms_nothing_from_before() {
    for looked in [true, false] {
        let told = Told::new(&[(1, CTRL)]);
        let mut board = chord_with(A);
        if looked {
            assert_eq!(board.told(&told, 130, 0), [""; 0]);
        }
        board.at(1, CTRL, Press, 131_000);
        assert_eq!(board.told(&told, 135, 1), [""; 0]);
        board.at(2, C, Press, 200_000);
        assert_eq!(board.told(&told, 230, 2), ["Ctrl+C"]);
    }
    // Heard to go up first, it was down at the letter.
    let told = Told::new(&[]);
    let mut board = chord_with(C);
    assert_eq!(board.told(&told, 130, 0), [""; 0]);
    board.at(1, CTRL, Release, 131_000);
    board.at(1, CTRL, Press, 150_000);
    assert_eq!(board.told(&told, 160, 1), ["Ctrl+C"]);
}

/// The keyboard says it is down because of a press that is not in yet.
#[test]
fn a_press_still_on_its_way_confirms_nothing_from_before() {
    for pressed_anew in [true, false] {
        let told = Told::new(&[(1, CTRL)]);
        let mut board = chord_with(A);
        assert_eq!(board.told_up_to(&told, 148, 150, 1), [""; 0]);
        assert_eq!(board.keys.next_ns(), Some(150 * MS));
        if pressed_anew {
            board.at(1, CTRL, Press, 149_000);
        }
        let shown = board.told_up_to(&told, 150, 152, 1);
        assert_eq!(shown.len(), usize::from(!pressed_anew));
        assert!(!remembers_typing(&board.keys));
    }
}

#[test]
fn a_late_look_at_the_keyboard_proves_nothing() {
    for (ms, shown) in [(130, true), (160, true), (161, false), (600, false)] {
        let told = Told::new(&[(1, CTRL)]);
        let shows = board_shows(&mut chord_with(C), &told, ms);
        assert_eq!(shows, shown, "{ms}");
    }
    // A release that was heard needs no look, unless it came as late.
    for (release_us, shown) in [(140_000, true), (160_000, true), (161_000, false)] {
        let told = Told::new(&[]);
        let mut board = chord_with(C);
        board.at(1, CTRL, Release, release_us);
        assert_eq!(board_shows(&mut board, &told, 600), shown, "{release_us}");
    }
}

fn board_shows(board: &mut Board, told: &Told, ms: u64) -> bool {
    !board.told(told, ms, 1).is_empty()
}

#[test]
fn an_answer_that_is_read_too_late_does_not_count() {
    for (ms, shown) in [(379, true), (380, false), (400, false)] {
        let told = Told::new(&[(1, CTRL)]);
        let mut board = chord_with(C);
        assert_eq!(board.told(&told, 130, 0), [""; 0]);
        assert_eq!(board_shows(&mut board, &told, ms), shown, "{ms}");
    }
}

/// The time for the answer runs from the question, however long the look at
/// the keyboard after it took.
#[test]
fn a_slow_look_gives_the_answer_no_more_time() {
    for (ms, shown) in [(379, true), (380, false)] {
        let told = Told {
            look_ms: 20,
            ..Told::new(&[(1, CTRL)])
        };
        let mut board = chord_with(C);
        assert_eq!(board.told(&told, 130, 0), [""; 0]);
        assert_eq!(board_shows(&mut board, &told, ms), shown, "{ms}");
    }
}

#[test]
fn an_uncertain_named_key_shows_without_modifiers() {
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(2, ENTER, Press, 100_000);
    board.at(1, CTRL, Release, 101_000);
    assert_eq!(board.shown(), ["Enter"]);
}

#[test]
fn a_modifier_that_was_not_seen_going_down_counts_for_nothing() {
    let mut board = Board::new(shortcuts("us"));
    board.send(CTRL, Repeat);
    assert_eq!(board.tap(C), [""; 0]);
    board.send(CTRL, Release);
    assert_eq!(board.with_held(&[CTRL], C), ["Ctrl+C"]);
    for forget in [true, false] {
        board.send(CTRL, Press);
        if forget {
            board.keys.forget();
        } else {
            board.keys.lost(board.now_ms * MS);
        }
        assert_eq!(board.tap(C), [""; 0]);
        assert_eq!(board.tap(ENTER), ["Enter"]);
        board.send(CTRL, Release);
        assert_eq!(board.with_held(&[CTRL], C), ["Ctrl+C"]);
    }
}

#[test]
fn losing_a_keyboard_takes_back_what_was_not_decided() {
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(1, C, Press, 100_000);
    board.keys.lost(120 * MS);
    assert_eq!(board.shown(), [""; 0]);
}

/// niri takes all keyboards for one: the first release of a key ends it, and
/// a keyboard that leaves takes with it whatever it may have held.
#[test]
fn one_keyboard_can_end_what_another_holds() {
    for lost in [false, true] {
        let mut board = Board::new(shortcuts("us"));
        board.at(1, CTRL, Press, 10_000);
        board.at(2, CTRL, Press, 20_000);
        if lost {
            board.keys.lost(30 * MS);
        } else {
            board.at(2, CTRL, Release, 30_000);
        }
        board.at(1, C, Press, 100_000);
        assert_eq!(board.shown(), [""; 0]);
        board.at(1, CTRL, Release, 200_000);
        board.at(1, CTRL, Press, 210_000);
        board.at(2, C, Press, 300_000);
        assert_eq!(board.shown(), ["Ctrl+C"]);
    }
}

/// Two keyboards' clocks differ: the press may have come first, and then the
/// other keyboard's release has ended the key.
#[test]
fn a_modifier_pressed_right_beside_a_release_does_not_count() {
    for (release_us, counts) in [(48_000, false), (52_000, false), (40_000, true)] {
        let mut board = Board::new(shortcuts("us"));
        board.at(2, CTRL, Press, 10_000);
        board.at(2, CTRL, Release, release_us);
        board.at(1, CTRL, Press, 50_000);
        board.at(1, C, Press, 200_000);
        let shown = board.shown();
        assert_eq!(shown.len(), usize::from(counts), "{release_us}: {shown:?}");
    }
}

#[test]
fn a_configured_swap_makes_the_right_key_ctrl() {
    let keys = Shortcuts::new(keymap("us", "", "ctrl:swapcaps"));
    let mut board = Board::new(Keys::Shortcuts(keys));
    assert_eq!(board.with_held(&[CAPS], C), ["Ctrl+C"]);
    assert_eq!(board.with_held(&[CTRL], C), [""; 0]);
}

fn board(keymap: Keymap) -> Board {
    Board::new(Keys::Shortcuts(Shortcuts::new(keymap)))
}

/// A key that is Ctrl only sometimes makes it unclear when Ctrl is held at
/// all, so no Ctrl chord shows any more. Other modifiers are not affected.
#[test]
fn a_modifier_some_key_has_only_at_times_is_given_up() {
    let left =
        |actions: &str| format!("key <LCTL> {{ [ Control_L ], actions[1] = [ {actions} ] }};");
    let changes = [
        (
            "AC01",
            "key <AC01> { symbols[1] = [ a, A ], symbols[2] = [ Control_L ] };\
             modifier_map Control { <AC01> };"
                .to_owned(),
        ),
        (
            "AC01",
            "key <AC01> { [ a, Control_L ] }; modifier_map Control { <AC01> };".to_owned(),
        ),
        (
            "LCTL",
            "key <LCTL> { [ Control_L, ISO_Next_Group ] };".to_owned(),
        ),
        ("LCTL", left("LatchMods(mods=Control)")),
        ("LCTL", left("LockMods(mods=Control)")),
        ("LCTL", left("SetMods(mods=Control+Shift)")),
        // Ctrl, but not while another Ctrl is held.
        (
            "LCTL",
            "key <LCTL> { type=\"PC_CONTROL_LEVEL2\", symbols[1] = [ Control_L, Control_L ], \
             actions[1] = [ SetMods(mods=Control), NoAction() ] };"
                .to_owned(),
        ),
    ];
    for (key, symbols) in changes {
        let mut board = board(changed(&[(key, &symbols)]));
        for ctrl in [CTRL, 97] {
            board.send(ctrl, Press);
            board.assert_typing_is_hidden();
            board.send(ctrl, Release);
        }
        board.send(A, Press);
        board.assert_typing_is_hidden();
        board.send(A, Release);
        assert_eq!(board.with_held(&[SUPER], C), ["Super+C"], "{symbols}");
    }
}

/// Newer stock layouts have Meta beside Alt on the same key, doing the same.
#[test]
fn a_second_level_that_does_the_same_is_no_reason_for_doubt() {
    let two = "key <LALT> { [ Alt_L, Meta_L ] };";
    let mut board = board(changed(&[("LALT", two)]));
    assert_eq!(board.with_held(&[LEFT_ALT], C), ["Alt+C"]);
    assert_eq!(board.with_held(&[SHIFT, LEFT_ALT], C), ["Alt+Shift+C"]);
}

#[test]
fn a_number_pad_is_never_part_of_a_chord() {
    let mut board = Board::new(shortcuts("us"));
    for code in [55, 74, KP_PLUS, KP1, 98] {
        assert_eq!(board.with_held(&[CTRL], code), [""; 0], "{code}");
    }
}

/// A keyboard that only niri hears can end any modifier, so none counts, and
/// one held since then does not count afterwards either.
#[test]
fn an_unseen_keyboard_leaves_only_named_keys() {
    let mut board = Board::new(shortcuts("us"));
    board.at(1, CTRL, Press, 10_000);
    board.at(1, C, Press, 100_000);
    board.keys.set_unseen(true, 110 * MS);
    assert_eq!(board.shown(), [""; 0]);
    assert_eq!(board.with_held(&[SUPER], C), [""; 0]);
    assert_eq!(board.with_held(&[SUPER], ENTER), ["Enter"]);
    board.send(CTRL, Press);
    board.keys.set_unseen(false, board.now_ms * MS);
    assert_eq!(board.tap(C), [""; 0]);
    assert_eq!(board.with_held(&[SUPER], C), ["Super+C"]);
}

#[test]
fn a_layout_switch_on_ctrl_and_shift_leaves_super_and_alt() {
    let mut board = board(keymap("us,ru", "", "grp:ctrl_shift_toggle"));
    assert_eq!(board.with_held(&[CTRL], C), [""; 0]);
    assert_eq!(board.with_held(&[SUPER], C), ["Super+C"]);
    assert_eq!(board.with_held(&[LEFT_ALT], C), ["Alt+C"]);
}

/// The symbol alone does not make a modifier: here it changes nothing, so an
/// app sees plain typing.
#[test]
fn a_modifier_counts_by_what_it_does() {
    let f13 = |symbols| board(changed(&[("FK13", symbols)]));
    let mut ctrl = f13("key <FK13> { [ Control_L ] }; modifier_map Control { <FK13> };");
    assert_eq!(ctrl.with_held(&[F13], C), ["Ctrl+C"]);
    let mut nothing = f13("key <FK13> { [ Control_L ], actions[1] = [ NoAction() ] };");
    nothing.send(F13, Press);
    nothing.assert_typing_is_hidden();
}

#[test]
fn names_come_from_the_map_and_never_cover_typing() {
    let mut board = board(changed(&[
        ("CAPS", "key <CAPS> { [ Escape ] };"),
        ("ESC", "key <ESC> { [ q, Q ] };"),
        ("TAB", "key <TAB> { [ Tab, dead_acute ] };"),
        (
            "RTRN",
            "key <RTRN> { symbols[1] = [ Return ], symbols[2] = [ BackSpace ] };",
        ),
    ]));
    assert_eq!(board.tap(CAPS), ["Escape"]);
    for code in [1, TAB, ENTER] {
        assert_eq!(board.tap(code), [""; 0], "{code}");
    }
    assert_eq!(board.tap(BACKSPACE), ["Backspace"]);
}

/// `br(thinkpad)` has `/` where Right Ctrl is.
#[test]
fn a_key_types_if_it_does_at_any_level_of_any_layout() {
    const RIGHT_CTRL: u16 = 97;
    assert!(!keymap("us,de", "", "").types(RIGHT_CTRL));
    assert!(keymap("br", "thinkpad", "").types(RIGHT_CTRL));
    assert!(keymap("us,br", ",thinkpad", "").types(RIGHT_CTRL));
    assert!(keymap("us", "intl", "").types(40));
    assert!(!keymap("us", "", "").types(F13));
}

#[test]
fn all_shows_typed_text() {
    let mut board = Board::new(typing());
    assert_eq!(board.tap(A), ["text:a"]);
    assert_eq!(board.with_held(&[SHIFT], A), ["text:A"]);
    assert_eq!(board.tap(SPACE), ["text: "]);
    assert_eq!(board.tap(BACKSPACE), ["erase"]);
    assert_eq!(board.with_held(&[CTRL], BACKSPACE), ["Ctrl+Backspace"]);
    assert_eq!(board.with_held(&[CTRL], C), ["Ctrl+C"]);
    let Keys::All(keys) = &mut board.keys else {
        unreachable!()
    };
    keys.set_locks(true, true);
    assert_eq!(board.tap(A), ["text:A"]);
    assert_eq!(board.tap(KP1), ["text:1"]);
    board.keys.forget();
    assert_eq!(board.tap(A), ["text:A"]);
}

#[test]
fn all_follows_the_active_layout() {
    let mut board = Board::new(Keys::All(Box::new(plain(keymap("us,de", "", "")))));
    assert_eq!(board.tap(Y), ["text:y"]);
    board.keys.set_layout(2, 1);
    assert_eq!(board.tap(Y), ["text:z"]);
    assert_eq!(board.with_held(&[RIGHT_ALT], E), ["text:€"]);
}

#[test]
fn dead_keys_compose() {
    let mut keys = plain(keymap("us", "intl", ""));
    let table = xkb::compose::Table::new_from_buffer(
        &keys.keymap.context,
        "<dead_acute> <e> : \"é\" eacute\n",
        "C",
        xkb::compose::FORMAT_TEXT_V1,
        xkb::compose::COMPILE_NO_FLAGS,
    )
    .expect("a valid compose table");
    let compose = xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS);
    keys.compose = Some(compose);
    let mut board = Board::new(Keys::All(Box::new(keys)));
    assert_eq!(board.tap(40), [""; 0]);
    assert_eq!(board.tap(E), ["text:é"]);
}

#[test]
fn typed_repeats_follow_niris_rate_not_the_kernels() {
    let mut keys = plain(keymap("us", "", ""));
    keys.repeat = RepeatRate {
        delay_ms: 600,
        per_second: 10,
    };
    let mut board = Board::new(Keys::All(Box::new(keys)));
    board.at(1, A, Press, 0);
    for n in 0..=30 {
        board.at(1, A, Repeat, (250 + n * 33) * 1_000);
    }
    let decided = board.keys.decide(5_000 * MS, 0, &Calm);
    assert_eq!(decided.iter().map(|decided| decided.times).sum::<u32>(), 8);
}

#[test]
fn draw_key_names() {
    let codes = ["rightctrl", "KEY_RIGHTALT", "f1", "F12", "f24", "capslock"]
        .map(|name| DrawKey::parse(name).map(|key| key.0));
    assert_eq!(codes, [97, 100, 59, 88, 194, 58].map(Some));
    let label = |name: &str| DrawKey::parse(name).unwrap().label();
    assert_eq!(label("leftalt"), "Left Alt");
    assert_eq!(label("menu"), "Menu");
    for number in 1..=24 {
        let name = format!("f{number}");
        assert_eq!(label(&name), name.to_uppercase());
    }
    for name in ["a", "space", "f0", "f25", "f", ""] {
        assert_eq!(DrawKey::parse(name), None, "{name}");
    }
}
