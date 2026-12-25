use super::*;
use Motion::{AlreadyDown, Press, Release, Repeat};

const CTRL: u16 = 29;
const SHIFT: u16 = 42;
const SUPER: u16 = 125;
const A: u16 = 30;
const C: u16 = 46;
const CAPS: u16 = 58;
const LEFT_ALT: u16 = 56;
const RIGHT_ALT: u16 = 100;
const E: u16 = 18;
const ONE: u16 = 2;
const SPACE: u16 = 57;
const KP1: u16 = 79;
const BACKSPACE: u16 = 14;
const LEFT_BRACKET: u16 = 26;

/// Every key of a full keyboard that types something on some layout.
fn typing_keys() -> impl Iterator<Item = u16> {
    (2..=13)
        .chain(16..=27)
        .chain(30..=41)
        .chain(43..=53)
        .chain([
            55, 57, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 86, 98,
        ])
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

fn keymap(layouts: &str, variants: &str, options: &str) -> String {
    KeyTracker::new()
        .compile(&names(layouts, variants, options))
        .expect("xkeyboard-config has this layout")
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
}

fn tracker(configured: Option<Xkb>, announced: String) -> KeyTracker {
    let mut tracker = KeyTracker::new();
    tracker.compose = None;
    tracker.announce(announced);
    tracker.set_configured(configured);
    tracker
}

/// The normal case: niri's config says what the compositor uses.
pub(crate) fn confirmed(layouts: &str, options: &str) -> KeyTracker {
    let announced = keymap(layouts, "", options);
    let tracker = tracker(Some(names(layouts, "", options)), announced);
    assert!(tracker.is_confirmed(), "{layouts}");
    tracker
}

struct Board {
    tracker: KeyTracker,
    mode: KeyDisplay,
    certain: bool,
    now_ms: u64,
}

impl Board {
    fn new(mode: KeyDisplay, layouts: &str) -> Self {
        Self::with(mode, confirmed(layouts, ""))
    }

    fn with(mode: KeyDisplay, tracker: KeyTracker) -> Self {
        Self {
            tracker,
            mode,
            certain: true,
            now_ms: 0,
        }
    }

    fn send(&mut self, code: u16, motion: Motion) -> Option<String> {
        self.now_ms += 10;
        self.send_at(code, motion, self.now_ms)
            .map(|(text, _)| text)
    }

    fn send_at(&mut self, code: u16, motion: Motion, ms: u64) -> Option<(String, u32)> {
        self.send_from(1, code, motion, ms)
    }

    fn send_from(
        &mut self,
        device: u32,
        code: u16,
        motion: Motion,
        ms: u64,
    ) -> Option<(String, u32)> {
        let input = KeyInput {
            device,
            code,
            motion,
            at_ns: ms * MS,
        };
        let showing = Showing {
            mode: self.mode,
            draw_key: DrawKey::default(),
            certain: self.certain,
        };
        let key = self.tracker.key(input, showing);
        key.map(|(shown, times)| {
            let text = match shown {
                Shown::Chord(label) => label,
                Shown::Text(text) => format!("text:{text}"),
                Shown::Erase => "erase".into(),
            };
            (text, times)
        })
    }

    fn tap(&mut self, code: u16) -> Option<String> {
        let shown = self.send(code, Press);
        assert_eq!(self.send(code, Release), None);
        shown
    }

    fn with_held(&mut self, held: &[u16], code: u16) -> Option<String> {
        for &modifier in held {
            assert_eq!(self.send(modifier, Press), None);
        }
        let shown = self.tap(code);
        for &modifier in held {
            assert_eq!(self.send(modifier, Release), None);
        }
        shown
    }

    #[track_caller]
    fn assert_typing_is_hidden(&mut self) {
        for code in typing_keys() {
            assert!(self.send(code, Press).is_none(), "press of {code}");
            for ms in [700, 1_000, 5_000] {
                let at = self.now_ms + ms;
                assert!(self.send_at(code, Repeat, at).is_none(), "repeat of {code}");
            }
            assert!(self.send(code, Release).is_none());
        }
    }
}

#[test]
fn shortcuts_hide_typing_on_every_layout_and_level() {
    let altgr = RIGHT_ALT;
    for layouts in [
        "us", "de", "fr", "ru", "gr", "br", "us,ru", "us,de", "jp", "pl",
    ] {
        let mut board = Board::new(KeyDisplay::Shortcuts, layouts);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Press);
        board.assert_typing_is_hidden();
        board.send(SHIFT, Release);
        board.tracker.set_locks(true, true);
        board.assert_typing_is_hidden();
        board.tracker.set_locks(false, false);
        let right_alt_is_alt = ["us", "ru", "us,ru", "jp"].contains(&layouts);
        if !right_alt_is_alt {
            board.send(altgr, Press);
            board.assert_typing_is_hidden();
            board.send(SHIFT, Press);
            board.assert_typing_is_hidden();
        }
    }
}

