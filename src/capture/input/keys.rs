//! Decides what a key press may show.
//!
//! In `Shortcuts` the answer is no unless everything speaks for a shortcut: a
//! modifier that was seen going down, well before the key, and that nothing
//! let go of until a moment after. A press that fails this leaves nothing
//! behind. Showing too little is a small loss; showing a password is not.
//!
//! What was heard can be stale, so a chord is confirmed right before it shows:
//! the compositor has no newer keymap on the way, and the modifiers really are
//! down on the keyboards they went down on.
//!
//! niri takes all keyboards for one: the first release of a key ends it, on
//! whichever keyboard, and so it does here.
//!
//! One thing cannot be seen: niri can stop counting a modifier that is still
//! held down, when a program with a virtual keyboard clears it, or when the
//! keymap changes and the same key goes down on a second keyboard. A letter
//! typed while Ctrl, Alt or Super stays down then shows as a shortcut. Ordinary
//! typing holds none of them, so it cannot get out this way.
//!
//! Nothing here logs, and the types that hold a key have no `Debug`.

use std::collections::BTreeSet;
use std::ffi::OsString;

use xkbcommon::xkb::{self, Keycode};

use super::keymap::{Keymap, is_on_keypad, keycode};
use super::live::MARGIN_NS;

const MS: u64 = 1_000_000;
/// How long a press waits before it is shown, so that everything other
/// keyboards did around then has arrived.
const HOLD_NS: u64 = 30 * MS;
/// A look at the keyboard, or a release, later than this after a press says
/// nothing about the press: whoever let go before it may have pressed again.
const LOOK_NS: u64 = 60 * MS;
/// How long the compositor may take to confirm a chord.
const ANSWER_NS: u64 = 250 * MS;
/// Two keyboards' events closer together than this have no certain order.
const CLEAR_NS: u64 = 5 * MS;

/// How niri repeats a held key.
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

/// The keys that can draw besides the function keys: code, name, and what
/// people call it.
const DRAW_KEYS: [(u16, &str, &str); 14] = [
    (29, "leftctrl", "Left Ctrl"),
    (97, "rightctrl", "Right Ctrl"),
    (42, "leftshift", "Left Shift"),
    (54, "rightshift", "Right Shift"),
    (56, "leftalt", "Left Alt"),
    (100, "rightalt", "Right Alt"),
    (125, "leftmeta", "Left Super"),
    (126, "rightmeta", "Right Super"),
    (127, "compose", "Menu"),
    (58, "capslock", "Caps Lock"),
    (70, "scrolllock", "Scroll Lock"),
    (119, "pause", "Pause"),
    (110, "insert", "Insert"),
    (99, "sysrq", "Print Screen"),
];

impl DrawKey {
    /// `None` for names that are not a modifier, function or other key that
    /// types nothing.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        let name = match name.strip_prefix("key_").unwrap_or(&name) {
            "leftsuper" => "leftmeta",
            "rightsuper" => "rightmeta",
            "menu" => "compose",
            "print" => "sysrq",
            name => name,
        };
        if let Some((code, ..)) = DRAW_KEYS.iter().find(|(_, known, _)| *known == name) {
            return Some(Self(*code));
        }
        Some(Self(match name.strip_prefix('f')?.parse::<u16>().ok()? {
            n @ 1..=10 => 58 + n,
            n @ 11..=12 => 76 + n,
            n @ 13..=24 => 170 + n,
            _ => return None,
        }))
    }

    /// Ready to show, such as "Left Alt".
    pub fn label(self) -> String {
        let known = DRAW_KEYS.iter().find(|(code, ..)| *code == self.0);
        known.map_or_else(
            || {
                let number = match self.0 {
                    code @ 59..=68 => code - 58,
                    code @ 87..=88 => code - 76,
                    code => code.saturating_sub(170),
                };
                format!("F{number}")
            },
            |(.., label)| (*label).to_owned(),
        )
    }
}

/// What can still be asked right before a chord shows.
pub(super) trait Witness {
    fn now_ns(&self) -> u64;

    /// Asks the compositor for an answer, which comes after every keymap it
    /// has sent by then. Returns the question's number.
    fn ask(&self) -> Option<u64>;

    /// Whether a key is physically down on a keyboard, if that can be told.
    fn is_down(&self, device: u32, code: u16) -> Option<bool>;
}

