use super::super::settings::Xkb;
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

/// Every key of a full keyboard that types something on some layout.
fn typing_keys() -> impl Iterator<Item = u16> {
    (2..=13)
        .chain(16..=27)
        .chain(30..=41)
        .chain(43..=53)
        .chain([55, 57, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83])
        .chain([86, 98])
}

fn names(layout: &str, variant: &str, options: &str) -> Xkb {
    Xkb {
        rules: "evdev".into(),
        model: "pc105".into(),
        layout: layout.into(),
        variant: variant.into(),
        options: Some(options.into()),
        keymap: None,
    }
}

fn keymap(layout: &str, options: &str) -> Keymap {
    Keymap::compile(&names(layout, "", options)).expect("xkeyboard-config has this layout")
}

/// A US keymap with some keys replaced.
fn changed(changes: &[(&str, &str)]) -> Keymap {
    let mut text = keymap("us", "")
        .map
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    for (key, symbols) in changes {
        let start = text.find(&format!("key <{key}>")).expect("the key");
        let end = start + text[start..].find("};").expect("its end") + 2;
        text.replace_range(start..end, symbols);
    }
    let xkb = Xkb {
        keymap: Some(text),
        ..Xkb::default()
    };
    Keymap::compile(&xkb).expect("still a keymap")
}

pub(crate) fn shortcuts(layout: &str) -> Keys {
    Keys::Shortcuts(Shortcuts::new(Some(keymap(layout, ""))))
}

pub(crate) fn typing() -> Keys {
    Keys::All(Box::new(plain(names("us", "", ""))))
}

/// Without the machine's own compose table.
fn plain(xkb: Xkb) -> Typing {
    let keymap = Keymap::compile(&xkb).expect("a known layout");
    let mut typing = Typing::new(keymap, RepeatRate::default());
    typing.compose = None;
    typing
}

/// Whether the keys keep anything that a key without a modifier left.
pub(crate) fn remembers_typing(keys: &Keys) -> bool {
    let Keys::Shortcuts(keys) = keys else {
        return true;
    };
    let modifiers_only = keys.held.iter().all(|held| {
        let keymap = keys.keymap.as_ref();
        keymap.is_some_and(|keymap| keymap.is_modifier(held.code))
    });
    !keys.pending.is_empty() || !modifiers_only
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
        let decided = self.keys.decide(self.now_ms * MS);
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
    let layouts = [
        "us", "de", "fr", "ru", "gr", "br", "us,ru", "us,de", "jp", "pl",
    ];
    for layout in layouts {
        let mut board = Board::new(shortcuts(layout));
        board.assert_typing_is_hidden();
        board.with_held(&[], CAPS);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Press);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Release);
        let right_alt_is_alt = ["us", "ru", "us,ru", "jp"].contains(&layout);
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
    assert!(board.keys.decide(130 * MS - 1).is_empty());
    assert_eq!(board.keys.decide(130 * MS).len(), 1);
    assert_eq!(board.keys.next_ns(), None);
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
            board.keys.lost(1, board.now_ms * MS);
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
    board.keys.lost(2, 120 * MS);
    assert_eq!(board.shown(), [""; 0]);
}

/// Without a keymap only positions that type on no keyboard mean anything.
#[test]
fn without_a_known_layout_only_named_keys_show() {
    let mut never = Board::new(Keys::Shortcuts(Shortcuts::new(None)));
    let mut lost = Board::new(shortcuts("us"));
    lost.send(CTRL, Press);
    let Keys::Shortcuts(keys) = &mut lost.keys else {
        unreachable!()
    };
    keys.distrust();
    lost.send(CTRL, Release);
    for board in [&mut never, &mut lost] {
        for held in [CTRL, CAPS, SUPER, LEFT_ALT, SHIFT] {
            board.send(held, Press);
            board.assert_typing_is_hidden();
            assert_eq!(board.tap(ENTER), ["Enter"]);
            board.send(held, Release);
        }
    }
}

#[test]
fn a_configured_swap_makes_the_right_key_ctrl() {
    let keys = Shortcuts::new(Some(keymap("us", "ctrl:swapcaps")));
    let mut board = Board::new(Keys::Shortcuts(keys));
    assert_eq!(board.with_held(&[CAPS], C), ["Ctrl+C"]);
    assert_eq!(board.with_held(&[CTRL], C), [""; 0]);
}

/// `a` in one layout and Ctrl in the other: it types, so it is no modifier.
#[test]
fn a_key_that_types_in_some_layout_is_never_a_modifier() {
    let mixed = changed(&[(
        "AC01",
        "key <AC01> { symbols[1] = [ a, A ], symbols[2] = [ Control_L ] };",
    )]);
    assert!(!mixed.is_modifier(A));
    let mut board = Board::new(Keys::Shortcuts(Shortcuts::new(Some(mixed))));
    board.send(A, Press);
    board.assert_typing_is_hidden();
}

/// The symbol alone does not make a modifier: here it changes nothing, so an
/// app sees plain typing.
#[test]
fn a_modifier_counts_by_what_it_does() {
    let f13 = |symbols| changed(&[("FK13", symbols)]);
    let ctrl = f13("key <FK13> { [ Control_L ] }; modifier_map Control { <FK13> };");
    let mut board = Board::new(Keys::Shortcuts(Shortcuts::new(Some(ctrl))));
    assert_eq!(board.with_held(&[F13], C), ["Ctrl+C"]);
    let nothing = f13("key <FK13> { [ Control_L ], actions[1] = [ NoAction() ] };");
    let mut board = Board::new(Keys::Shortcuts(Shortcuts::new(Some(nothing))));
    board.send(F13, Press);
    board.assert_typing_is_hidden();
}

/// Escape on `a` is typing all the same, and a letter on Escape's place too.
#[test]
fn names_come_from_positions_and_never_cover_a_letter() {
    let odd = changed(&[
        ("AC01", "key <AC01> { [ Escape ] };"),
        ("ESC", "key <ESC> { [ q, Q ] };"),
    ]);
    let mut board = Board::new(Keys::Shortcuts(Shortcuts::new(Some(odd))));
    assert_eq!(board.tap(A), [""; 0]);
    assert_eq!(board.tap(1), [""; 0]);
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
    let mut board = Board::new(Keys::All(Box::new(plain(names("us,de", "", "")))));
    assert_eq!(board.tap(Y), ["text:y"]);
    board.keys.set_layout(2, 1);
    assert_eq!(board.tap(Y), ["text:z"]);
    assert_eq!(board.with_held(&[RIGHT_ALT], E), ["text:€"]);
}

#[test]
fn dead_keys_compose() {
    let mut keys = plain(names("us", "intl", ""));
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
    let mut keys = plain(names("us", "", ""));
    keys.repeat = RepeatRate {
        delay_ms: 600,
        per_second: 10,
    };
    let mut board = Board::new(Keys::All(Box::new(keys)));
    board.at(1, A, Press, 0);
    for n in 0..=30 {
        board.at(1, A, Repeat, (250 + n * 33) * 1_000);
    }
    let decided = board.keys.decide(5_000 * MS);
    assert_eq!(decided.iter().map(|decided| decided.times).sum::<u32>(), 8);
}

#[test]
fn draw_key_names() {
    let codes = ["rightctrl", "KEY_RIGHTALT", "f1", "F12", "f24", "capslock"]
        .map(|name| DrawKey::parse(name).map(|key| key.0));
    assert_eq!(codes, [97, 100, 59, 88, 194, 58].map(Some));
    for name in ["a", "space", "f0", "f25", "f", ""] {
        assert_eq!(DrawKey::parse(name), None, "{name}");
    }
}