#[test]
fn shortcuts_hide_altgr_typing_while_the_layout_switch_is_still_on_its_way() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us,de");
    board.send(RIGHT_ALT, Press);
    board.assert_typing_is_hidden();
}

#[test]
fn chords_are_named_with_their_modifiers() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    let cases: [(&[u16], u16, &str); 9] = [
        (&[CTRL, SHIFT], 25, "Ctrl+Shift+P"),
        (&[97], C, "Ctrl+C"),
        (&[SUPER], KEY_ENTER, "Super+Enter"),
        (&[LEFT_ALT], 62, "Alt+F4"),
        (&[RIGHT_ALT], A, "Alt+A"),
        (&[CTRL, SHIFT], ONE, "Ctrl+Shift+1"),
        (&[CTRL], SPACE, "Ctrl+Space"),
        (&[SHIFT], 15, "Shift+Tab"),
        (&[], 105, "Left"),
    ];
    for (held, code, label) in cases {
        assert_eq!(board.with_held(held, code).as_deref(), Some(label));
    }
    for code in [KEY_ENTER, 1, 15, 14, 59, 68, 87, 103, 108, 111] {
        assert!(board.tap(code).is_some(), "named key {code}");
    }
}

#[test]
fn a_chord_ends_with_its_modifier() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.send(CTRL, Press);
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    board.send(CTRL, Release);
    board.assert_typing_is_hidden();
}

#[test]
fn a_letter_still_down_when_ctrl_goes_down_stays_hidden() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    assert_eq!(board.send_at(C, Press, 0), None);
    assert_eq!(board.send_at(CTRL, Press, 100), None);
    assert_eq!(board.send_at(C, Repeat, 2_000), None);
}

#[test]
fn a_chord_key_still_down_when_ctrl_goes_up_stops_repeating() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.send_at(CTRL, Press, 0);
    assert!(board.send_at(C, Press, 10).is_some());
    board.send_at(CTRL, Release, 100);
    assert_eq!(board.send_at(C, Repeat, 2_000), None);
}

#[test]
fn a_modifier_held_since_before_the_recording_counts() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    assert_eq!(board.send(CTRL, AlreadyDown), None);
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    board.send(CTRL, Release);
    board.assert_typing_is_hidden();
}

#[test]
fn an_unseen_modifier_hides_rather_than_leaks() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    assert_eq!(board.tap(C), None);
    assert_eq!(board.send(CTRL, Release), None);
    assert_eq!(board.send(SHIFT, Release), None);
    board.assert_typing_is_hidden();
}

#[test]
fn a_typed_key_held_since_before_the_recording_shows_nothing() {
    let mut board = Board::new(KeyDisplay::All, "us");
    assert_eq!(board.send(A, AlreadyDown), None);
    let later = board.now_ms + 5_000;
    assert_eq!(board.send_at(A, Repeat, later), None);
    assert_eq!(board.send(A, Release), None);
}

#[test]
fn one_modifier_down_on_two_keyboards_needs_two_releases() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.send_from(1, CTRL, Press, 1);
    board.send_from(2, CTRL, Press, 2);
    board.send_from(1, CTRL, Release, 3);
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    board.send_from(2, CTRL, Release, 200);
    assert_eq!(board.tap(C), None);
}

#[test]
fn hearing_of_a_modifier_twice_counts_once() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.send(CTRL, AlreadyDown);
    board.send(CTRL, Press);
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    board.send(CTRL, Release);
    board.assert_typing_is_hidden();
    board.send(CTRL, Release);
    assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
}

