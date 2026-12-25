//! Decides what a key press may show.
//!
//! This is the only place that sees which key was pressed. A press the mode
//! does not show returns `None` before any text is made from it. Nothing here
//! logs, and the types that hold a key have no `Debug`.
//!
//! When it is unclear whether a key types a character, the answer is that it
//! does: a missing shortcut is a small loss, a leaked password is not.

use std::collections::BTreeMap;
use std::ffi::OsString;

use xkbcommon::xkb::{self, Keycode, Keysym};

use crate::capture::protocol::KeyDisplay;

const MS: u64 = 1_000_000;
/// evdev codes count from 8 below XKB's.
const XKB_OFFSET: u32 = 8;

const KEY_ENTER: u16 = 28;
const KEY_SPACE: u16 = 57;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTALT: u16 = 100;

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
    /// Down before the device was opened, or while events were lost.
    AlreadyDown,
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

/// How the compositor repeats held keys; the kernel repeats sooner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RepeatRate {
    pub(super) delay_ms: u32,
    pub(super) per_second: u32,
}

impl Default for RepeatRate {
    fn default() -> Self {
        Self {
            delay_ms: 600,
            per_second: 25,
        }
    }
}

struct Held {
    code: u16,
    since_ns: u64,
    shown: u64,
}

#[derive(Default)]
struct Mods {
    ctrl: bool,
    alt: bool,
    shift: bool,
    logo: bool,
}

pub(super) struct KeyTracker {
    context: xkb::Context,
    layout: Option<Layout>,
    compose: Option<xkb::compose::State>,
    /// Modifiers down now, and on how many keyboards.
    modifiers: BTreeMap<u16, u32>,
    repeat: RepeatRate,
    held: Option<Held>,
}

struct Layout {
    keymap: xkb::Keymap,
    state: xkb::State,
    /// Right Alt is Alt in every layout of the keymap. Where it is AltGr in
    /// any of them, or the keymap is only a guess, it types characters.
    right_alt_is_alt: bool,
}

impl Layout {
    fn new(keymap: xkb::Keymap, from_session: bool) -> Self {
        let state = xkb::State::new(&keymap);
        let key = keycode(KEY_RIGHTALT);
        let right_alt_is_alt = from_session
            && (0..keymap.num_layouts_for_key(key)).all(|layout| {
                keymap
                    .key_get_syms_by_level(key, layout, 0)
                    .iter()
                    .all(|sym| matches!(*sym, Keysym::Alt_L | Keysym::Alt_R))
            });
        Self {
            keymap,
            state,
            right_alt_is_alt,
        }
    }

    fn names(&self) -> Vec<&str> {
        self.keymap.layouts().collect()
    }
}

impl KeyTracker {
    pub(super) fn new() -> Self {
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        // xkbcommon prints its complaints about a keymap to stderr.
        context.set_log_level(xkb::LogLevel::Critical);
        let compose = compose_table(&context)
            .map(|table| xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS));
        let mut tracker = Self {
            context,
            layout: None,
            compose,
            modifiers: BTreeMap::new(),
            repeat: RepeatRate::default(),
            held: None,
        };
        let system = xkb::Keymap::new_from_names(
            &tracker.context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if let Some(keymap) = system {
            tracker.adopt(Layout::new(keymap, false));
        }
        tracker
    }

    pub(super) fn has_layout(&self) -> bool {
        self.layout.is_some()
    }

    /// Takes the session's keymap. A virtual keyboard's is refused: niri
    /// announces those too (`wtype` makes one for every paste), and goes back
    /// to the real one before the next physical key.
    pub(super) fn set_keymap(&mut self, text: String) -> bool {
        let Some(keymap) = xkb::Keymap::new_from_string(
            &self.context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) else {
            return false;
        };
        let types = |code, wanted| {
            keymap
                .key_get_syms_by_level(keycode(code), 0, 0)
                .contains(&wanted)
        };
        if !types(KEY_ENTER, Keysym::Return) || !types(KEY_SPACE, Keysym::space) {
            return false;
        }
        self.adopt(Layout::new(keymap, true));
        true
    }

    fn adopt(&mut self, mut layout: Layout) {
        for &code in self.modifiers.keys() {
            layout
                .state
                .update_key(keycode(code), xkb::KeyDirection::Down);
        }
        self.held = None;
        let locks = self.layout.as_ref().map(|old| {
            let locked = |name| old.state.mod_name_is_active(name, xkb::STATE_MODS_LOCKED);
            (locked(xkb::MOD_NAME_CAPS), locked(xkb::MOD_NAME_NUM))
        });
        self.layout = Some(layout);
        if let Some((caps, num)) = locks {
            self.set_locks(caps, num);
        }
    }

    pub(super) fn set_repeat(&mut self, repeat: RepeatRate) {
        self.repeat = repeat;
    }

