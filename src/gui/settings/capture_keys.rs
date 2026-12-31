//! Fields that wait for the key to use: press one, then the key.
//!
//! They read physical keys, because those come for a modifier pressed on its
//! own too, and before any shortcut or focus change can take them.

use rune::{El, PhysicalInput, PhysicalKeyCode, col, row, text};
use rune_kit::ButtonVariant;

use crate::capture::config::CaptureSettings;
use crate::capture::drawing_keys::DrawingKeys;
use crate::capture::input::DrawKey;

use super::super::Ui;
use super::super::controls::{self, Paint, ROW_PX, Tone};

/// The drawing keys' names in the settings, and what they are called here.
const DRAWING: [(&str, &str); 11] = [
    ("pen", "Pen"),
    ("pin", "Numbered pin"),
    ("arrow", "Arrow"),
    ("rectangle", "Rectangle"),
    ("undo", "Undo"),
    ("clear", "Clear"),
    ("red", "Red"),
    ("yellow", "Yellow"),
    ("green", "Green"),
    ("blue", "Blue"),
    ("white", "White"),
];
const FIELD_H: f32 = 28.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    Draw,
    /// By its name in the settings.
    Drawing(&'static str),
}

/// Which field waits for a key, if any.
#[derive(Default)]
pub(super) struct Listening {
    slot: Option<Slot>,
    /// Where the last key was refused, and why.
    refused: Option<(Slot, String)>,
    /// Its repeats and its release are still to come and mean nothing.
    done: Option<PhysicalKeyCode>,
}

impl Listening {
    pub(super) fn begin(&mut self, slot: Slot) {
        self.slot = Some(slot);
        self.refused = None;
    }

    fn end(&mut self) {
        self.slot = None;
        self.refused = None;
    }
}

fn title_of(name: &str) -> &'static str {
    let known = DRAWING.iter().find(|(known, _)| *known == name);
    known.map_or("something else", |(_, title)| title)
}

/// The draw key's name in the settings.
fn draw_key(key: PhysicalKeyCode) -> Option<&'static str> {
    use PhysicalKeyCode as K;
    Some(match key {
        K::ControlLeft => "leftctrl",
        K::ControlRight => "rightctrl",
        K::ShiftLeft => "leftshift",
        K::ShiftRight => "rightshift",
        K::AltLeft => "leftalt",
        K::AltRight => "rightalt",
        K::SuperLeft => "leftmeta",
        K::SuperRight => "rightmeta",
        K::ContextMenu => "compose",
        K::CapsLock => "capslock",
        K::ScrollLock => "scrolllock",
        K::Pause => "pause",
        K::Insert => "insert",
        K::PrintScreen => "sysrq",
        K::F1 => "f1",
        K::F2 => "f2",
        K::F3 => "f3",
        K::F4 => "f4",
        K::F5 => "f5",
        K::F6 => "f6",
        K::F7 => "f7",
        K::F8 => "f8",
        K::F9 => "f9",
        K::F10 => "f10",
        K::F11 => "f11",
        K::F12 => "f12",
        K::F13 => "f13",
        K::F14 => "f14",
        K::F15 => "f15",
        K::F16 => "f16",
        K::F17 => "f17",
        K::F18 => "f18",
        K::F19 => "f19",
        K::F20 => "f20",
        K::F21 => "f21",
        K::F22 => "f22",
        K::F23 => "f23",
        K::F24 => "f24",
        _ => return None,
    })
}