#[test]
fn changing_the_keymap_or_layout_keeps_modifiers_and_hides_typing() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.send(CTRL, Press);
    board.tracker.set_configured(Some(names("us,ru", "", "")));
    assert_eq!(board.tap(C), None);
    board.tracker.announce(keymap("us,ru", "", ""));
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    let names: Vec<String> = ["English (US)", "Russian"].map(String::from).into();
    board.tracker.set_active_layout(&names, 1);
    assert_eq!(board.tap(C).as_deref(), Some("Ctrl+C"));
    board.send(CTRL, Release);
    board.assert_typing_is_hidden();
    board.tracker.set_active_layout(&names, 0);
    board.assert_typing_is_hidden();
}

#[test]
fn a_layout_switched_by_key_is_followed() {
    let mut board = Board::with(KeyDisplay::All, confirmed("us,ru", "grp:alt_shift_toggle"));
    assert_eq!(board.tap(A).as_deref(), Some("text:a"));
    board.with_held(&[LEFT_ALT], SHIFT);
    assert_eq!(board.tap(A).as_deref(), Some("text:ф"));
}

/// Pressing these holds Ctrl on the compositor's side and nothing on ours, or
/// the other way round.
#[test]
fn letters_stay_hidden_unless_the_compositor_uses_the_configured_layout() {
    let swapped = || keymap("us", "", "ctrl:swapcaps");
    let us = || Some(names("us", "", ""));
    let guesses = [
        ("a US fallback", tracker(None, swapped())),
        ("no announcement", tracker(us(), String::new())),
        ("another config", tracker(us(), swapped())),
        ("unreadable config", tracker(None, keymap("us", "", ""))),
    ];
    for (case, tracker) in guesses {
        let mut board = Board::with(KeyDisplay::Shortcuts, tracker);
        for held in [CTRL, CAPS, SUPER, LEFT_ALT] {
            board.send(held, Press);
            for code in typing_keys() {
                assert_eq!(board.tap(code), None, "{case}: {held} {code}");
            }
            board.send(held, Release);
        }
        let named = board.with_held(&[SUPER], KEY_ENTER);
        assert_eq!(named.as_deref(), Some("Super+Enter"), "{case}");
    }
}

#[test]
fn a_configured_swap_shows_the_right_key_as_ctrl() {
    let mut board = Board::with(KeyDisplay::Shortcuts, confirmed("us", "ctrl:swapcaps"));
    assert_eq!(board.with_held(&[CAPS], C).as_deref(), Some("Ctrl+C"));
    assert_eq!(board.with_held(&[CTRL], C), None);
}

/// Everything in it is a US layout except that `a` holds Ctrl.
fn remapped() -> String {
    let us = keymap("us", "", "");
    let (before, rest) = us.split_once("key <AC01>").expect("the a key");
    let (_, after) = rest.split_once(';').expect("its end");
    let map = format!(
        "{before}key <AC01> {{ [ Control_L ] }};\nmodifier_map Control {{ <AC01> }};{after}"
    );
    assert!(KeyTracker::new().compile_text(map.clone()).is_some());
    map
}

#[test]
fn a_virtual_keymap_is_never_taken_for_the_physical_one() {
    let wtype = r#"xkb_keymap {
        xkb_keycodes "(unnamed)" { minimum = 8; maximum = 40; <K1> = 38; <K2> = 36; };
        xkb_types "(unnamed)" { include "complete" };
        xkb_compatibility "(unnamed)" { include "complete" };
        xkb_symbols "(unnamed)" { key <K1> {[Escape]}; key <K2> {[Return]}; };
    };"#;
    for virtual_keymap in [wtype.to_owned(), remapped()] {
        let us = || Some(names("us", "", ""));
        let mut board = Board::with(KeyDisplay::Shortcuts, tracker(us(), virtual_keymap.clone()));
        assert!(!board.tracker.is_confirmed());
        board.send(A, Press);
        assert_eq!(board.tap(C), None);
        board.send(A, Release);

        // niri goes back to the real one, and later there is another paste.
        board.tracker.announce(keymap("us", "", ""));
        board.tracker.announce(virtual_keymap);
        assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
        board.assert_typing_is_hidden();
        let foreign = ["(unnamed)".to_owned()];
        board.tracker.set_active_layout(&foreign, 0);
        assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
    }
}

#[test]
fn losing_the_session_or_a_keyboard_hides_letter_chords() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.certain = false;
    assert_eq!(board.with_held(&[CTRL], C), None);
    board.certain = true;
    assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
    board.tracker.doubt();
    assert_eq!(board.with_held(&[CTRL], C), None);
    board.tracker.set_configured(Some(names("us", "", "")));
    assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
    board.tracker.lose_session();
    assert_eq!(board.with_held(&[CTRL], C), None);
    assert_eq!(
        board.with_held(&[CTRL], KEY_ENTER).as_deref(),
        Some("Ctrl+Enter")
    );
}

