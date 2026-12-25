//! The one keymap keys are read with.
//!
//! It is compiled at the start from the layout niri is configured with, which
//! niri uses for every physical key. Keymaps the compositor announces are not
//! looked at: they are a virtual keyboard's as often as not.
//!
//! Only the plain parts of a keymap are understood. A key counts as Ctrl, Alt,
//! Super or Shift when it is that and nothing else in every layout and at
//! every level; anything cleverer costs the shortcuts it touches.

use std::collections::BTreeMap;

use xkbcommon::xkb::{self, Keycode, Keysym};

use super::settings::Xkb;

/// evdev codes count from 8 below XKB's.
const XKB_OFFSET: u32 = 8;
/// XKB keeps made-up keys here to define its modifiers. The kernel has no
/// keys with these codes.
const MADE_UP: std::ops::RangeInclusive<u16> = 195..=199;
/// The eight real modifiers; the bits above are XKB's own names for them.
const REAL_MODS: u32 = 0xff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Modifier {
    Super,
    Ctrl,
    Alt,
    Shift,
}

impl Modifier {
    const ALL: [Self; 4] = [Self::Super, Self::Ctrl, Self::Alt, Self::Shift];

    fn xkb_name(self) -> &'static str {
        match self {
            Self::Super => xkb::MOD_NAME_LOGO,
            Self::Ctrl => xkb::MOD_NAME_CTRL,
            Self::Alt => xkb::MOD_NAME_ALT,
            Self::Shift => xkb::MOD_NAME_SHIFT,
        }
    }

    fn of(sym: Keysym) -> Option<Self> {
        Some(match sym {
            Keysym::Super_L | Keysym::Super_R => Self::Super,
            Keysym::Control_L | Keysym::Control_R => Self::Ctrl,
            Keysym::Alt_L | Keysym::Alt_R => Self::Alt,
            Keysym::Shift_L | Keysym::Shift_R => Self::Shift,
            _ => return None,
        })
    }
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

pub(super) struct Keymap {
    pub(super) context: xkb::Context,
    pub(super) map: xkb::Keymap,
    modifiers: BTreeMap<u16, Modifier>,
}

impl Keymap {
    pub(super) fn compile(xkb: &Xkb) -> Option<Self> {
        // The environment may not be niri's; `settings` looked at that.
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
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
        let modifiers = plain_modifiers(&map);
        Some(Self {
            context,
            map,
            modifiers,
        })
    }

    pub(super) fn modifier(&self, code: u16) -> Option<Modifier> {
        self.modifiers.get(&code).copied()
    }

    /// Whether the key types something, or starts to, at any level of any
    /// layout.
    pub(super) fn types(&self, code: u16) -> bool {
        syms(&self.map, code).any(types)
    }

