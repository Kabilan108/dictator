//! Keyboards in `/dev/input`, read without grabbing them.
//!
//! Every device has one owner. A device that can type is read here, buttons
//! and wheel included: libinput must never see a key. All other pointers
//! belong to `pointers`, unless libinput is not to be had.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::capture::clock::monotonic_ns;
use crate::capture::model::Button;
use crate::capture::protocol::KeyDisplay;

use super::keys::{DrawKey, KeyInput, Motion};
use super::pointers::Pointers;
use super::settings::InputSettings;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
/// Codes from here to `KEY_OK` are mouse, pen and gamepad buttons.
const BTN_MISC: u16 = 0x100;
const KEY_OK: u16 = 0x160;
const KEY_COUNT: usize = 0x300;
const LED_NUML: usize = 0;
const LED_CAPSL: usize = 1;
/// One notch in high-resolution wheel units.
pub(super) const NOTCH: f64 = 120.0;
/// What a device did. No `Debug`: it holds the key.
#[derive(Clone, Copy)]
pub(super) enum Input {
    Key(KeyInput),
    /// Some key other than the draw key went down, in `KeyDisplay::Off`.
    AnotherKey {
        at_ns: u64,
    },
    Button {
        button: Button,
        pressed: bool,
        at_ns: u64,
    },
    /// Notches; positive is right and down.
    Wheel {
        dx: f64,
        dy: f64,
        at_ns: u64,
    },
    /// The device went away or lost events: what it had down is not known.
    Lost {
        device: u32,
        at_ns: u64,
    },
    /// A keyboard's Caps Lock and Num Lock lights when it was opened.
    Locks {
        caps: bool,
        num: bool,
    },
}

impl Input {
    pub(super) fn at_ns(&self) -> u64 {
        match *self {
            Self::Key(KeyInput { at_ns, .. })
            | Self::AnotherKey { at_ns }
            | Self::Button { at_ns, .. }
            | Self::Wheel { at_ns, .. }
            | Self::Lost { at_ns, .. } => at_ns,
            Self::Locks { .. } => 0,
        }
    }
}

/// What every device did since the last look, to be taken in order of time.
#[derive(Default)]
pub(super) struct Batch {
    inputs: Vec<Input>,
    /// When a key other than a modifier last went down, not which. It stays
    /// from batch to batch.
    typed_ns: Option<u64>,
}

impl Batch {
    pub(super) fn push(&mut self, input: Input) {
        self.inputs.push(input);
    }

    pub(super) fn typed_ns(&self) -> Option<u64> {
        self.typed_ns
    }

    /// Hands out the inputs, oldest first, and wipes them.
    pub(super) fn take(&mut self, mut each: impl FnMut(Input)) {
        self.inputs.sort_by_key(Input::at_ns);
        for input in &mut self.inputs {
            each(std::mem::replace(input, Input::AnotherKey { at_ns: 0 }));
        }
        std::hint::black_box(&self.inputs);
        self.inputs.clear();
    }
}

/// Whether a key counts as typing to libinput, which lets modifiers pass.
fn is_typing(code: u16) -> bool {
    !matches!(code, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126 | 464)
}

/// The keys a node says it has.
#[derive(Clone, Copy, Default)]
struct Bits([u64; KEY_COUNT / 64]);

impl Bits {
    fn has(&self, code: u16) -> bool {
        self.0
            .get(usize::from(code) / 64)
            .is_some_and(|word| word >> (code % 64) & 1 == 1)
    }

    fn codes(self) -> impl Iterator<Item = u16> {
        (0..KEY_COUNT as u16).filter(move |&code| self.has(code))
    }
}

#[derive(Clone, Copy)]
struct RawInput {
    kind: u16,
    code: u16,
    value: i32,
    at_ns: u64,
}

/// One device's protocol state, apart from its file. It keeps no key.
#[derive(Default)]
struct Decoder {
    id: u32,
    fine_wheel: (bool, bool),
    dropping: bool,
    scope: Scope,
}

/// niri's `mouse` section, as far as it matters without libinput.
#[derive(Clone, Copy, Default)]
pub(super) struct MouseSettings {
    pub(super) off: bool,
    pub(super) left_handed: bool,
    pub(super) natural_scroll: bool,
}

/// Which devices to read, and what of them.
#[derive(Clone, Copy, Default)]
pub(super) struct Scope {
    /// In `Off` no key but the draw key gets past the decoder.
    pub(super) keys: KeyDisplay,
    pub(super) draw_key: DrawKey,
    /// Also those that only point, for want of libinput.
    pub(super) all_pointers: bool,
    pub(super) mouse: MouseSettings,
}