    /// Follows niri's active layout. `names` are the layouts niri counts in;
    /// others than the keymap's belong to a virtual keyboard.
    pub(super) fn set_active_layout(&mut self, names: &[String], index: u32) {
        let Some(layout) = &mut self.layout else {
            return;
        };
        if layout.names() != names || index as usize >= names.len() {
            return;
        }
        let state = &mut layout.state;
        state.update_mask(
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            state.serialize_mods(xkb::STATE_MODS_LATCHED),
            state.serialize_mods(xkb::STATE_MODS_LOCKED),
            0,
            0,
            index,
        );
    }

    /// Caps Lock and Num Lock as the keyboard's lights show them.
    pub(super) fn set_locks(&mut self, caps: bool, num: bool) {
        let Some(layout) = &mut self.layout else {
            return;
        };
        let state = &mut layout.state;
        let mut locked = state.serialize_mods(xkb::STATE_MODS_LOCKED);
        for (name, on) in [(xkb::MOD_NAME_CAPS, caps), (xkb::MOD_NAME_NUM, num)] {
            let index = layout.keymap.mod_get_index(name);
            if index != xkb::MOD_INVALID {
                locked = locked & !(1 << index) | u32::from(on) << index;
            }
        }
        state.update_mask(
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            0,
            0,
            state.serialize_layout(xkb::STATE_LAYOUT_LOCKED),
        );
    }

    /// What this key event shows, and how many times over.
    pub(super) fn key(
        &mut self,
        code: u16,
        motion: Motion,
        at_ns: u64,
        mode: KeyDisplay,
        draw_key: DrawKey,
    ) -> Option<(Shown, u32)> {
        match motion {
            Motion::Press => {
                let shown = self.classify(code, mode, draw_key);
                self.update(code, true);
                self.held = shown.is_some().then_some(Held {
                    code,
                    since_ns: at_ns,
                    shown: 0,
                });
                shown.map(|shown| (shown, 1))
            }
            Motion::AlreadyDown => {
                if self.is_modifier(code) {
                    self.update(code, true);
                }
                None
            }
            Motion::Release => {
                self.update(code, false);
                if self.held.as_ref().is_some_and(|held| held.code == code) {
                    self.held = None;
                }
                None
            }
            Motion::Repeat => {
                let due = self.repeats_due(code, at_ns)?;
                let shown = self.classify(code, mode, draw_key)?;
                Some((shown, due))
            }
        }
    }

    /// Only the newest key repeats, and only if its press was shown and no
    /// modifier changed since: a typed `c` still down when Ctrl goes down must
    /// not become `Ctrl+C`.
    fn repeats_due(&mut self, code: u16, at_ns: u64) -> Option<u32> {
        let repeat = self.repeat;
        let repeats = self.layout.as_ref()?.keymap.key_repeats(keycode(code));
        let held = self.held.as_mut().filter(|held| held.code == code)?;
        let since = at_ns.checked_sub(held.since_ns + u64::from(repeat.delay_ms) * MS)?;
        if !repeats || repeat.per_second == 0 {
            return None;
        }
        let total = 1 + since * u64::from(repeat.per_second) / (1_000 * MS);
        let due = total.saturating_sub(held.shown);
        held.shown = total;
        (due > 0).then_some(due as u32)
    }

    fn is_modifier(&self, code: u16) -> bool {
        self.layout.as_ref().is_some_and(|layout| {
            let sym = layout.state.key_get_one_sym(keycode(code));
            sym.is_modifier_key()
        })
    }

    fn update(&mut self, code: u16, down: bool) {
        let is_modifier = if down {
            self.is_modifier(code)
        } else {
            self.modifiers.contains_key(&code)
        };
        if is_modifier {
            self.held = None;
            let count = self.modifiers.entry(code).or_default();
            if down {
                *count += 1;
                if *count > 1 {
                    return;
                }
            } else {
                *count = count.saturating_sub(1);
                if *count > 0 {
                    return;
                }
                self.modifiers.remove(&code);
            }
        }
        if let Some(layout) = &mut self.layout {
            let direction = if down {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            };
            layout.state.update_key(keycode(code), direction);
        }
    }

