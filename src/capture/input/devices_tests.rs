use std::os::fd::FromRawFd;

use super::super::cursor::Signal;
use super::*;

const CTRL: u16 = 29;
const A: u16 = 30;

fn raw(kind: u16, code: u16, value: i32) -> RawInput {
    RawInput {
        kind,
        code,
        value,
        at_ns: 5_000,
    }
}

fn scope(keys: KeyDisplay) -> Scope {
    Scope {
        keys: KeyGate::new(keys),
        draw_key: DrawKey::default(),
        ..Scope::default()
    }
}

fn shortcuts() -> Decoder {
    Decoder {
        standing: Standing::Counts,
        scope: scope(KeyDisplay::Shortcuts),
        ..Decoder::default()
    }
}

fn told(batch: &mut Batch) -> Vec<String> {
    let inputs = batch.inputs.drain(..);
    inputs
        .map(|input| match input {
            Input::Key(KeyInput { code, motion, .. }) => {
                let motion = match motion {
                    Motion::Press => "down",
                    Motion::Repeat => "repeat",
                    Motion::Release => "up",
                };
                format!("{motion} {code}")
            }
            Input::AnotherKey { types, .. } => format!("another key {types}"),
            Input::Button {
                button, pressed, ..
            } => format!("{button:?} {pressed}"),
            // Adding zero turns -0 into 0.
            Input::Wheel { dx, dy, .. } => format!("wheel {} {}", dx + 0.0, dy + 0.0),
            Input::Lost { .. } => "lost".into(),
            Input::Locks { .. } => "locks".into(),
        })
        .collect()
}

fn run(mut decoder: Decoder, events: &[RawInput]) -> Vec<String> {
    let mut batch = Batch::default();
    for &event in events {
        decoder.decode(event, &mut batch);
    }
    told(&mut batch)
}

#[test]
fn keys_buttons_and_wheel_are_told_apart() {
    let events = [
        raw(EV_KEY, A, 1),
        raw(EV_KEY, A, 2),
        raw(EV_KEY, A, 0),
        raw(EV_KEY, BTN_RIGHT, 1),
        raw(EV_KEY, 0x14a, 1),
        raw(EV_REL, 0, 40),
        raw(EV_REL, REL_WHEEL, -1),
        raw(EV_REL, REL_HWHEEL, 1),
    ];
    let expected = [
        "down 30",
        "repeat 30",
        "up 30",
        "Right true",
        "wheel 0 1",
        "wheel 1 0",
    ];
    assert_eq!(run(shortcuts(), &events), expected);
}

#[test]
fn a_keyboard_that_does_not_count_can_only_end_keys() {
    let events = [
        raw(EV_KEY, CTRL, 1),
        raw(EV_KEY, CTRL, 2),
        raw(EV_KEY, CTRL, 0),
        raw(EV_KEY, BTN_LEFT, 1),
    ];
    let decoder = |keys| Decoder {
        standing: Standing::OnlyEnds,
        scope: scope(keys),
        ..Decoder::default()
    };
    let shown = run(decoder(KeyDisplay::Shortcuts), &events);
    assert_eq!(shown, ["up 29", "Left true"]);
    assert_eq!(run(decoder(KeyDisplay::Off), &events), ["Left true"]);
}

#[test]
fn with_keys_off_only_the_draw_key_gets_past_the_decoder() {
    let events = [
        raw(EV_KEY, A, 1),
        raw(EV_KEY, A, 2),
        raw(EV_KEY, A, 0),
        raw(EV_KEY, CTRL, 1),
        raw(EV_KEY, DrawKey::default().0, 1),
        raw(EV_KEY, BTN_LEFT, 1),
    ];
    let off = Decoder {
        standing: Standing::Counts,
        scope: scope(KeyDisplay::Off),
        ..Decoder::default()
    };
    let expected = [
        "another key true",
        "another key false",
        "down 97",
        "Left true",
    ];
    assert_eq!(run(off, &events), expected);
}

#[test]
fn a_decoder_follows_a_change_of_what_is_shown_from_the_next_event_on() {
    let mode = KeyGate::new(KeyDisplay::Shortcuts);
    let mut decoder = shortcuts();
    decoder.scope.keys = mode.clone();
    let mut batch = Batch::default();
    let mut hear = |code, value| {
        decoder.decode(raw(EV_KEY, code, value), &mut batch);
        told(&mut batch)
    };
    let draw = DrawKey::default().0;
    assert_eq!(hear(draw, 1), ["down 97"]);
    assert_eq!(hear(CTRL, 1), ["down 29"]);
    mode.change(KeyDisplay::Off, 0);
    assert_eq!(hear(A, 1), ["another key true"]);
    assert!(hear(A, 0).is_empty() && hear(CTRL, 0).is_empty());
    assert_eq!(hear(draw, 0), ["up 97"], "the draw key is always heard");
    mode.change(KeyDisplay::Shortcuts, 0);
    assert_eq!(hear(A, 1), ["down 30"]);
    // Asked for and not made yet.
    mode.close();
    assert_eq!(hear(A, 1), ["another key true"]);
}

