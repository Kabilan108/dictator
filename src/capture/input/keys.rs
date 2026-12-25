//! Decides what a key press may show.
//!
//! In `Shortcuts` the answer is no unless everything speaks for a shortcut: a
//! modifier that was seen going down, on a keyboard that lost no events since,
//! well before the key, and that nothing let go of until a moment after. A
//! press that fails this leaves nothing behind. Showing too little is a small
//! loss; showing a password is not.
//!
//! Nothing here logs, and the types that hold a key have no `Debug`.

use std::ffi::OsString;

use xkbcommon::xkb::{self, Keycode};

use super::keymap::{Keymap, keycode, named_key};
use super::settings::RepeatRate;

const MS: u64 = 1_000_000;
/// How long a press waits before it is shown, so that everything other
/// keyboards did around then has arrived.
const HOLD_NS: u64 = 30 * MS;
/// Two keyboards' events closer together than this have no certain order.
const CLEAR_NS: u64 = 5 * MS;

/// What a press shows. No `Debug`: it can hold typed text.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum Shown {
    Chord(String),
    Text(String),
    Erase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Motion {
    Press,
    /// The kernel's autorepeat.
    Repeat,
    Release,
}

/// One key event. No `Debug`: it is what was typed.
#[derive(Clone, Copy)]
pub(super) struct KeyInput {
    /// Which keyboard; one that comes back is another.
    pub(super) device: u32,
    pub(super) code: u16,
    pub(super) motion: Motion,
    pub(super) at_ns: u64,
}

/// The physical key that draws, by its evdev name without `KEY_`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawKey(pub(super) u16);

impl Default for DrawKey {
    fn default() -> Self {
        Self(97)
    }
}

impl DrawKey {
    /// `None` for names that are not a modifier, function or other key that
    /// types nothing.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        let name = name.strip_prefix("key_").unwrap_or(&name);
        let code = match name {
            "leftctrl" => 29,
            "rightctrl" => 97,
            "leftshift" => 42,
            "rightshift" => 54,
            "leftalt" => 56,
            "rightalt" => 100,
            "leftmeta" | "leftsuper" => 125,
            "rightmeta" | "rightsuper" => 126,
            "compose" | "menu" => 127,
            "capslock" => 58,
            "scrolllock" => 70,
            "pause" => 119,
            "insert" => 110,
            "sysrq" | "print" => 99,
            _ => match name.strip_prefix('f')?.parse::<u16>().ok()? {
                n @ 1..=10 => 58 + n,
                n @ 11..=12 => 76 + n,
                n @ 13..=24 => 170 + n,
                _ => return None,
            },
        };
        Some(Self(code))
    }
}

/// Something to show once its time to be taken back has passed.
struct Pending {
    at_ns: u64,
    shown: Shown,
    times: u32,
    /// What is left when the modifiers turn out uncertain: a named key's
    /// name, or nothing.
    bare: Option<&'static str>,
}

/// Something to show now.
pub(super) struct Decided {
    pub(super) shown: Shown,
    pub(super) times: u32,
    pub(super) at_ns: u64,
}

pub(super) enum Keys {
    Shortcuts(Shortcuts),
    All(Box<Typing>),
}

impl Keys {
    pub(super) fn input(&mut self, input: KeyInput) {
        match self {
            Self::Shortcuts(keys) => keys.input(input),
            Self::All(keys) => keys.input(input),
        }
    }

    /// A keyboard went away or lost events.
    pub(super) fn lost(&mut self, device: u32, at_ns: u64) {
        match self {
            Self::Shortcuts(keys) => {
                keys.held.retain(|held| held.device != device);
                keys.disturb(at_ns);
            }
            Self::All(keys) => keys.forget(),
        }
    }

    /// Forgets every key, as at a pause: what is down now counts for nothing
    /// until it is pressed again.
    pub(super) fn forget(&mut self) {
        match self {
            Self::Shortcuts(keys) => {
                keys.held.clear();
                keys.pending.clear();
                keys.disturbed_ns = None;
            }
            Self::All(keys) => {
                keys.forget();
                keys.pending.clear();
            }
        }
    }

    /// Follows niri's active layout. A list of another length is a virtual
    /// keyboard's.
    pub(super) fn set_layout(&mut self, count: usize, active: u32) {
        let fits = |keymap: &Keymap| {
            keymap.map.num_layouts() as usize == count && (active as usize) < count
        };
        match self {
            Self::Shortcuts(keys) if keys.keymap.as_ref().is_some_and(fits) => {
                keys.layout = active;
            }
            Self::All(keys) if fits(&keys.keymap) => {
                keys.layout = active;
                keys.apply_layout();
            }
            _ => {}
        }
    }

    fn pending(&mut self) -> &mut Vec<Pending> {
        match self {
            Self::Shortcuts(keys) => &mut keys.pending,
            Self::All(keys) => &mut keys.pending,
        }
    }