/// The letter or digit a key types, or has on a US keyboard where it types
/// something else, as the overlay reads it.
fn drawing_key(key: PhysicalKeyCode, typed: Option<&str>) -> Option<char> {
    use PhysicalKeyCode as K;
    const US: [(PhysicalKeyCode, char); 36] = [
        (K::KeyA, 'a'),
        (K::KeyB, 'b'),
        (K::KeyC, 'c'),
        (K::KeyD, 'd'),
        (K::KeyE, 'e'),
        (K::KeyF, 'f'),
        (K::KeyG, 'g'),
        (K::KeyH, 'h'),
        (K::KeyI, 'i'),
        (K::KeyJ, 'j'),
        (K::KeyK, 'k'),
        (K::KeyL, 'l'),
        (K::KeyM, 'm'),
        (K::KeyN, 'n'),
        (K::KeyO, 'o'),
        (K::KeyP, 'p'),
        (K::KeyQ, 'q'),
        (K::KeyR, 'r'),
        (K::KeyS, 's'),
        (K::KeyT, 't'),
        (K::KeyU, 'u'),
        (K::KeyV, 'v'),
        (K::KeyW, 'w'),
        (K::KeyX, 'x'),
        (K::KeyY, 'y'),
        (K::KeyZ, 'z'),
        (K::Digit0, '0'),
        (K::Digit1, '1'),
        (K::Digit2, '2'),
        (K::Digit3, '3'),
        (K::Digit4, '4'),
        (K::Digit5, '5'),
        (K::Digit6, '6'),
        (K::Digit7, '7'),
        (K::Digit8, '8'),
        (K::Digit9, '9'),
    ];
    let mut chars = typed.unwrap_or_default().chars();
    let typed = chars.next().filter(|_| chars.next().is_none());
    typed
        .filter(char::is_ascii_alphanumeric)
        .map(|key| key.to_ascii_lowercase())
        .or_else(|| US.iter().find(|(us, _)| *us == key).map(|(_, key)| *key))
}

fn is_modifier(key: PhysicalKeyCode) -> bool {
    draw_key(key).is_some_and(|name| {
        ["ctrl", "shift", "alt", "meta"]
            .iter()
            .any(|modifier| name.ends_with(modifier))
    })
}

impl Ui {
    /// Whether the event was for the field.
    fn hear_key(&mut self, slot: Slot, event: &PhysicalInput) -> bool {
        let listens = self.capture.listening.slot == Some(slot);
        let PhysicalInput::Key {
            key,
            pressed,
            repeat,
            text,
            ..
        } = event
        else {
            if matches!(event, PhysicalInput::FocusLost) && listens {
                self.capture.listening.end();
            }
            return false;
        };
        if self.capture.listening.done == Some(*key) && (!pressed || *repeat) {
            if !pressed {
                self.capture.listening.done = None;
            }
            return true;
        }
        if !listens || *key == PhysicalKeyCode::Tab {
            return false;
        }
        if *pressed && !repeat {
            self.capture.listening.done = Some(*key);
            if *key == PhysicalKeyCode::Escape {
                self.capture.listening.end();
            } else if let Err(why) = self.take_key(slot, *key, text.as_deref()) {
                self.capture.listening.refused = Some((slot, why));
            }
        }
        true
    }

    /// Stops waiting for a key and stores the change, or goes on waiting while
    /// the last one is still being stored.
    fn store_key(&mut self, change: impl FnOnce(&mut CaptureSettings)) -> Result<(), String> {
        if self.capture.pending > 0 {
            return Err("The last change is still being saved. Press the key again".into());
        }
        self.capture.listening.end();
        self.save_capture(|wanted| {
            change(wanted);
            Ok(())
        });
        Ok(())
    }

    fn take_key(
        &mut self,
        slot: Slot,
        key: PhysicalKeyCode,
        typed: Option<&str>,
    ) -> Result<(), String> {
        match slot {
            Slot::Draw => {
                let name = draw_key(key).ok_or(
                    "That key cannot draw. Use one that types nothing, such as Alt, Ctrl or F13",
                )?;
                self.store_key(|wanted| wanted.draw_key = name.to_string())?;
            }
            // Held for the letter that follows.
            Slot::Drawing(_) if is_modifier(key) => {}
            Slot::Drawing(name) => {
                let key = drawing_key(key, typed).ok_or("Use a letter or a digit")?;
                let keys = self.capture.settings().drawing_keys;
                let taker = keys
                    .all()
                    .into_iter()
                    .find(|(other, _, used)| *used == key && *other != name);
                if let Some((taker, ..)) = taker {
                    let key = key.to_ascii_uppercase();
                    return Err(format!("{key} is the key for {}", title_of(taker)));
                }
                self.store_key(|wanted| wanted.drawing_keys.set(name, key))?;
            }
        }
        Ok(())
    }
}

