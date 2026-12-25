//! Decides what a key press may show.
//!
//! This is the only place that gives a key code a meaning. A press the mode
//! does not show returns `None` before any text is made from it. Nothing here
//! logs, and the types that hold a key have no `Debug`.
//!
//! When it is unclear whether a key types a character, the answer is that it
//! does: a missing shortcut is a small loss, a leaked password is not. So
//! `Shortcuts` shows a chord with a character in it only while it is certain
//! what each physical key does. That takes two witnesses: the layout niri is
//! configured with, and a keymap the compositor announced that does the same.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, OsString, c_char, c_void};

use xkbcommon::xkb::{self, Keycode, Keysym};

use crate::capture::protocol::KeyDisplay;

use super::settings::Xkb;

const MS: u64 = 1_000_000;
/// evdev codes count from 8 below XKB's.
const XKB_OFFSET: u32 = 8;

const KEY_ENTER: u16 = 28;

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

/// One key event. No `Debug`: it is what was typed.
#[derive(Clone, Copy)]
pub(super) struct KeyInput {
    /// Which keyboard; each holds its own modifiers.
    pub(super) device: u32,
    pub(super) code: u16,
    pub(super) motion: Motion,
    pub(super) at_ns: u64,
}

/// What may be shown.
#[derive(Clone, Copy)]
pub(super) struct Showing {
    pub(super) mode: KeyDisplay,
    pub(super) draw_key: DrawKey,
    /// Every keyboard's modifiers are known; false around lost events.
    pub(super) certain: bool,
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
    /// What the layout was made from, while niri's configuration is known.
    configured: Option<Xkb>,
    /// What the keymap announced last does.
    announced: Option<Mapping>,
    /// The compositor has shown that it uses the configured layout.
    confirmed: bool,
    /// niri took a new config that was not looked at yet.
    in_doubt: bool,
    compose: Option<xkb::compose::State>,
    /// Modifiers down now, and on which keyboards.
    modifiers: BTreeMap<u16, BTreeSet<u32>>,
    repeat: RepeatRate,
    held: Option<Held>,
}

/// What the keys that type and the modifiers do, so far as it decides
/// whether a press is a chord. Keymaps are compared by this: their text
/// differs between versions of xkbcommon.
#[derive(PartialEq, Eq)]
struct Mapping {
    layouts: Vec<String>,
    keys: Vec<(Vec<Vec<Keysym>>, [bool; 5])>,
}

const MOD_NAMES: [&str; 5] = [
    xkb::MOD_NAME_CTRL,
    xkb::MOD_NAME_ALT,
    xkb::MOD_NAME_LOGO,
    xkb::MOD_NAME_SHIFT,
    xkb::MOD_NAME_ISO_LEVEL3_SHIFT,
];

impl Mapping {
    fn of(keymap: &xkb::Keymap) -> Self {
        let main_block = (1..=83).chain(86..=88).chain(96..=111).chain(125..=127);
        Self {
            layouts: layout_names(keymap),
            keys: main_block
                .map(|code| {
                    let mut state = xkb::State::new(keymap);
                    state.update_key(keycode(code), xkb::KeyDirection::Down);
                    let sets = MOD_NAMES
                        .map(|name| state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE));
                    (base_syms(keymap, code), sets)
                })
                .collect(),
        }
    }
}

unsafe extern "C" {
    fn xkb_keymap_layout_get_name(keymap: *mut c_void, layout: u32) -> *const c_char;
}

/// The binding's own `layouts` reads through a null pointer for a layout
/// without a name, which is what `wtype` makes for every paste.
fn layout_names(keymap: &xkb::Keymap) -> Vec<String> {
    (0..keymap.num_layouts())
        .map(|layout| {
            // SAFETY: the keymap is alive and has this layout.
            let name = unsafe { xkb_keymap_layout_get_name(keymap.get_raw_ptr().cast(), layout) };
            if name.is_null() {
                return String::new();
            }
            // SAFETY: a name that is there is a C string the keymap owns.
            let name = unsafe { CStr::from_ptr(name) };
            name.to_string_lossy().into_owned()
        })
        .collect()
}

/// What the key gives unshifted, in each layout.
fn base_syms(keymap: &xkb::Keymap, code: u16) -> Vec<Vec<Keysym>> {
    let key = keycode(code);
    (0..keymap.num_layouts_for_key(key))
        .map(|layout| keymap.key_get_syms_by_level(key, layout, 0).to_vec())
        .collect()
}