impl Decoder {
    fn decode(&mut self, event: RawInput, batch: &mut Batch) {
        let RawInput {
            kind,
            code,
            value,
            at_ns,
        } = event;
        let value_f = f64::from(value);
        match (kind, code) {
            (EV_SYN, SYN_DROPPED) => {
                self.dropping = true;
                batch.push(Input::Lost {
                    device: self.id,
                    at_ns: monotonic_ns(),
                });
            }
            (EV_SYN, SYN_REPORT) => self.dropping = false,
            _ if self.dropping => {}
            (EV_KEY, _) => self.key(code, value, at_ns, batch),
            (EV_REL, REL_WHEEL) if !self.fine_wheel.1 => self.wheel(0.0, -value_f, at_ns, batch),
            (EV_REL, REL_HWHEEL) if !self.fine_wheel.0 => self.wheel(value_f, 0.0, at_ns, batch),
            (EV_REL, REL_WHEEL_HI_RES) => self.wheel(0.0, -value_f / NOTCH, at_ns, batch),
            (EV_REL, REL_HWHEEL_HI_RES) => self.wheel(value_f / NOTCH, 0.0, at_ns, batch),
            _ => {}
        }
    }

    fn key(&self, code: u16, value: i32, at_ns: u64, batch: &mut Batch) {
        let motion = match value {
            0 => Motion::Release,
            1 => Motion::Press,
            _ => Motion::Repeat,
        };
        if (BTN_MISC..KEY_OK).contains(&code) {
            if motion != Motion::Repeat {
                self.button(code, motion == Motion::Press, at_ns, batch);
            }
            return;
        }
        if motion != Motion::Release && is_typing(code) {
            batch.typed_ns = batch.typed_ns.max(Some(at_ns));
        }
        if self.scope.keys != KeyDisplay::Off || code == self.scope.draw_key.0 {
            batch.push(Input::Key(KeyInput {
                device: self.id,
                code,
                motion,
                at_ns,
            }));
        } else if motion == Motion::Press {
            batch.push(Input::AnotherKey { at_ns });
        }
    }

    fn button(&self, code: u16, pressed: bool, at_ns: u64, batch: &mut Batch) {
        let mouse = self.scope.mouse;
        let button = match button(code) {
            Some(Button::Left) if mouse.left_handed => Some(Button::Right),
            Some(Button::Right) if mouse.left_handed => Some(Button::Left),
            button => button,
        };
        if let Some(button) = button.filter(|_| !mouse.off) {
            batch.push(Input::Button {
                button,
                pressed,
                at_ns,
            });
        }
    }

    fn wheel(&self, dx: f64, dy: f64, at_ns: u64, batch: &mut Batch) {
        let mouse = self.scope.mouse;
        let sign = if mouse.natural_scroll { -1.0 } else { 1.0 };
        if (dx != 0.0 || dy != 0.0) && !mouse.off {
            batch.push(Input::Wheel {
                dx: dx * sign,
                dy: dy * sign,
                at_ns,
            });
        }
    }
}

/// The buttons a recording knows.
pub(super) fn button(code: u16) -> Option<Button> {
    Some(match code {
        BTN_LEFT => Button::Left,
        BTN_RIGHT => Button::Right,
        BTN_MIDDLE => Button::Middle,
        _ => return None,
    })
}

struct Device {
    file: File,
    decoder: Decoder,
    kinds: Kinds,
}

/// What a device's node says it can do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Kinds {
    /// Has any key that is not a mouse, pen or gamepad button.
    pub(super) keyboard: bool,
    pub(super) pointer: bool,
}

impl Kinds {
    /// `None` when `fd` is not an input device.
    pub(super) fn of(fd: RawFd) -> Option<Self> {
        let mut keys = Bits::default();
        if !read_bits(fd, event_bits(EV_KEY), &mut keys.0) {
            return None;
        }
        Some(Self {
            keyboard: keys
                .codes()
                .any(|code| code != 0 && !(BTN_MISC..KEY_OK).contains(&code)),
            pointer: keys.has(BTN_LEFT) || moves(fd, REL_WHEEL),
        })
    }
}

fn moves(fd: RawFd, axis: u16) -> bool {
    let mut relative = [0_u64; 1];
    read_bits(fd, event_bits(EV_REL), &mut relative) && relative[0] >> axis & 1 == 1
}

enum Opened {
    Device(Box<Device>),
    Denied,
    /// Not an input device this slice reads, or gone again.
    Other,
}