fn field(ui: &Ui, p: Paint, slot: Slot, what: &str, shown: String) -> El {
    let listens = ui.capture.listening.slot == Some(slot);
    // Not while a change is being stored too: that would take the focus away.
    let ready = ui.capture.loaded.is_some();
    let (label, ink, edge) = if listens {
        ("Press a key".to_string(), p.accent(), p.accent())
    } else if ready {
        (shown.clone(), p.text(), p.k.c.border_muted)
    } else {
        (shown.clone(), p.faint(), p.k.c.border_muted)
    };
    let field = row()
        .key("key")
        .role("button")
        .label(format!("{what}: {shown}"))
        .h(FIELD_H)
        .min_w(FIELD_H)
        .px(8.0)
        .center()
        .radius(p.k.radius.md)
        .fill(p.k.c.layer_02)
        .border(p.hair, edge)
        .focusable(ready)
        .disabled(!ready)
        .child(text(label).font(p.k.ty.small_medium).color(ink));
    if !ready {
        return field;
    }
    field
        .hover(p.k.c.hover)
        .on_press(move |ui: &mut Ui| ui.capture.listening.begin(slot))
        .on_physical_input(move |ui: &mut Ui, event, _| ui.hear_key(slot, event))
}

fn refusal(ui: &Ui, p: Paint, wanted: impl Fn(Slot) -> bool) -> Option<El> {
    let (_, why) = ui
        .capture
        .listening
        .refused
        .as_ref()
        .filter(|(slot, _)| wanted(*slot))?;
    Some(controls::note(p, "refused", why, Tone::Bad))
}

pub(super) fn draw_key_row(ui: &Ui, p: Paint) -> El {
    let stored = ui.capture.settings().draw_key;
    let shown = DrawKey::parse(&stored).map_or(stored, DrawKey::label);
    let row = controls::setting_row(
        p,
        "row",
        "Draw key",
        Some("Hold it and move the pointer to draw on the screen, or tap it to keep the pen on"),
        field(ui, p, Slot::Draw, "Draw key", shown),
    );
    let refused = refusal(ui, p, |slot| slot == Slot::Draw);
    col()
        .key("capture-draw-key")
        .child(row)
        .children(refused.map(|note| note.px(ROW_PX).pb(10.0)))
}