#[test]
fn a_mouse_that_can_type_still_follows_niris_mouse_settings() {
    let events = [raw(EV_KEY, BTN_RIGHT, 1), raw(EV_REL, REL_WHEEL, -1)];
    let run_with = |mouse| {
        let mut decoder = shortcuts();
        decoder.scope.mouse = mouse;
        run(decoder, &events)
    };
    let swapped = MouseSettings {
        left_handed: true,
        natural_scroll: true,
        ..MouseSettings::default()
    };
    assert_eq!(run_with(swapped), ["Left true", "wheel 0 -1"]);
    let off = MouseSettings {
        off: true,
        ..MouseSettings::default()
    };
    assert!(run_with(off).is_empty());
}

#[test]
fn a_fine_wheel_is_not_counted_twice() {
    let decoder = Decoder {
        fine_wheel: (false, true),
        ..shortcuts()
    };
    let events = [
        raw(EV_REL, REL_WHEEL_HI_RES, 60),
        raw(EV_REL, REL_WHEEL_HI_RES, 60),
        raw(EV_REL, REL_WHEEL, 1),
    ];
    assert_eq!(run(decoder, &events), ["wheel 0 -0.5", "wheel 0 -0.5"]);
}

#[test]
fn lost_events_are_reported_and_the_broken_packet_skipped() {
    let events = [
        raw(EV_SYN, SYN_DROPPED, 0),
        raw(EV_KEY, A, 1),
        raw(EV_SYN, SYN_REPORT, 0),
        raw(EV_KEY, CTRL, 1),
    ];
    assert_eq!(run(shortcuts(), &events), ["lost", "down 29"]);
}

fn physical() -> Identity {
    Identity {
        seat: "seat0".into(),
        has_keys: true,
        keyboard: true,
        ..Identity::default()
    }
}

fn keyd() -> Identity {
    Identity {
        is_virtual: true,
        keyd: true,
        ..physical()
    }
}

#[test]
fn keys_count_from_physical_keyboards_and_one_keyd() {
    let standing = |identity: Identity, keyds| identity.standing(keyds, false);
    assert_eq!(standing(physical(), 0), Standing::Counts);
    assert_eq!(standing(physical(), 1), Standing::Counts);
    assert_eq!(standing(keyd(), 1), Standing::Counts);
    assert_eq!(standing(keyd(), 2), Standing::OnlyEnds);
    let other_virtual = Identity {
        keyd: false,
        ..keyd()
    };
    assert_eq!(standing(other_virtual.clone(), 1), Standing::OnlyEnds);
    assert_eq!(other_virtual.standing(0, true), Standing::Counts);
    // A mouse or a power button with a few keys.
    let buttons = Identity {
        keyboard: false,
        ..physical()
    };
    assert_eq!(standing(buttons, 0), Standing::OnlyEnds);
}

fn piped(identity: Identity) -> (Device, File) {
    let mut ends = [0; 2];
    // SAFETY: `ends` holds two descriptors, owned from here on.
    let (file, writer) = unsafe {
        assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK), 0);
        (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
    };
    let device = Device {
        node: PathBuf::new(),
        identity,
        file,
        state: None,
        decoder: Decoder {
            scope: scope(KeyDisplay::Shortcuts),
            ..Decoder::default()
        },
        kinds: Kinds::default(),
    };
    (device, writer)
}

fn standings(devices: &Devices) -> Vec<Standing> {
    let open = devices.open.iter();
    open.map(|device| device.decoder.standing).collect()
}