impl Device {
    fn open(path: &Path, id: u32, scope: Scope, batch: &mut Batch) -> Opened {
        let file = match open_node(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Opened::Denied;
            }
            Err(_) => return Opened::Other,
        };
        let fd = file.as_raw_fd();
        let Some(kinds) = Kinds::of(fd) else {
            return Opened::Other;
        };
        if !kinds.keyboard && !(kinds.pointer && scope.all_pointers) {
            return Opened::Other;
        }
        let clock = libc::CLOCK_MONOTONIC;
        // SAFETY: EVIOCSCLOCKID reads one int through a valid pointer.
        if unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &raw const clock) } != 0 {
            // Without the right times nothing it says can be placed.
            return Opened::Other;
        }
        if kinds.keyboard && scope.keys == KeyDisplay::All {
            let (mut has_lights, mut lights) = ([0_u64; 1], [0_u64; 1]);
            read_bits(fd, event_bits(EV_LED), &mut has_lights);
            if has_lights[0] >> LED_CAPSL & 1 == 1 && read_bits(fd, EVIOCGLED_NR, &mut lights) {
                batch.push(Input::Locks {
                    caps: lights[0] >> LED_CAPSL & 1 == 1,
                    num: lights[0] >> LED_NUML & 1 == 1,
                });
            }
        }
        Opened::Device(Box::new(Self {
            decoder: Decoder {
                id,
                fine_wheel: (moves(fd, REL_HWHEEL_HI_RES), moves(fd, REL_WHEEL_HI_RES)),
                dropping: false,
                scope,
            },
            file,
            kinds,
        }))
    }

    /// Reads everything there is. False once the device is gone.
    fn read(&mut self, batch: &mut Batch) -> bool {
        const SIZE: usize = size_of::<libc::input_event>();
        let mut buffer = [0_u8; SIZE * 64];
        let alive = loop {
            let length = match self.file.read(&mut buffer) {
                Ok(0) => break false,
                Ok(length) => length,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => break error.kind() == io::ErrorKind::WouldBlock,
            };
            for bytes in buffer[..length].as_chunks::<SIZE>().0 {
                // SAFETY: `bytes` holds one whole input_event, a plain C
                // struct for which every bit pattern is valid.
                let raw = unsafe { bytes.as_ptr().cast::<libc::input_event>().read_unaligned() };
                let event = RawInput {
                    kind: raw.type_,
                    code: raw.code,
                    value: raw.value,
                    at_ns: raw.time.tv_sec as u64 * 1_000_000_000 + raw.time.tv_usec as u64 * 1_000,
                };
                self.decoder.decode(event, batch);
            }
        };
        // The keys just read must not stay on the stack.
        buffer.fill(0);
        std::hint::black_box(&buffer);
        alive
    }
}