/// A modifier that a chord rests on.
struct Claim {
    device: u32,
    code: u16,
    /// Its release was heard after the press it goes with, so it was down then.
    released: bool,
    /// When it turned out not to be down, or 0 if nothing can explain that.
    /// Otherwise its release may be on the way.
    up_ns: Option<u64>,
}

impl Claim {
    fn is_on(&self, device: u32, code: u16) -> bool {
        (self.device, self.code) == (device, code)
    }

    /// Its release explains why it is up only if it came before that was seen.
    fn release(&mut self, at_ns: u64) {
        self.released |= self.up_ns.is_none_or(|up_ns| at_ns <= up_ns + MARGIN_NS);
    }

    fn unexplained_ns(&self) -> Option<u64> {
        self.up_ns.filter(|_| !self.released)
    }
}

enum Step {
    /// Other keyboards' events may still come in.
    Holding,
    Asked {
        number: Option<u64>,
        at_ns: u64,
        /// When its modifiers were looked at, until every event from before
        /// that is in: one of them may be a new press.
        seen_ns: Option<u64>,
    },
    Settled,
}

/// Something to show once its time to be taken back has passed.
struct Pending {
    at_ns: u64,
    shown: Shown,
    times: u32,
    /// What is left when the modifiers turn out uncertain: a named key's
    /// name, or nothing.
    bare: Option<&'static str>,
    claims: Vec<Claim>,
    step: Step,
}

impl Pending {
    fn typed(shown: Shown, times: u32, at_ns: u64) -> Self {
        Self {
            at_ns,
            shown,
            times,
            bare: None,
            claims: Vec::new(),
            step: Step::Holding,
        }
    }

    /// Takes the modifiers back. False if nothing is left without them.
    fn is_worth_something_bare(&mut self) -> bool {
        if let Some(name) = self.bare {
            self.shown = Shown::Chord(name.into());
        }
        self.claims.clear();
        if matches!(self.step, Step::Asked { .. }) {
            self.step = Step::Settled;
        }
        self.bare.is_some()
    }

    /// Looks at the modifiers, after the keymap was asked about at `at_ns`.
    /// That a modifier is down now says it was down at the press: nobody lets
    /// go and presses it again unheard in that time.
    fn question(&mut self, at_ns: u64, number: Option<u64>, witness: &dyn Witness) {
        for claim in self.claims.iter_mut().filter(|claim| !claim.released) {
            let is_down = witness.is_down(claim.device, claim.code);
            let now_ns = witness.now_ns();
            claim.up_ns = match is_down {
                _ if now_ns > self.at_ns + LOOK_NS => Some(0),
                Some(true) => None,
                Some(false) => Some(now_ns),
                None => Some(0),
            };
        }
        self.step = Step::Asked {
            number,
            at_ns,
            seen_ns: Some(witness.now_ns()),
        };
    }

    /// Every event up to `looked_ns` is in.
    fn catch_up(&mut self, looked_ns: u64) {
        if let Step::Asked { seen_ns, .. } = &mut self.step {
            *seen_ns = seen_ns.filter(|seen_ns| *seen_ns > looked_ns);
        }
    }

    /// Whether it is confirmed, once that is certain. An answer that is read
    /// too late does not count, whenever it came.
    fn verdict(&self, looked_ns: u64, answered: u64, now_ns: u64) -> Option<bool> {
        let Step::Asked {
            number,
            at_ns,
            seen_ns,
        } = self.step
        else {
            return None;
        };
        let unexplained = self.claims.iter().filter_map(Claim::unexplained_ns);
        match (unexplained.min(), number) {
            _ if at_ns + ANSWER_NS <= now_ns => Some(false),
            (Some(up_ns), _) if up_ns + MARGIN_NS <= looked_ns => Some(false),
            (_, None) => Some(false),
            (None, Some(number)) if number <= answered && seen_ns.is_none() => Some(true),
            _ => None,
        }
    }

    /// When something can be said about it next.
    fn next_ns(&self) -> Option<u64> {
        match self.step {
            Step::Holding => Some(self.at_ns + HOLD_NS),
            Step::Asked { at_ns, seen_ns, .. } => {
                let unexplained = self.claims.iter().filter_map(Claim::unexplained_ns);
                let up_ns = unexplained.min().map(|up_ns| up_ns + MARGIN_NS);
                Some(up_ns.or(seen_ns).unwrap_or(at_ns + ANSWER_NS))
            }
            Step::Settled => None,
        }
    }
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