    fn classify(&mut self, code: u16, mode: KeyDisplay, draw_key: DrawKey) -> Option<Shown> {
        if mode == KeyDisplay::Off || code == draw_key.0 {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let key = keycode(code);
        let sym = layout.state.key_get_one_sym(key);
        if sym.is_modifier_key() {
            return None;
        }
        let mods = self.mods(layout, key);
        let chord = mods.ctrl || mods.alt || mods.logo;
        // A wrong idea of Num Lock would show typed digits as arrows.
        let named = named_key(sym).filter(|_| !is_keypad_digit(code) || chord);

        if chord || named.is_some() {
            if let Some(compose) = &mut self.compose {
                compose.reset();
            }
            if mode == KeyDisplay::All && !chord && !mods.shift && sym == Keysym::BackSpace {
                return Some(Shown::Erase);
            }
            let name = match named {
                Some(name) => name.to_owned(),
                None => layout.chord_key(key, sym)?,
            };
            return Some(Shown::Chord(mods.join(&name)));
        }
        if mode != KeyDisplay::All {
            return None;
        }
        self.typed(key, sym).map(Shown::Text)
    }

    fn mods(&self, layout: &Layout, key: Keycode) -> Mods {
        let state = &layout.state;
        let held = xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED;
        let active = |name: &str| state.mod_name_is_active(name, held);
        // A modifier the key's own type uses picks which character it types.
        let free = |name: &str| {
            let index = layout.keymap.mod_get_index(name);
            active(name) && !state.mod_index_is_consumed(key, index)
        };
        let down = |code| self.modifiers.contains_key(&code);
        let only_right_alt = down(KEY_RIGHTALT) && !down(KEY_LEFTALT);
        Mods {
            ctrl: free(xkb::MOD_NAME_CTRL),
            alt: free(xkb::MOD_NAME_ALT) && (layout.right_alt_is_alt || !only_right_alt),
            logo: free(xkb::MOD_NAME_LOGO),
            shift: active(xkb::MOD_NAME_SHIFT),
        }
    }

    fn typed(&mut self, key: Keycode, sym: Keysym) -> Option<String> {
        let text = match &mut self.compose {
            Some(compose) => {
                compose.feed(sym);
                match compose.status() {
                    xkb::compose::Status::Composing => return None,
                    xkb::compose::Status::Composed => {
                        let text = compose.utf8();
                        compose.reset();
                        text?
                    }
                    xkb::compose::Status::Cancelled => {
                        compose.reset();
                        return None;
                    }
                    xkb::compose::Status::Nothing => self.plain(key)?,
                }
            }
            None => self.plain(key)?,
        };
        (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
    }

    fn plain(&self, key: Keycode) -> Option<String> {
        Some(self.layout.as_ref()?.state.key_get_utf8(key))
    }
}

impl Layout {
    /// The key's own name in a chord: its unshifted character in the active
    /// layout, or in the first Latin one, as apps match shortcuts.
    fn chord_key(&self, key: Keycode, sym: Keysym) -> Option<String> {
        let active = self.state.key_get_layout(key);
        let base = |layout| {
            let syms = self.keymap.key_get_syms_by_level(key, layout, 0);
            syms.first().and_then(|sym| printable(*sym))
        };
        let layouts = 0..self.keymap.num_layouts_for_key(key);
        let latin = std::iter::once(active)
            .chain(layouts)
            .filter_map(base)
            .find(char::is_ascii);
        match latin.or_else(|| base(active)).or_else(|| printable(sym))? {
            ' ' => Some("Space".into()),
            c => Some(c.to_uppercase().collect()),
        }
    }
}

impl Mods {
    fn join(&self, key: &str) -> String {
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

fn keycode(code: u16) -> Keycode {
    Keycode::new(u32::from(code) + XKB_OFFSET)
}

fn printable(sym: Keysym) -> Option<char> {
    sym.key_char().filter(|c| !c.is_control())
}

/// The keypad's digits and decimal point, whatever Num Lock says.
fn is_keypad_digit(code: u16) -> bool {
    matches!(code, 71..=73 | 75..=77 | 79..=83)
}

/// Keys that type nothing. A key missing here counts as typing.
fn named_key(sym: Keysym) -> Option<&'static str> {
    const FUNCTION: [&str; 24] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14",
        "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
    ];
    if let Some(index) = sym.raw().checked_sub(Keysym::F1.raw())
        && let Some(name) = FUNCTION.get(index as usize)
    {
        return Some(name);
    }
    Some(match sym {
        Keysym::Return | Keysym::KP_Enter | Keysym::ISO_Enter => "Enter",
        Keysym::Escape => "Escape",
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => "Tab",
        Keysym::BackSpace => "Backspace",
        Keysym::Delete | Keysym::KP_Delete => "Delete",
        Keysym::Insert | Keysym::KP_Insert => "Insert",
        Keysym::Home | Keysym::KP_Home => "Home",
        Keysym::End | Keysym::KP_End => "End",
        Keysym::Page_Up | Keysym::KP_Page_Up => "PageUp",
        Keysym::Page_Down | Keysym::KP_Page_Down => "PageDown",
        Keysym::Left | Keysym::KP_Left => "Left",
        Keysym::Right | Keysym::KP_Right => "Right",
        Keysym::Up | Keysym::KP_Up => "Up",
        Keysym::Down | Keysym::KP_Down => "Down",
        Keysym::Print | Keysym::Sys_Req => "PrintScreen",
        Keysym::Pause => "Pause",
        Keysym::Menu => "Menu",
        _ => return None,
    })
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
mod tests;