/// Opens a node for reading only, without waiting for input.
pub(super) fn open_node(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// Every keyboard and pointer, including those plugged in later.
pub(super) struct Devices {
    directory: PathBuf,
    scope: Scope,
    pointers: Option<Pointers>,
    notices: Option<File>,
    open: HashMap<PathBuf, Device>,
    opened: u32,
    denied: bool,
}

impl Devices {
    /// Without `settings` libinput stays out of it.
    pub(super) fn open(
        directory: &Path,
        settings: Option<InputSettings>,
        keys: KeyDisplay,
        draw_key: DrawKey,
        batch: &mut Batch,
    ) -> Self {
        let mouse = settings.as_ref().map(|settings| MouseSettings {
            off: settings.mouse.off,
            left_handed: settings.mouse.left_handed,
            natural_scroll: settings.mouse.natural_scroll,
        });
        let pointers = settings.and_then(|settings| match Pointers::open(settings) {
            Ok(pointers) => Some(pointers),
            Err(error) => {
                tracing::warn!("Reading mice without libinput: {error}");
                None
            }
        });
        let mut devices = Self {
            directory: directory.to_owned(),
            scope: Scope {
                keys,
                draw_key,
                all_pointers: pointers.is_none(),
                mouse: mouse.unwrap_or_default(),
            },
            pointers,
            // Before the listing, so a device added in between is not missed.
            notices: watch(directory).ok(),
            open: HashMap::new(),
            opened: 0,
            denied: false,
        };
        let names: Vec<PathBuf> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        for path in names {
            devices.add(path, batch);
        }
        devices
    }

    /// Follows niri's `toggle-touchpad`.
    pub(super) fn set_touchpads(&mut self, on: bool) {
        if let Some(pointers) = &mut self.pointers {
            pointers.set_touchpads(on);
        }
    }

    /// What the recording goes without, ready to show.
    pub(super) fn warning(&self) -> Option<String> {
        let any = |kind: fn(&Kinds) -> bool| self.open.values().any(|device| kind(&device.kinds));
        let keyboard = any(|kinds| kinds.keyboard);
        let pointers = self.pointers.as_ref();
        let pointer = pointers.is_some_and(Pointers::any) || any(|kinds| kinds.pointer);
        let denied = self.denied || pointers.is_some_and(Pointers::denied);
        let missing = match (keyboard, pointer) {
            (true, true) => return None,
            (false, false) => "clicks, shown keys or draw key",
            (false, true) => "shown keys or draw key",
            (true, false) => "clicks",
        };
        if denied {
            Some(format!(
                "No permission to read {}, so this recording has no {missing}. \
                 Add your user to the \"input\" group and log in again.",
                self.directory.display()
            ))
        } else if keyboard || pointer {
            // A laptop without a mouse is nothing to warn about.
            None
        } else {
            Some(format!(
                "Found no keyboard or mouse in {}, so this recording has no {missing}.",
                self.directory.display()
            ))
        }
    }

    fn add(&mut self, path: PathBuf, batch: &mut Batch) {
        let is_event = |name: &OsStr| name.as_bytes().starts_with(b"event");
        if !path.file_name().is_some_and(is_event) || self.open.contains_key(&path) {
            return;
        }
        self.opened += 1;
        match Device::open(&path, self.opened, self.scope, batch) {
            Opened::Device(device) => {
                self.open.insert(path, *device);
            }
            Opened::Denied => self.denied = true,
            Opened::Other => {}
        }
    }

    /// Waits for input, `stop` or `timeout`, then collects what is there.
    /// `None` once `stop` is readable, or else a time up to which nothing is
    /// missing: the start of a look at every device that did not wait.
    pub(super) fn wait(
        &mut self,
        stop: RawFd,
        timeout: Option<Duration>,
        batch: &mut Batch,
    ) -> Option<u64> {
        let timeout_ms = timeout.map_or(-1, |timeout| {
            timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        if !self.collect(stop, timeout_ms, batch) {
            return None;
        }
        let looked_ns = monotonic_ns();
        self.collect(stop, 0, batch).then_some(looked_ns)
    }

    /// False to stop.
    fn collect(&mut self, stop: RawFd, timeout_ms: i32, batch: &mut Batch) -> bool {
        let paths: Vec<PathBuf> = self.open.keys().cloned().collect();
        let notices = self.notices.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let pointers = self.pointers.as_ref().map_or(-1, Pointers::raw_fd);
        let mut polled: Vec<libc::pollfd> = [stop, notices, pointers]
            .into_iter()
            .chain(paths.iter().map(|path| self.open[path].file.as_raw_fd()))
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `polled` is a valid array of the length passed.
        let ready = unsafe {
            libc::poll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if ready < 0 {
            return io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
        }
        if polled[0].revents != 0 {
            return false;
        }
        for (path, polled) in paths.iter().zip(&polled[3..]) {
            if polled.revents != 0
                && let Some(device) = self.open.get_mut(path)
                && !device.read(batch)
                && let Some(device) = self.open.remove(path)
            {
                batch.push(Input::Lost {
                    device: device.decoder.id,
                    at_ns: monotonic_ns(),
                });
            }
        }
        if polled[1].revents != 0 {
            for path in self.appeared() {
                // Its lights are off until niri sets them.
                let before = batch.inputs.len();
                self.add(path, batch);
                let mut added = batch.inputs.split_off(before);
                added.retain(|input| !matches!(input, Input::Locks { .. }));
                batch.inputs.append(&mut added);
            }
        }
        // After the keyboards, whose keys can silence a touchpad.
        if polled[2].revents != 0
            && let Some(pointers) = &mut self.pointers
            && let Err(error) = pointers.read(batch)
        {
            tracing::warn!("libinput stopped, and clicks with it: {error}");
            self.pointers = None;
        }
        true
    }

    fn appeared(&mut self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut buffer = [0_u8; 4096];
        while let Some(Ok(length @ 1..)) = self
            .notices
            .as_mut()
            .map(|notices| notices.read(&mut buffer))
        {
            let mut rest = &buffer[..length];
            while rest.len() >= size_of::<libc::inotify_event>() {
                // SAFETY: the kernel writes whole inotify_event records.
                let event = unsafe { rest.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
                let (record, tail) =
                    rest.split_at(size_of::<libc::inotify_event>() + event.len as usize);
                let name = &record[size_of::<libc::inotify_event>()..];
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                paths.push(self.directory.join(OsStr::from_bytes(&name[..end])));
                rest = tail;
            }
        }
        paths
    }
}

/// udev sets the group just after the node appears, so attribute changes count
/// as well.
fn watch(directory: &Path) -> io::Result<File> {
    let path = CString::new(directory.as_os_str().as_bytes())?;
    // SAFETY: plain system calls on a valid C string; the descriptor is owned
    // from here on.
    unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = File::from(OwnedFd::from_raw_fd(fd));
        if libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
}

const EV_LED: u16 = 0x11;
/// `_IOW('E', 0xa0, int)`.
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;
const EVIOCGLED_NR: u16 = 0x19;

fn event_bits(kind: u16) -> u16 {
    0x20 + kind
}

/// `_IOR('E', nr, words)`: the kernel fills in as many bits as fit.
fn read_bits(fd: RawFd, nr: u16, words: &mut [u64]) -> bool {
    let size = size_of_val(words) as libc::c_ulong;
    let request = 2 << 30 | size << 16 | 0x45 << 8 | libc::c_ulong::from(nr);
    // SAFETY: the request carries the size of `words`, which outlives the call.
    unsafe { libc::ioctl(fd, request, words.as_mut_ptr()) >= 0 }
}

#[cfg(test)]
mod tests {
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

    fn shortcuts() -> Decoder {
        Decoder {
            scope: Scope {
                keys: KeyDisplay::Shortcuts,
                ..Scope::default()
            },
            ..Decoder::default()
        }
    }

    fn told(batch: &mut Batch) -> Vec<String> {
        let mut out = Vec::new();
        batch.take(|input| {
            out.push(match input {
                Input::Key(KeyInput { code, motion, .. }) => {
                    let motion = match motion {
                        Motion::Press => "down",
                        Motion::Repeat => "repeat",
                        Motion::Release => "up",
                    };
                    format!("{motion} {code}")
                }
                Input::AnotherKey { .. } => "another key".into(),
                Input::Button {
                    button, pressed, ..
                } => format!("{button:?} {pressed}"),
                // Adding zero turns -0 into 0.
                Input::Wheel { dx, dy, .. } => format!("wheel {} {}", dx + 0.0, dy + 0.0),
                Input::Lost { .. } => "lost".into(),
                Input::Locks { .. } => "locks".into(),
            });
        });
        out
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
            scope: Scope {
                keys: KeyDisplay::Off,
                ..Scope::default()
            },
            ..Decoder::default()
        };
        assert_eq!(
            run(off, &events),
            ["another key", "another key", "down 97", "Left true"]
        );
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
        let mut told = run(shortcuts(), &events);
        told.sort();
        assert_eq!(told, ["down 29", "lost"]);
    }

    #[test]
    fn a_device_that_goes_away_is_lost() {
        let mut ends = [0; 2];
        // SAFETY: `ends` holds two descriptors, owned from here on.
        let (file, writer) = unsafe {
            assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK), 0);
            (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
        };
        let directory = tempfile::tempdir().unwrap();
        let mut batch = Batch::default();
        let mut devices = open(directory.path(), &mut batch);
        devices.open.insert(
            "event7".into(),
            Device {
                file,
                decoder: shortcuts(),
                kinds: Kinds::default(),
            },
        );
        let before = monotonic_ns();
        let looked = devices.wait(-1, Some(Duration::ZERO), &mut batch);
        assert!(looked.is_some_and(|looked| looked >= before));
        assert!(told(&mut batch).is_empty());
        drop(writer);
        devices.wait(-1, Some(Duration::from_secs(5)), &mut batch);
        assert_eq!(told(&mut batch), ["lost"]);
        assert!(devices.open.is_empty());
    }

    fn open(directory: &Path, batch: &mut Batch) -> Devices {
        let draw_key = DrawKey::default();
        Devices::open(directory, None, KeyDisplay::Shortcuts, draw_key, batch)
    }

    #[test]
    fn a_directory_without_devices_warns_and_picks_up_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("event0"), b"not a device").unwrap();
        let mut batch = Batch::default();
        let mut devices = open(directory.path(), &mut batch);
        assert!(devices.warning().unwrap().contains("no clicks"));
        std::fs::write(directory.path().join("event1"), b"").unwrap();
        let looked = devices.wait(-1, Some(Duration::from_secs(5)), &mut batch);
        assert!(looked.is_some() && devices.open.is_empty());
        assert!(told(&mut batch).is_empty());
    }

    #[test]
    fn unreadable_devices_say_how_to_fix_it() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let node = directory.path().join("event0");
        std::fs::write(&node, b"").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&node).is_ok() {
            return;
        }
        let devices = open(directory.path(), &mut Batch::default());
        assert!(devices.warning().unwrap().contains("\"input\" group"));
    }
}