    /// When the next press can be decided.
    pub(super) fn next_ns(&mut self) -> Option<u64> {
        let pending = self.pending().iter();
        pending.map(|pending| pending.at_ns + HOLD_NS).min()
    }

    /// What can be shown now that every event up to `looked_ns` has been
    /// handed in.
    pub(super) fn decide(&mut self, looked_ns: u64) -> Vec<Decided> {
        let mut decided: Vec<Decided> = self
            .pending()
            .extract_if(.., |pending| pending.at_ns + HOLD_NS <= looked_ns)
            .map(|pending| Decided {
                shown: pending.shown,
                times: pending.times,
                at_ns: pending.at_ns,
            })
            .collect();
        decided.sort_by_key(|decided| decided.at_ns);
        decided
    }
}

struct Held {
    device: u32,
    code: u16,
    at_ns: u64,
}

#[derive(Default)]
pub(super) struct Shortcuts {
    /// `None` when it is not known what niri uses; then only named keys show,
    /// and without modifiers.
    keymap: Option<Keymap>,
    layout: u32,
    /// Modifiers seen going down, oldest first.
    held: Vec<Held>,
    pending: Vec<Pending>,
    /// When a modifier last went up or a keyboard was lost.
    disturbed_ns: Option<u64>,
}

impl Shortcuts {
    pub(super) fn new(keymap: Option<Keymap>) -> Self {
        Self {
            keymap,
            ..Self::default()
        }
    }

    pub(super) fn has_keymap(&self) -> bool {
        self.keymap.is_some()
    }

    /// The keymap is no longer the one niri uses.
    pub(super) fn distrust(&mut self) {
        self.keymap = None;
        self.held.clear();
        self.spoil(|_| true);
    }

    fn input(&mut self, input: KeyInput) {
        let KeyInput {
            device,
            code,
            motion,
            at_ns,
        } = input;
        let modifies = self
            .keymap
            .as_ref()
            .is_some_and(|keymap| keymap.is_modifier(code));
        match motion {
            Motion::Press if modifies => {
                let later = self.held.partition_point(|held| held.at_ns <= at_ns);
                self.held.insert(
                    later,
                    Held {
                        device,
                        code,
                        at_ns,
                    },
                );
                self.spoil(|pending| at_ns <= pending.at_ns + CLEAR_NS);
            }
            Motion::Release if modifies => {
                self.held
                    .retain(|held| (held.device, held.code) != (device, code));
                self.disturb(at_ns);
            }
            Motion::Press => self.pending.extend(self.consider(code, at_ns)),
            Motion::Release | Motion::Repeat => {}
        }
    }

    fn disturb(&mut self, at_ns: u64) {
        self.disturbed_ns = self.disturbed_ns.max(Some(at_ns));
        self.spoil(|_| true);
    }

    /// Takes the modifiers back from presses that are not shown yet, and with
    /// them every press that would have been typing without.
    fn spoil(&mut self, which: impl Fn(&Pending) -> bool) {
        self.pending.retain_mut(|pending| {
            if !which(pending) {
                return true;
            }
            if let Some(name) = pending.bare {
                pending.shown = Shown::Chord(name.into());
            }
            pending.bare.is_some()
        });
    }

    fn consider(&self, code: u16, at_ns: u64) -> Option<Pending> {
        let keymap = self.keymap.as_ref();
        let named =
            named_key(code).filter(|_| keymap.is_none_or(|keymap| keymap.types_nothing(code)));
        // `<`: the kernel's microseconds are rounded down.
        let settled = self
            .held
            .iter()
            .map(|held| held.at_ns)
            .chain(self.disturbed_ns)
            .all(|before| before + CLEAR_NS < at_ns);
        let mods = keymap
            .filter(|_| settled)
            .and_then(|keymap| keymap.mods(self.held.iter().map(|held| held.code), code));
        let label = match named {
            Some(name) => mods.unwrap_or_default().join(name),
            None => {
                let mods = mods.filter(|mods| mods.make_a_chord())?;
                mods.join(&keymap?.chord_key(code, self.layout)?)
            }
        };
        Some(Pending {
            at_ns,
            shown: Shown::Chord(label),
            times: 1,
            bare: named,
        })
    }
}

/// Follows the keyboard the way an app would, for `All`.
pub(super) struct Typing {
    keymap: Keymap,
    layout: u32,
    state: xkb::State,
    compose: Option<xkb::compose::State>,
    repeat: RepeatRate,
    repeating: Option<Repeating>,
    pending: Vec<Pending>,
}

struct Repeating {
    code: u16,
    since_ns: u64,
    shown: u64,
}