struct Layout {
    keymap: xkb::Keymap,
    state: xkb::State,
    modifiers: BTreeSet<u16>,
    /// Modifiers that are something else in another of the keymap's layouts,
    /// as Right Alt is in `us,de`. niri tells which layout is active a moment
    /// after it changes, so what these do is not certain.
    ambiguous: BTreeSet<u16>,
}

impl Layout {
    fn new(keymap: xkb::Keymap) -> Self {
        let state = xkb::State::new(&keymap);
        let is_modifier = |syms: &Vec<Keysym>| syms.iter().any(|sym| sym.is_modifier_key());
        let mut modifiers = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for code in 1..=u8::MAX.into() {
            let syms = base_syms(&keymap, code);
            if syms.iter().any(is_modifier) {
                modifiers.insert(code);
                if syms.iter().any(|other| *other != syms[0]) {
                    ambiguous.insert(code);
                }
            }
        }
        Self {
            keymap,
            state,
            modifiers,
            ambiguous,
        }
    }

    fn names(&self) -> Vec<String> {
        layout_names(&self.keymap)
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
            configured: None,
            announced: None,
            confirmed: false,
            in_doubt: false,
            compose,
            modifiers: BTreeMap::new(),
            repeat: RepeatRate::default(),
            held: None,
        };
        if let Some(keymap) = tracker.compile(&Xkb::default()) {
            tracker.adopt(Layout::new(keymap));
        }
        tracker
    }

    pub(super) fn has_layout(&self) -> bool {
        self.layout.is_some()
    }

    /// Whether chords with a character in them can show.
    pub(super) fn is_confirmed(&self) -> bool {
        self.confirmed && !self.in_doubt
    }

    /// The keys to follow while they are down. All others are forgotten as
    /// soon as they were handled.
    pub(super) fn modifier_codes(&self) -> impl Iterator<Item = u16> {
        self.layout.iter().flat_map(|l| l.modifiers.iter().copied())
    }

    fn compile(&self, xkb: &Xkb) -> Option<xkb::Keymap> {
        match &xkb.keymap {
            Some(text) => self.compile_text(text.clone()),
            None if xkb.fields().any(|field| field.contains('\0')) => None,
            None => xkb::Keymap::new_from_names(
                &self.context,
                &xkb.rules,
                &xkb.model,
                &xkb.layout,
                &xkb.variant,
                xkb.options.clone(),
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            ),
        }
    }

    fn compile_text(&self, text: String) -> Option<xkb::Keymap> {
        // xkbcommon reads the first byte whatever the length says.
        if text.is_empty() {
            return None;
        }
        xkb::Keymap::new_from_string(
            &self.context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
    }

    /// The layout niri is configured with, which it uses for every physical
    /// key, or `None` when that is not known. A new one waits to be confirmed.
    pub(super) fn set_configured(&mut self, xkb: Option<Xkb>) {
        self.in_doubt = false;
        if xkb.is_some() && xkb == self.configured {
            return;
        }
        self.confirmed = false;
        self.configured = None;
        if let Some(xkb) = xkb
            && let Some(keymap) = self.compile(&xkb)
        {
            self.confirmed = self.announced.as_ref() == Some(&Mapping::of(&keymap));
            self.configured = Some(xkb);
            self.adopt(Layout::new(keymap));
        }
    }

    /// A keymap the compositor announced. It can be a virtual keyboard's:
    /// `wtype` makes one for every paste, and niri goes back to the configured
    /// one before the next physical key. So it only ever confirms.
    pub(super) fn announce(&mut self, text: String) {
        let Some(keymap) = self.compile_text(text) else {
            return;
        };
        let announced = Mapping::of(&keymap);
        if let (Some(_), Some(layout)) = (&self.configured, &self.layout) {
            self.confirmed |= announced == Mapping::of(&layout.keymap);
        } else if keymap
            .key_get_syms_by_level(keycode(KEY_ENTER), 0, 0)
            .contains(&Keysym::Return)
        {
            // Better than a guess for named keys and for `All`.
            self.adopt(Layout::new(keymap));
        }
        self.announced = Some(announced);
    }

    /// The configured layout may have changed; `set_configured` follows.
    pub(super) fn doubt(&mut self) {
        self.in_doubt = true;
    }

    /// Nothing tells any more which layout is active.
    pub(super) fn lose_session(&mut self) {
        self.confirmed = false;
        self.configured = None;
    }

    fn adopt(&mut self, mut layout: Layout) {
        self.modifiers
            .retain(|code, _| layout.modifiers.contains(code));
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
    pub(super) fn key(&mut self, input: KeyInput, showing: Showing) -> Option<(Shown, u32)> {
        let KeyInput {
            device,
            code,
            motion,
            at_ns,
        } = input;
        match motion {
            Motion::Press => {
                let shown = self.classify(code, showing);
                self.update(code, device, true);
                self.held = shown.is_some().then_some(Held {
                    code,
                    since_ns: at_ns,
                    shown: 0,
                });
                shown.map(|shown| (shown, 1))
            }
            Motion::AlreadyDown => {
                if self.is_modifier(code) {
                    self.update(code, device, true);
                }
                None
            }
            Motion::Release => {
                self.update(code, device, false);
                if self.held.as_ref().is_some_and(|held| held.code == code) {
                    self.held = None;
                }
                None
            }
            Motion::Repeat => {
                let due = self.repeats_due(code, at_ns)?;
                let shown = self.classify(code, showing)?;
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
        self.layout
            .as_ref()
            .is_some_and(|layout| layout.modifiers.contains(&code))
    }

    /// Hearing twice that a keyboard's modifier went down or up changes
    /// nothing the second time.
    fn update(&mut self, code: u16, device: u32, down: bool) {
        if self.is_modifier(code) {
            self.held = None;
            let keyboards = self.modifiers.entry(code).or_default();
            let was_down = !keyboards.is_empty();
            if down {
                keyboards.insert(device);
            } else {
                keyboards.remove(&device);
            }
            let is_down = !keyboards.is_empty();
            if !is_down {
                self.modifiers.remove(&code);
            }
            if was_down == is_down {
                return;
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

    fn classify(&mut self, code: u16, showing: Showing) -> Option<Shown> {
        let mode = showing.mode;
        if mode == KeyDisplay::Off || code == showing.draw_key.0 {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let key = keycode(code);
        let sym = layout.state.key_get_one_sym(key);
        if sym.is_modifier_key() || layout.modifiers.contains(&code) {
            return None;
        }
        let mods = layout.mods(key);
        let chord = mods.ctrl || mods.alt || mods.logo;
        let mapping_known = self.is_confirmed()
            && showing.certain
            && layout
                .ambiguous
                .iter()
                .all(|code| !self.modifiers.contains_key(code));
        // A wrong idea of Num Lock would show typed digits as arrows.
        let named = named_key(sym).filter(|_| !is_keypad_digit(code) || (chord && mapping_known));

        if chord || named.is_some() {
            if let Some(compose) = &mut self.compose {
                compose.reset();
            }
            if mode == KeyDisplay::All && !chord && !mods.shift && sym == Keysym::BackSpace {
                return Some(Shown::Erase);
            }
            let name = match named {
                Some(name) => name.to_owned(),
                None if mapping_known || mode == KeyDisplay::All => layout.chord_key(key, sym)?,
                None => return None,
            };
            return Some(Shown::Chord(mods.join(&name)));
        }
        if mode != KeyDisplay::All {
            return None;
        }
        self.typed(key, sym).map(Shown::Text)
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
    fn mods(&self, key: Keycode) -> Mods {
        let held = xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED;
        let active = |name: &str| self.state.mod_name_is_active(name, held);
        // A modifier the key's own type uses picks which character it types.
        let free = |name: &str| {
            let index = self.keymap.mod_get_index(name);
            active(name) && !self.state.mod_index_is_consumed(key, index)
        };
        Mods {
            ctrl: free(xkb::MOD_NAME_CTRL),
            alt: free(xkb::MOD_NAME_ALT),
            logo: free(xkb::MOD_NAME_LOGO),
            shift: active(xkb::MOD_NAME_SHIFT),
        }
    }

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

/// Whether a key counts as typing to libinput, which lets modifiers pass.
pub(super) fn is_typing(code: u16) -> bool {
    !matches!(code, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126 | 464)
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
pub(super) mod tests;