    /// The name of a key that types nothing and is the same in every layout.
    pub(super) fn named(&self, code: u16) -> Option<&'static str> {
        let key = keycode(code);
        let mut names = (0..self.map.num_layouts_for_key(key)).map(|layout| {
            let syms = self.map.key_get_syms_by_level(key, layout, 0);
            syms.first().and_then(|sym| name(*sym))
        });
        let first = names.next()??;
        (names.all(|name| name == Some(first)) && !self.types(code)).then_some(first)
    }

    /// The modifiers `held` make for a key, if that is the same in every
    /// layout and whatever the locks are. `None` also when one of them only
    /// picks which character the key types.
    pub(super) fn mods(&self, held: impl Iterator<Item = u16> + Clone, code: u16) -> Option<Mods> {
        let key = keycode(code);
        let lock = |name: &str| bit(&self.map, name);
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
        let typing = types(state.key_get_one_sym(key));
        let held = xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED;
        let active = |name: &str| state.mod_name_is_active(name, held);
        let picks = |name: &str| {
            let index = self.map.mod_get_index(name);
            typing && active(name) && state.mod_index_is_consumed(key, index)
        };
        let picks_a_character = [xkb::MOD_NAME_CTRL, xkb::MOD_NAME_ALT, xkb::MOD_NAME_LOGO]
            .into_iter()
            .any(picks)
            || typing && active(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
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

/// The keys that are one modifier and nothing else, leaving out every
/// modifier that some other key can bring about in a cleverer way.
fn plain_modifiers(map: &xkb::Keymap) -> BTreeMap<u16, Modifier> {
    let mut plain = BTreeMap::new();
    let mut spoiled = 0;
    let last = map.max_keycode().raw().saturating_sub(XKB_OFFSET);
    for code in (1..=last.min(u16::MAX.into()) as u16).filter(|code| !MADE_UP.contains(code)) {
        let mut syms = syms(map, code);
        let first = syms.next();
        let same = syms.all(|sym| Some(sym) == first);
        let effect = Effect::of(map, code);
        match first.filter(|_| same).and_then(Modifier::of) {
            Some(modifier) if effect.only_sets(bit(map, modifier.xkb_name())) => {
                plain.insert(code, modifier);
            }
            _ => spoiled |= effect.any,
        }
    }
    let usable = |modifier: Modifier| spoiled & bit(map, modifier.xkb_name()) == 0;
    let usable: Vec<Modifier> = Modifier::ALL.into_iter().filter(|m| usable(*m)).collect();
    plain.retain(|_, modifier| usable.contains(modifier));
    plain
}

/// What pressing a key does to the modifiers, in every layout and with
/// everything held that its levels tell apart.
struct Effect {
    /// Modifiers it can bring about in any way.
    any: u32,
    /// Those it sets while it is down every time, if it does nothing else.
    always: Option<u32>,
}

impl Effect {
    fn of(map: &xkb::Keymap, code: u16) -> Self {
        let key = keycode(code);
        let mut effect = Self {
            any: 0,
            always: Some(u32::MAX),
        };
        for layout in 0..map.num_layouts() {
            let mut contexts = vec![0];
            for level in 0..map.num_levels_for_key(key, layout) {
                let mut masks = [0; 64];
                let count = map.key_get_mods_for_level(key, layout, level, &mut masks);
                contexts.extend(&masks[..count.min(masks.len())]);
            }
            for held in contexts {
                let mut state = xkb::State::new(map);
                state.update_mask(held, 0, 0, 0, 0, layout);
                let before = parts(&state);
                state.update_key(key, xkb::KeyDirection::Down);
                let down = parts(&state);
                state.update_key(key, xkb::KeyDirection::Up);
                let after = parts(&state);
                let set = down.depressed & !held & REAL_MODS;
                effect.any |= set | down.sticky() | after.sticky();
                // What was held already cannot be seen being set.
                let hidden = held & REAL_MODS;
                let plain = down.sticky() == 0
                    && after.sticky() == 0
                    && down.layout == before.layout
                    && after.layout == before.layout;
                effect.always = effect
                    .always
                    .filter(|always| plain && (*always == u32::MAX || always & !hidden == set));
                if effect.always == Some(u32::MAX) && hidden == 0 {
                    effect.always = Some(set);
                }
            }
        }
        effect
    }

    fn only_sets(&self, modifier: u32) -> bool {
        modifier != 0 && self.always == Some(modifier) && self.any == modifier
    }
}

struct Parts {
    depressed: u32,
    latched: u32,
    locked: u32,
    layout: u32,
}

impl Parts {
    fn sticky(&self) -> u32 {
        (self.latched | self.locked) & REAL_MODS
    }
}

fn parts(state: &xkb::State) -> Parts {
    Parts {
        depressed: state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
        latched: state.serialize_mods(xkb::STATE_MODS_LATCHED),
        locked: state.serialize_mods(xkb::STATE_MODS_LOCKED),
        layout: state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
    }
}

fn bit(map: &xkb::Keymap, name: &str) -> u32 {
    match map.mod_get_index(name) {
        xkb::MOD_INVALID => 0,
        index => 1 << index,
    }
}

/// Everything the key gives, in every layout and level.
fn syms(map: &xkb::Keymap, code: u16) -> impl Iterator<Item = Keysym> {
    let key = keycode(code);
    (0..map.num_layouts_for_key(key)).flat_map(move |layout| {
        (0..map.num_levels_for_key(key, layout)).flat_map(move |level| {
            let syms = map.key_get_syms_by_level(key, layout, level);
            // A level without a symbol is not the same as the others.
            let empty = syms.is_empty().then_some(Keysym::NoSymbol);
            syms.iter().copied().chain(empty)
        })
    })
}

/// Dead keys and Compose type nothing yet, but they are part of typing.
fn types(sym: Keysym) -> bool {
    sym.key_char().is_some_and(|c| !c.is_control())
        || (0xfe50..=0xfe9f).contains(&sym.raw())
        || sym == Keysym::Multi_key
}

pub(super) fn keycode(code: u16) -> Keycode {
    Keycode::new(u32::from(code) + XKB_OFFSET)
}

fn name(sym: Keysym) -> Option<&'static str> {
    const FUNCTION: [&str; 12] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
    ];
    if let Some(index) = sym.raw().checked_sub(Keysym::F1.raw())
        && let Some(name) = FUNCTION.get(index as usize)
    {
        return Some(name);
    }
    Some(match sym {
        Keysym::Return => "Enter",
        Keysym::Escape => "Escape",
        Keysym::Tab => "Tab",
        Keysym::BackSpace => "Backspace",
        Keysym::Delete => "Delete",
        Keysym::Home => "Home",
        Keysym::End => "End",
        Keysym::Page_Up => "PageUp",
        Keysym::Page_Down => "PageDown",
        Keysym::Left => "Left",
        Keysym::Right => "Right",
        Keysym::Up => "Up",
        Keysym::Down => "Down",
        _ => return None,
    })
}