pub(super) fn drawing_keys_row(ui: &Ui, p: Paint) -> El {
    let keys = ui.capture.settings().drawing_keys;
    let fields = keys.all().into_iter().map(|(name, _, key)| {
        let title = title_of(name);
        let shown = key.to_ascii_uppercase().to_string();
        row()
            .key(format!("capture-key-{name}"))
            .w(148.0)
            .h(FIELD_H)
            .gap(8.0)
            .center_y()
            .child(field(ui, p, Slot::Drawing(name), title, shown))
            .child(text(title).font(p.k.ty.small).color(p.muted()).truncate())
    });
    let usual = (keys != DrawingKeys::default()).then(|| {
        rune_kit::Button::new("Use the usual keys")
            .variant(ButtonVariant::Neutral)
            .control_size(rune_kit::ControlSize::Small)
            .disabled(ui.capture.pending > 0)
            .on_press(|ui: &mut Ui| {
                ui.capture.listening.end();
                ui.save_capture(|wanted| {
                    wanted.drawing_keys = DrawingKeys::default();
                    Ok(())
                });
            })
            .build(p.k)
            .key("usual-keys")
    });
    let head = controls::setting_row(
        p,
        "head",
        "Drawing keys",
        Some("What a key does while you draw. Escape always puts the pen away"),
        row().children(usual),
    );
    col()
        .key("capture-drawing-keys")
        .child(head)
        .child(
            row()
                .key("fields")
                .px(ROW_PX)
                .pb(12.0)
                .flex_wrap()
                .gaps(8.0, 8.0)
                .children(fields),
        )
        .children(refusal(ui, p, |slot| slot != Slot::Draw).map(|note| note.px(ROW_PX).pb(12.0)))
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    use super::*;

    fn pane() -> Runtime<Ui> {
        let mut ui = Ui::new(true);
        ui.set_pane(crate::gui::Pane::Settings);
        ui.settle();
        let view = crate::gui::view;
        let mut runtime = Runtime::new(ui, view, (900.0, 4_000.0), Env::new(true, 1.0));
        runtime.on_key = Some(crate::gui::on_key);
        runtime.frame(0.0);
        runtime
    }

    /// Until what moves, appears or leaves is done with that.
    fn rest(runtime: &mut Runtime<Ui>) {
        for _ in 0..30 {
            runtime.frame(0.016);
        }
    }

    fn click(runtime: &mut Runtime<Ui>, key: &str) {
        rest(runtime);
        let (x, y) = runtime.find(key).unwrap();
        runtime.pointer_move(x, y);
        runtime.frame(0.016);
        runtime.pointer_down(x, y);
        runtime.frame(0.016);
        runtime.pointer_up(x, y);
        runtime.frame(0.016);
    }

    fn listen(runtime: &mut Runtime<Ui>, row: &str) {
        click(runtime, &format!("{row}/key"));
    }

    /// A key as it comes from the window: pressed, repeated and let go.
    fn press(runtime: &mut Runtime<Ui>, key: PhysicalKeyCode, typed: Option<&str>) {
        for (pressed, repeat) in [(true, false), (true, true), (false, false)] {
            let physical = PhysicalInput::Key {
                key,
                mods: Mods::NONE,
                pressed,
                repeat,
                text: typed.filter(|_| pressed).map(str::to_owned),
                consumed_mods: Mods::NONE,
            };
            match typed.filter(|_| pressed) {
                Some(typed) => {
                    let logical = KeyEvent {
                        key: Key::Text(typed.to_owned()),
                        mods: Mods::NONE,
                    };
                    runtime.physical_key_input(physical, logical, typed.chars().next());
                }
                None => {
                    runtime.physical_input(physical);
                }
            }
            runtime.frame(0.016);
        }
        runtime.update(|ui, _| ui.settle());
        runtime.frame(0.016);
    }

    #[test]
    fn a_modifier_pressed_alone_becomes_the_draw_key() {
        let mut runtime = pane();
        assert_eq!(runtime.state.capture.settings().draw_key, "leftalt");
        press(&mut runtime, PhysicalKeyCode::ControlRight, None);
        assert_eq!(
            runtime.state.capture.settings().draw_key,
            "leftalt",
            "nobody was asked for a key"
        );
        for (key, name) in [
            (PhysicalKeyCode::ControlRight, "rightctrl"),
            (PhysicalKeyCode::AltLeft, "leftalt"),
            (PhysicalKeyCode::F13, "f13"),
        ] {
            listen(&mut runtime, "capture-draw-key/row");
            press(&mut runtime, key, None);
            assert_eq!(runtime.state.capture.settings().draw_key, name);
            assert_eq!(runtime.state.capture.listening.slot, None);
        }
    }

    #[test]
    fn a_key_that_types_cannot_draw_and_the_field_keeps_waiting() {
        let mut runtime = pane();
        listen(&mut runtime, "capture-draw-key/row");
        press(&mut runtime, PhysicalKeyCode::KeyQ, Some("q"));
        let (slot, why) = runtime.state.capture.listening.refused.clone().unwrap();
        assert!(slot == Slot::Draw && why.contains("cannot draw"), "{why}");
        press(&mut runtime, PhysicalKeyCode::Escape, None);
        assert_eq!(runtime.state.capture.listening.slot, None);
        assert_eq!(runtime.state.capture.settings().draw_key, "leftalt");
    }

    #[test]
    fn a_drawing_key_is_taken_changed_and_put_back() {
        let mut runtime = pane();
        let keys = |runtime: &Runtime<Ui>| runtime.state.capture.settings().drawing_keys;
        listen(&mut runtime, "capture-key-pen");
        press(&mut runtime, PhysicalKeyCode::KeyW, Some("w"));
        let (_, why) = runtime.state.capture.listening.refused.clone().unwrap();
        assert_eq!(why, "W is the key for Numbered pin");
        press(&mut runtime, PhysicalKeyCode::Space, Some(" "));
        let (_, why) = runtime.state.capture.listening.refused.clone().unwrap();
        assert_eq!(why, "Use a letter or a digit");
        assert_eq!(keys(&runtime), DrawingKeys::default());

        press(&mut runtime, PhysicalKeyCode::ShiftLeft, None);
        press(&mut runtime, PhysicalKeyCode::KeyX, Some("X"));
        assert_eq!(keys(&runtime).pen, 'x');
        // Digits are in the shifted row of a French keyboard.
        listen(&mut runtime, "capture-key-red");
        press(&mut runtime, PhysicalKeyCode::Digit9, Some("ç"));
        assert_eq!(keys(&runtime).red, '9');

        let usual = "capture-drawing-keys/head/usual-keys";
        click(&mut runtime, usual);
        runtime.update(|ui, _| ui.settle());
        assert_eq!(keys(&runtime), DrawingKeys::default());
        rest(&mut runtime);
        assert_eq!(runtime.find(usual), None);
    }

    #[test]
    fn a_key_pressed_while_another_is_being_saved_is_asked_for_again() {
        let mut runtime = pane();
        for (row, key, typed) in [
            ("capture-draw-key/row", PhysicalKeyCode::F13, None),
            ("capture-key-pen", PhysicalKeyCode::KeyX, Some("x")),
        ] {
            let before = runtime.state.capture.settings();
            listen(&mut runtime, row);
            let slot = runtime.state.capture.listening.slot;
            runtime.state.capture.pending += 1;
            press(&mut runtime, key, typed);
            let (refused, why) = runtime.state.capture.listening.refused.clone().unwrap();
            assert!(why.contains("being saved"), "{why}");
            assert_eq!(Some(refused), slot);
            assert_eq!(runtime.state.capture.listening.slot, slot);

            runtime.state.capture.pending -= 1;
            press(&mut runtime, key, typed);
            assert_eq!(runtime.state.capture.listening.slot, None);
            assert_ne!(runtime.state.capture.settings(), before);
        }
    }

    #[test]
    fn a_field_stops_waiting_when_something_else_is_chosen() {
        let mut runtime = pane();
        listen(&mut runtime, "capture-key-pen");
        listen(&mut runtime, "capture-key-pin");
        assert_eq!(
            runtime.state.capture.listening.slot,
            Some(Slot::Drawing("pin"))
        );
        runtime.physical_input(PhysicalInput::FocusLost);
        runtime.frame(0.016);
        assert_eq!(runtime.state.capture.listening.slot, None);
    }

    #[test]
    fn every_key_offered_here_can_draw_and_every_drawing_key_has_a_title() {
        for key in [
            PhysicalKeyCode::ContextMenu,
            PhysicalKeyCode::PrintScreen,
            PhysicalKeyCode::SuperRight,
            PhysicalKeyCode::F24,
        ] {
            assert!(DrawKey::parse(draw_key(key).unwrap()).is_some());
        }
        let names = DrawingKeys::default().all().map(|(name, ..)| name);
        assert_eq!(names, DRAWING.map(|(name, _)| name));
    }
}