impl Typing {
    pub(super) fn new(keymap: Keymap, repeat: RepeatRate) -> Self {
        let compose = compose_table(&keymap.context)
            .map(|table| xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS));
        Self {
            state: xkb::State::new(&keymap.map),
            keymap,
            layout: 0,
            compose,
            repeat,
            repeating: None,
            pending: Vec::new(),
        }
    }

    /// Caps Lock and Num Lock as the keyboard's lights show them.
    pub(super) fn set_locks(&mut self, caps: bool, num: bool) {
        let lock = |on, name: &str| match self.keymap.map.mod_get_index(name) {
            xkb::MOD_INVALID => 0,
            index => u32::from(on) << index,
        };
        let locked = lock(caps, xkb::MOD_NAME_CAPS) | lock(num, xkb::MOD_NAME_NUM);
        self.state.update_mask(0, 0, locked, 0, 0, self.layout);
    }

    fn apply_layout(&mut self) {
        let state = &mut self.state;
        state.update_mask(
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            state.serialize_mods(xkb::STATE_MODS_LATCHED),
            state.serialize_mods(xkb::STATE_MODS_LOCKED),
            0,
            0,
            self.layout,
        );
    }

    fn forget(&mut self) {
        let locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        self.state = xkb::State::new(&self.keymap.map);
        self.state.update_mask(0, 0, locked, 0, 0, self.layout);
        self.repeating = None;
        if let Some(compose) = &mut self.compose {
            compose.reset();
        }
    }

    fn input(&mut self, input: KeyInput) {
        let KeyInput {
            code,
            motion,
            at_ns,
            ..
        } = input;
        let (shown, times) = match motion {
            Motion::Press => {
                let shown = self.read(code);
                self.state
                    .update_key(keycode(code), xkb::KeyDirection::Down);
                self.repeating = shown.is_some().then_some(Repeating {
                    code,
                    since_ns: at_ns,
                    shown: 0,
                });
                (shown, 1)
            }
            Motion::Release => {
                self.state.update_key(keycode(code), xkb::KeyDirection::Up);
                if self.keymap.is_modifier(code)
                    || self.repeating.as_ref().is_some_and(|key| key.code == code)
                {
                    self.repeating = None;
                }
                (None, 0)
            }
            Motion::Repeat => match self.repeats_due(code, at_ns) {
                Some(due) => (self.read(code), due),
                None => (None, 0),
            },
        };
        self.pending.extend(shown.map(|shown| Pending {
            at_ns,
            shown,
            times,
            bare: None,
        }));
    }

    /// The kernel repeats sooner and at another rate than niri does.
    fn repeats_due(&mut self, code: u16, at_ns: u64) -> Option<u32> {
        let RepeatRate {
            delay_ms,
            per_second,
        } = self.repeat;
        let key = self.repeating.as_mut().filter(|key| key.code == code)?;
        let since = at_ns.checked_sub(key.since_ns + u64::from(delay_ms) * MS)?;
        if per_second == 0 || !self.keymap.map.key_repeats(keycode(code)) {
            return None;
        }
        let total = 1 + since * u64::from(per_second) / (1_000 * MS);
        let due = total.saturating_sub(key.shown);
        key.shown = total;
        (due > 0).then_some(due as u32)
    }

    fn read(&mut self, code: u16) -> Option<Shown> {
        if self.keymap.is_modifier(code) {
            return None;
        }
        let key = keycode(code);
        let mods = self.keymap.active(&self.state, key).unwrap_or_default();
        let named = named_key(code).filter(|_| self.keymap.types_nothing(code));
        if !mods.make_a_chord() && named.is_none() {
            return self.typed(key).map(Shown::Text);
        }
        if let Some(compose) = &mut self.compose {
            compose.reset();
        }
        if named == Some("Backspace") && !mods.make_a_chord() && !mods.shift {
            return Some(Shown::Erase);
        }
        let name = match named {
            Some(name) => name.to_owned(),
            None => self.keymap.chord_key(code, self.layout)?,
        };
        Some(Shown::Chord(mods.join(&name)))
    }

    fn typed(&mut self, key: Keycode) -> Option<String> {
        let mut text = self.state.key_get_utf8(key);
        if let Some(compose) = &mut self.compose {
            compose.feed(self.state.key_get_one_sym(key));
            match compose.status() {
                xkb::compose::Status::Composing => return None,
                xkb::compose::Status::Composed => {
                    text = compose.utf8()?;
                    compose.reset();
                }
                xkb::compose::Status::Cancelled => {
                    compose.reset();
                    return None;
                }
                xkb::compose::Status::Nothing => {}
            }
        }
        (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
    }
}

fn compose_table(context: &xkb::Context) -> Option<xkb::compose::Table> {
    let locale: OsString = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())?;
    xkb::compose::Table::new_from_locale(context, &locale, xkb::compose::COMPILE_NO_FLAGS).ok()
}

#[cfg(test)]
#[path = "keys_tests.rs"]
pub(super) mod tests;