    /// A keyboard went away or lost events. It may have held any key, and
    /// that ends the key for all of them.
    pub(super) fn lost(&mut self, at_ns: u64) {
        match self {
            Self::Shortcuts(keys) => {
                keys.held.clear();
                keys.disturb(at_ns);
            }
            Self::All(keys) => keys.forget(),
        }
    }

    /// While niri may hear a keyboard that is not read here, a modifier that
    /// is held can end without anyone telling.
    pub(super) fn set_unseen(&mut self, unseen: bool, at_ns: u64) {
        let changed = match self {
            Self::Shortcuts(keys) => std::mem::replace(&mut keys.unseen, unseen) != unseen,
            Self::All(_) => false,
        };
        if changed {
            self.lost(at_ns);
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

    pub(super) fn set_repeat(&mut self, repeat: RepeatRate) {
        if let Self::All(keys) = self {
            keys.repeat = repeat;
        }
    }

    /// Follows niri's active layout. A list of another length is a virtual
    /// keyboard's.
    pub(super) fn set_layout(&mut self, count: usize, active: u32) {
        let fits = |keymap: &Keymap| {
            keymap.map.num_layouts() as usize == count && (active as usize) < count
        };
        match self {
            Self::Shortcuts(keys) if fits(&keys.keymap) => {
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
        pending.filter_map(Pending::next_ns).min()
    }

    /// What can be shown now that every event up to `looked_ns` has been
    /// handed in, and the compositor has answered questions up to `answered`.
    /// Nothing overtakes an earlier press.
    pub(super) fn decide(
        &mut self,
        looked_ns: u64,
        answered: u64,
        witness: &dyn Witness,
    ) -> Vec<Decided> {
        let mut up = Vec::new();
        let mut asked = None;
        let pending = self.pending();
        pending.sort_by_key(|pending| pending.at_ns);
        pending.retain_mut(|pending| {
            if matches!(pending.step, Step::Holding) && pending.at_ns + HOLD_NS <= looked_ns {
                if pending.claims.is_empty() {
                    pending.step = Step::Settled;
                } else {
                    // One question does for all that are due.
                    let (at_ns, number) =
                        *asked.get_or_insert_with(|| (witness.now_ns(), witness.ask()));
                    pending.question(at_ns, number, witness);
                }
            }
            pending.catch_up(looked_ns);
            match pending.verdict(looked_ns, answered, witness.now_ns()) {
                None => true,
                Some(true) => {
                    pending.step = Step::Settled;
                    true
                }
                Some(false) => {
                    let claims = pending.claims.iter();
                    let claims = claims.filter(|claim| claim.unexplained_ns().is_some());
                    up.extend(claims.map(|claim| (claim.code, pending.at_ns)));
                    pending.is_worth_something_bare()
                }
            }
        });
        let settled = pending
            .iter()
            .take_while(|pending| matches!(pending.step, Step::Settled))
            .count();
        let decided = pending.drain(..settled).map(|pending| Decided {
            shown: pending.shown,
            times: pending.times,
            at_ns: pending.at_ns,
        });
        let decided = decided.collect();
        if let Self::Shortcuts(keys) = self {
            keys.held.retain(|held| {
                let is_up = |(code, at_ns): &(u16, u64)| held.code == *code && held.at_ns < *at_ns;
                !up.iter().any(is_up)
            });
        }
        decided
    }
}

struct Held {
    device: u32,
    code: u16,
    at_ns: u64,
}

pub(super) struct Shortcuts {
    keymap: Keymap,
    layout: u32,
    /// Modifiers seen going down, oldest first.
    held: Vec<Held>,
    pending: Vec<Pending>,
    /// When a modifier last went up or a keyboard was lost.
    disturbed_ns: Option<u64>,
    /// niri may hear a keyboard that is not read here.
    unseen: bool,
}

impl Shortcuts {
    pub(super) fn new(keymap: Keymap) -> Self {
        Self {
            keymap,
            layout: 0,
            held: Vec::new(),
            pending: Vec::new(),
            disturbed_ns: None,
            unseen: false,
        }
    }

    fn input(&mut self, input: KeyInput) {
        let KeyInput {
            device,
            code,
            motion,
            at_ns,
        } = input;
        let modifies = self.keymap.modifier(code).is_some();
        match motion {
            Motion::Press if modifies => {
                // So close to a release it may really have come before it, and
                // then niri has the key up.
                let ended = self.disturbed_ns.is_some_and(|at| at_ns <= at + CLEAR_NS);
                // If it is thought to be down already, it went up unheard.
                self.held
                    .retain(|held| (held.device, held.code) != (device, code));
                self.spoil(|pending| {
                    let mut claims = pending.claims.iter();
                    claims.any(|claim| claim.is_on(device, code) && !claim.released)
                });
                if !ended {
                    let later = self.held.partition_point(|held| held.at_ns <= at_ns);
                    let held = Held {
                        device,
                        code,
                        at_ns,
                    };
                    self.held.insert(later, held);
                }
                self.spoil(|pending| at_ns <= pending.at_ns + CLEAR_NS);
            }
            Motion::Release if modifies => {
                self.held.retain(|held| held.code != code);
                self.disturbed_ns = self.disturbed_ns.max(Some(at_ns));
                self.spoil(|pending| at_ns <= pending.at_ns + HOLD_NS);
                // Any press left came clearly before it. One long before it
                // is not explained by it, as with a late look.
                let near = |pending: &&mut Pending| at_ns <= pending.at_ns + LOOK_NS;
                let claims = self.pending.iter_mut().filter(near);
                let claims = claims.flat_map(|pending| &mut pending.claims);
                for claim in claims.filter(|claim| claim.is_on(device, code)) {
                    claim.release(at_ns);
                }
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
        self.pending
            .retain_mut(|pending| !which(pending) || pending.is_worth_something_bare());
    }

    fn consider(&self, code: u16, at_ns: u64) -> Option<Pending> {
        if is_on_keypad(code) {
            return None;
        }
        let named = self.keymap.named(code);
        // `<`: the kernel's microseconds are rounded down.
        let settled = self
            .held
            .iter()
            .map(|held| held.at_ns)
            .chain(self.disturbed_ns)
            .all(|before| before + CLEAR_NS < at_ns);
        let held = self.held.iter().map(|held| held.code);
        let certain = settled && !self.unseen;
        let mods = certain.then(|| self.keymap.mods(held, code)).flatten();
        let label = match named {
            Some(name) => mods.unwrap_or_default().join(name),
            None => {
                let mods = mods.filter(|mods| mods.make_a_chord())?;
                mods.join(&self.keymap.chord_key(code, self.layout)?)
            }
        };
        let held = self.held.iter().filter(|_| mods.is_some());
        let claims = held.map(|held| Claim {
            device: held.device,
            code: held.code,
            released: false,
            up_ns: None,
        });
        Some(Pending {
            bare: named,
            claims: claims.collect(),
            ..Pending::typed(Shown::Chord(label), 1, at_ns)
        })
    }
}

/// Follows the keyboard the way an app would, for `All`.
pub(super) struct Typing {
    keymap: Keymap,
    layout: u32,
    state: xkb::State,
    /// Every key that is down, on whichever keyboard.
    down: BTreeSet<u16>,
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
    pub(super) fn new(keymap: Keymap) -> Self {
        let compose = compose_table(&keymap.context)
            .map(|table| xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS));
        Self {
            state: xkb::State::new(&keymap.map),
            down: BTreeSet::new(),
            keymap,
            layout: 0,
            compose,
            repeat: RepeatRate::default(),
            repeating: None,
            pending: Vec::new(),
        }
    }

    /// Caps Lock and Num Lock, which outlast a keymap.
    pub(super) fn locks(&self) -> (bool, bool) {
        let locked = |name: &str| {
            let state = &self.state;
            state.mod_name_is_active(name, xkb::STATE_MODS_LOCKED)
        };
        (locked(xkb::MOD_NAME_CAPS), locked(xkb::MOD_NAME_NUM))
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
        self.down.clear();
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
            // niri does not take a key that is down already for a press.
            Motion::Press if !self.down.insert(code) => (None, 0),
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
                if self.down.remove(&code) {
                    self.state.update_key(keycode(code), xkb::KeyDirection::Up);
                }
                if self.keymap.modifier(code).is_some()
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
        let shown = shown.map(|shown| Pending::typed(shown, times, at_ns));
        self.pending.extend(shown);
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
        let key = keycode(code);
        if self.state.key_get_one_sym(key).is_modifier_key() {
            return None;
        }
        let mods = self.keymap.active(&self.state, key).unwrap_or_default();
        let named = self.keymap.named(code);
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
