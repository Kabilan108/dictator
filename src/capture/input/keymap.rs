//! The one keymap keys are read with.
//!
//! It is compiled at the start from the layout niri is configured with, which
//! niri uses for every physical key. Keymaps the compositor announces are not
//! looked at: they are a virtual keyboard's as often as not, and nothing a
//! virtual keyboard types comes through evdev.

use std::collections::BTreeSet;

use xkbcommon::xkb::{self, Keycode, Keysym};

use super::settings::Xkb;

/// evdev codes count from 8 below XKB's.
const XKB_OFFSET: u32 = 8;
const LAST_CODE: u16 = 247;

pub(super) struct Keymap {
    pub(super) context: xkb::Context,
    pub(super) map: xkb::Keymap,
    modifiers: BTreeSet<u16>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Mods {
    pub(super) logo: bool,
    pub(super) ctrl: bool,
    pub(super) alt: bool,
    pub(super) shift: bool,
}

impl Mods {
    /// Whether a key with these is a shortcut rather than typing.
    pub(super) fn make_a_chord(self) -> bool {
        self.logo || self.ctrl || self.alt
    }

    pub(super) fn join(self, key: &str) -> String {
        let mut label = String::new();
        for (held, name) in [
            (self.logo, "Super+"),
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
        ] {
            if held {
                label.push_str(name);
            }
        }
        label + key
    }
}

impl Keymap {
    pub(super) fn compile(xkb: &Xkb) -> Option<Self> {
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        // xkbcommon prints its complaints about a keymap to stderr.
        context.set_log_level(xkb::LogLevel::Critical);
        let map = match &xkb.keymap {
            // xkbcommon reads the first byte whatever the length says.
            Some(text) if text.is_empty() => return None,
            Some(text) => xkb::Keymap::new_from_string(
                &context,
                text.clone(),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            ),
            None if xkb.fields().any(|field| field.contains('\0')) => return None,
            None => xkb::Keymap::new_from_names(
                &context,
                &xkb.rules,
                &xkb.model,
                &xkb.layout,
                &xkb.variant,
                xkb.options.clone(),
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            ),
        }?;
        let modifiers = (1..=LAST_CODE)
            .filter(|&code| only_modifies(&map, code))
            .collect();
        Some(Self {
            context,
            map,
            modifiers,
        })
    }

    /// Whether this key modifies in every layout and types in none.
    pub(super) fn is_modifier(&self, code: u16) -> bool {
        self.modifiers.contains(&code)
    }

    pub(super) fn types_nothing(&self, code: u16) -> bool {
        syms(&self.map, code).all(|sym| sym.key_char().is_none_or(char::is_control))
    }

    /// The modifiers `held`, in the order they went down, make for a key, if
    /// that is the same in every layout and whatever the locks are. `None`
    /// also when one of them only picks which character the key types.
    pub(super) fn mods(&self, held: impl Iterator<Item = u16> + Clone, code: u16) -> Option<Mods> {
        let key = keycode(code);
        let lock = |name: &str| match self.map.mod_get_index(name) {
            xkb::MOD_INVALID => 0,
            index => 1 << index,
        };
        let (caps, num) = (lock(xkb::MOD_NAME_CAPS), lock(xkb::MOD_NAME_NUM));
        let mut readings = (0..self.map.num_layouts())
            .flat_map(|layout| [0, caps, num, caps | num].map(|locks| (layout, locks)))
            .map(|(layout, locks)| {
                let mut state = xkb::State::new(&self.map);
                state.update_mask(0, 0, locks, 0, 0, layout);
                for code in held.clone() {
                    state.update_key(keycode(code), xkb::KeyDirection::Down);
                }
                self.active(&state, key)
            });
        let first = readings.next()??;
        readings
            .all(|reading| reading == Some(first))
            .then_some(first)
    }

    pub(super) fn active(&self, state: &xkb::State, key: Keycode) -> Option<Mods> {
        let types = state
            .key_get_one_sym(key)
            .key_char()
            .is_some_and(|c| !c.is_control());
        let held = xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED;
        let active = |name: &str| state.mod_name_is_active(name, held);
        let consumed = |name: &str| {
            let index = self.map.mod_get_index(name);
            types && active(name) && state.mod_index_is_consumed(key, index)
        };
        let picks_a_character = [xkb::MOD_NAME_CTRL, xkb::MOD_NAME_ALT, xkb::MOD_NAME_LOGO]
            .into_iter()
            .any(consumed)
            || types && active(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
        (!picks_a_character).then(|| Mods {
            logo: active(xkb::MOD_NAME_LOGO),
            ctrl: active(xkb::MOD_NAME_CTRL),
            alt: active(xkb::MOD_NAME_ALT),
            shift: active(xkb::MOD_NAME_SHIFT),
        })
    }

    /// The key's own name in a chord: its unshifted character in `layout`, or
    /// in the first Latin one, as apps match shortcuts.
    pub(super) fn chord_key(&self, code: u16, layout: u32) -> Option<String> {
        let key = keycode(code);
        let layouts = self.map.num_layouts_for_key(key);
        let active = if layout < layouts { layout } else { 0 };
        let base = |layout| {
            let syms = self.map.key_get_syms_by_level(key, layout, 0);
            let sym = syms.first()?;
            sym.key_char().filter(|c| !c.is_control())
        };
        let latin = std::iter::once(active)
            .chain(0..layouts)
            .filter_map(base)
            .find(char::is_ascii);
        match latin.or_else(|| base(active))? {
            ' ' => Some("Space".into()),
            c => Some(c.to_uppercase().collect()),
        }
    }
}

fn only_modifies(map: &xkb::Keymap, code: u16) -> bool {
    let mut syms = syms(map, code).peekable();
    syms.peek().is_some() && syms.all(Keysym::is_modifier_key)
}

/// Everything the key gives, in every layout and level.
fn syms(map: &xkb::Keymap, code: u16) -> impl Iterator<Item = Keysym> {
    let key = keycode(code);
    (0..map.num_layouts_for_key(key)).flat_map(move |layout| {
        (0..map.num_levels_for_key(key, layout))
            .flat_map(move |level| map.key_get_syms_by_level(key, layout, level).to_vec())
    })
}

pub(super) fn keycode(code: u16) -> Keycode {
    Keycode::new(u32::from(code) + XKB_OFFSET)
}

/// Keys by where they are: these type nothing on any keyboard. Any other key
/// counts as typing.
pub(super) fn named_key(code: u16) -> Option<&'static str> {
    Some(match code {
        1 => "Escape",
        14 => "Backspace",
        15 => "Tab",
        28 => "Enter",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        87 => "F11",
        88 => "F12",
        102 => "Home",
        103 => "Up",
        104 => "PageUp",
        105 => "Left",
        106 => "Right",
        107 => "End",
        108 => "Down",
        109 => "PageDown",
        111 => "Delete",
        _ => return None,
    })
}