#[test]
fn keypad_digits_never_pass_for_arrows() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "us");
    board.tracker.set_locks(false, false);
    assert_eq!(board.tap(KP1), None);
    assert_eq!(board.with_held(&[CTRL], KP1).as_deref(), Some("Ctrl+End"));
    board.tracker.set_locks(false, true);
    assert_eq!(board.with_held(&[CTRL], KP1).as_deref(), Some("Ctrl+1"));
}

#[test]
fn off_and_the_draw_key_show_nothing() {
    let mut board = Board::new(KeyDisplay::Off, "us");
    assert_eq!(board.with_held(&[CTRL], C), None);
    assert_eq!(board.tap(KEY_ENTER), None);
    let input = KeyInput {
        device: 1,
        code: 183,
        motion: Press,
        at_ns: 0,
    };
    let showing = Showing {
        mode: KeyDisplay::All,
        draw_key: DrawKey::parse("f13").expect("a known key"),
        certain: true,
    };
    assert!(confirmed("us", "").key(input, showing).is_none());
}

#[test]
fn all_shows_typed_text() {
    let mut board = Board::new(KeyDisplay::All, "us");
    assert_eq!(board.tap(A).as_deref(), Some("text:a"));
    assert_eq!(board.with_held(&[SHIFT], A).as_deref(), Some("text:A"));
    assert_eq!(board.tap(SPACE).as_deref(), Some("text: "));
    assert_eq!(board.tap(BACKSPACE).as_deref(), Some("erase"));
    assert_eq!(
        board.with_held(&[CTRL], BACKSPACE).as_deref(),
        Some("Ctrl+Backspace")
    );
    board.tracker.set_locks(true, true);
    assert_eq!(board.tap(A).as_deref(), Some("text:A"));
    assert_eq!(board.tap(KP1).as_deref(), Some("text:1"));
    let mut german = Board::new(KeyDisplay::All, "de");
    assert_eq!(german.with_held(&[RIGHT_ALT], E).as_deref(), Some("text:€"));
}

#[test]
fn dead_keys_compose_in_all_and_stay_hidden_in_shortcuts() {
    let intl = || tracker(Some(names("us", "intl", "")), keymap("us", "intl", ""));
    let mut board = Board::with(KeyDisplay::All, intl());
    let table = xkb::compose::Table::new_from_buffer(
        &board.tracker.context,
        "<dead_acute> <e> : \"é\" eacute\n",
        "C",
        xkb::compose::FORMAT_TEXT_V1,
        xkb::compose::COMPILE_NO_FLAGS,
    )
    .expect("a valid compose table");
    let compose = xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS);
    board.tracker.compose = Some(compose);
    assert_eq!(board.tap(40), None);
    assert_eq!(board.tap(E).as_deref(), Some("text:é"));
    let mut shortcuts = Board::with(KeyDisplay::Shortcuts, intl());
    shortcuts.assert_typing_is_hidden();
}

#[test]
fn repeats_follow_the_compositors_rate_not_the_kernels() {
    let mut board = Board::new(KeyDisplay::All, "us");
    board.tracker.set_repeat(RepeatRate {
        delay_ms: 600,
        per_second: 10,
    });
    assert_eq!(board.send_at(A, Press, 0), Some(("text:a".into(), 1)));
    let typed: u32 = (0..=30)
        .filter_map(|n| board.send_at(A, Repeat, 250 + n * 33))
        .map(|(_, times)| times)
        .sum();
    assert_eq!(typed, 7);
}

#[test]
fn chords_on_other_scripts_use_the_latin_key() {
    let mut board = Board::new(KeyDisplay::Shortcuts, "ru,us");
    assert_eq!(board.with_held(&[CTRL], C).as_deref(), Some("Ctrl+C"));
    let mut only_russian = Board::new(KeyDisplay::Shortcuts, "ru");
    assert_eq!(
        only_russian.with_held(&[CTRL], C).as_deref(),
        Some("Ctrl+С")
    );
    assert_eq!(
        only_russian.with_held(&[CTRL], LEFT_BRACKET).as_deref(),
        Some("Ctrl+Х")
    );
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