/// keyd starting, a second claim, and one of the two leaving: each time what
/// is down is forgotten.
#[test]
fn a_second_keyd_ends_the_trust_in_both_until_one_leaves() {
    use Standing::{Counts, OnlyEnds};
    let mut devices = Devices::new("seat0".into(), scope(KeyDisplay::Shortcuts), false);
    let mut batch = Batch::default();
    let mut writers = Vec::new();
    let expected: [(Identity, &[Standing]); 3] = [
        (physical(), &[Counts]),
        (keyd(), &[Counts, Counts]),
        (keyd(), &[Counts, OnlyEnds, OnlyEnds]),
    ];
    for (identity, expected) in expected {
        let (device, writer) = piped(identity);
        devices.open.push(device);
        writers.push(writer);
        devices.judge(&mut batch);
        assert_eq!(standings(&devices), expected);
        assert!(told(&mut batch).contains(&"lost".to_owned()));
    }
    writers.pop();
    let timeout = Some(Duration::from_secs(5));
    assert!(devices.wait(-1, -1, timeout, &mut batch).is_some());
    assert_eq!(standings(&devices), [Counts, Counts]);
    assert!(told(&mut batch).contains(&"lost".to_owned()));
}

/// niri may hear a keyboard that fails to open here, unless it is gone.
#[test]
fn a_keyboard_that_cannot_be_read_is_noticed_beside_one_that_can() {
    let buttons = Identity {
        has_keys: false,
        keyboard: false,
        ..physical()
    };
    let elsewhere = Identity {
        seat: "seat1".into(),
        ..physical()
    };
    let cases = [
        // Opens, but is no input device: its clock cannot be set either.
        ("/dev/null", physical(), true),
        ("/dev/null", buttons, false),
        ("/dev/null", elsewhere, false),
        ("/dev/input/gone", physical(), false),
    ];
    for (node, identity, noticed) in cases {
        let mut devices = Devices::new("seat0".into(), scope(KeyDisplay::Shortcuts), false);
        let mut batch = Batch::default();
        devices.add_node(Path::new(node), identity, &mut batch);
        // Alone it does no harm: no press comes from anywhere.
        assert!(!devices.unseen());
        let (device, _writer) = piped(keyd());
        devices.open.push(device);
        devices.judge(&mut batch);
        devices.wait(-1, -1, Some(Duration::ZERO), &mut batch);
        assert_eq!(batch.unseen, noticed, "{node}");
    }
    let mut devices = Devices::new("seat0".into(), scope(KeyDisplay::Shortcuts), false);
    let (device, _writer) = piped(physical());
    devices.open.push(device);
    devices.judge(&mut Batch::default());
    devices.all_told = false;
    assert!(devices.unseen());
}

#[test]
fn a_wait_ends_with_a_time_nothing_is_missing_before() {
    let mut devices = Devices::new("seat0".into(), scope(KeyDisplay::Shortcuts), false);
    let mut batch = Batch::default();
    let before = monotonic_ns();
    let looked = devices.wait(-1, -1, Some(Duration::ZERO), &mut batch);
    assert!(looked.is_some_and(|looked| looked >= before));
    let (stop, wake) = (Signal::new(), Signal::new());
    wake.send();
    // Would hang if nobody listened to the wake.
    let looked = devices.wait(stop.raw(), wake.raw(), None, &mut batch);
    assert!(looked.is_some());
    stop.send();
    assert_eq!(devices.wait(stop.raw(), -1, None, &mut batch), None);
}

#[test]
fn a_keyboard_that_only_types_for_programs_neither_counts_nor_warns() {
    let virtual_keyboard = Identity {
        is_virtual: true,
        ..physical()
    };
    let ydotool = Identity {
        injects: true,
        ..virtual_keyboard.clone()
    };
    for (beside, warns) in [(ydotool, false), (virtual_keyboard, true)] {
        let mut devices = Devices::new("seat0".into(), scope(KeyDisplay::Shortcuts), false);
        let mut writers = Vec::new();
        for identity in [physical(), beside] {
            let (device, writer) = piped(identity);
            devices.open.push(device);
            writers.push(writer);
        }
        devices.judge(&mut Batch::default());
        assert_eq!(standings(&devices), [Standing::Counts, Standing::OnlyEnds]);
        assert_eq!(devices.warning().is_some(), warns);
    }
}

#[test]
fn what_is_missing_is_said_with_its_reason() {
    assert_eq!(missing(true, false, true, false), None);
    assert_eq!(missing(true, false, false, false), None);
    let says = |keyboard, doubtful, pointer, denied, words: &str| {
        let warning = missing(keyboard, doubtful, pointer, denied).unwrap();
        assert!(warning.contains(words), "{warning}");
    };
    says(false, false, false, true, "\"input\" group");
    says(true, false, false, true, "no clicks");
    says(false, true, true, false, "not keyd's");
    // The remapper has the physical one to itself, which does not show here.
    says(true, true, true, false, "not keyd's");
    says(false, false, false, false, "Found no keyboard");
}
