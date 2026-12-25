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

use super::keys::{KeyInput, Motion, is_typing};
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
/// How often one wait goes back for events that came in meanwhile.
const ROUNDS: usize = 16;

/// What a device did. No `Debug`: it holds the key.
#[derive(Clone, Copy)]
pub(super) enum Input {
    Key(KeyInput),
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
    /// A keyboard's Caps Lock and Num Lock lights when it was opened.
    Locks {
        caps: bool,
        num: bool,
    },
}

impl Input {
    fn at_ns(&self) -> u64 {
        match *self {
            Self::Key(KeyInput { at_ns, .. })
            | Self::Button { at_ns, .. }
            | Self::Wheel { at_ns, .. } => at_ns,
            Self::Locks { .. } => 0,
        }
    }
}

/// What every device did since the last look, to be taken in order of time.
#[derive(Default)]
pub(super) struct Batch {
    inputs: Vec<Input>,
    /// A device lost events or went away, so for this batch it is not known
    /// which modifiers were down when.
    uncertain: bool,
    /// When a key other than a modifier last went down, not which. It stays
    /// from batch to batch.
    typed_ns: Option<u64>,
}

impl Batch {
    pub(super) fn push(&mut self, input: Input) {
        if let Input::Key(KeyInput {
            code,
            motion: Motion::Press | Motion::Repeat,
            at_ns,
            ..
        }) = input
            && is_typing(code)
        {
            self.typed_ns = self.typed_ns.max(Some(at_ns));
        }
        self.inputs.push(input);
    }

    pub(super) fn typed_ns(&self) -> Option<u64> {
        self.typed_ns
    }

    pub(super) fn is_certain(&self) -> bool {
        !self.uncertain
    }

    /// Hands out the inputs, oldest first, and wipes them.
    pub(super) fn take(&mut self, mut each: impl FnMut(Input)) {
        self.inputs.sort_by_key(Input::at_ns);
        for input in &mut self.inputs {
            each(std::mem::replace(
                input,
                Input::Locks {
                    caps: false,
                    num: false,
                },
            ));
        }
        std::hint::black_box(&self.inputs);
        self.inputs.clear();
        self.uncertain = false;
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Bits([u64; KEY_COUNT / 64]);

impl Bits {
    fn and(mut self, other: &Self) -> Self {
        for (word, other) in self.0.iter_mut().zip(other.0) {
            *word &= other;
        }
        self
    }

    fn has(&self, code: u16) -> bool {
        self.0
            .get(usize::from(code) / 64)
            .is_some_and(|word| word >> (code % 64) & 1 == 1)
    }

    fn set(&mut self, code: u16, on: bool) {
        if let Some(word) = self.0.get_mut(usize::from(code) / 64) {
            *word = *word & !(1 << (code % 64)) | u64::from(on) << (code % 64);
        }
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

/// One device's protocol state, apart from its file.
#[derive(Default)]
struct Decoder {
    id: u32,
    /// The keys and buttons whose being down matters later. Of the others
    /// nothing is kept.
    watched: Bits,
    /// Which of those are down, so an unplugged keyboard cannot leave Ctrl
    /// stuck.
    down: Bits,
    fine_wheel: (bool, bool),
    dropping: bool,
    mouse: MouseSettings,
}

/// niri's `mouse` section, as far as it matters without libinput.
#[derive(Clone, Copy, Default)]
pub(super) struct MouseSettings {
    pub(super) off: bool,
    pub(super) left_handed: bool,
    pub(super) natural_scroll: bool,
}

/// Which devices to read, and how.
#[derive(Clone, Copy, Default)]
pub(super) struct Scope {
    /// Also those that only point, for want of libinput.
    pub(super) all_pointers: bool,
    pub(super) mouse: MouseSettings,
}

impl Decoder {
    /// Decodes what one read returned. After lost events the kernel's own
    /// idea of what is down replaces the rest: it already includes it.
    /// `held` asks for that.
    fn decode(
        &mut self,
        events: impl Iterator<Item = RawInput>,
        held: impl FnOnce() -> Option<Bits>,
        batch: &mut Batch,
    ) {
        for event in events {
            let RawInput {
                kind,
                code,
                value,
                at_ns,
            } = event;
            match (kind, code) {
                (EV_SYN, SYN_DROPPED) => self.dropping = true,
                (EV_SYN, SYN_REPORT) if self.dropping => {
                    self.dropping = false;
                    batch.uncertain = true;
                    self.resync(held().unwrap_or_default(), at_ns, batch);
                    return;
                }
                _ if self.dropping => {}
                (EV_KEY, _) => self.key(code, value, at_ns, batch),
                (EV_REL, REL_WHEEL) if !self.fine_wheel.1 => {
                    self.wheel(0.0, -f64::from(value), at_ns, batch);
                }
                (EV_REL, REL_HWHEEL) if !self.fine_wheel.0 => {
                    self.wheel(f64::from(value), 0.0, at_ns, batch);
                }
                (EV_REL, REL_WHEEL_HI_RES) => {
                    self.wheel(0.0, -f64::from(value) / NOTCH, at_ns, batch);
                }
                (EV_REL, REL_HWHEEL_HI_RES) => {
                    self.wheel(f64::from(value) / NOTCH, 0.0, at_ns, batch);
                }
                _ => {}
            }
        }
        batch.uncertain |= self.dropping;
    }

    fn key(&mut self, code: u16, value: i32, at_ns: u64, batch: &mut Batch) {
        let motion = match value {
            0 => Motion::Release,
            1 => Motion::Press,
            _ => Motion::Repeat,
        };
        if motion != Motion::Repeat && self.watched.has(code) {
            self.down.set(code, motion == Motion::Press);
        }
        match (code, motion) {
            (BTN_LEFT | BTN_RIGHT | BTN_MIDDLE, Motion::Press | Motion::Release) => {
                let button = match button(code) {
                    Some(Button::Left) if self.mouse.left_handed => Some(Button::Right),
                    Some(Button::Right) if self.mouse.left_handed => Some(Button::Left),
                    button => button,
                };
                if let Some(button) = button.filter(|_| !self.mouse.off) {
                    batch.push(Input::Button {
                        button,
                        pressed: motion == Motion::Press,
                        at_ns,
                    });
                }
            }
            (BTN_MISC..KEY_OK, _) => {}
            _ => batch.push(self.key_input(code, motion, at_ns)),
        }
    }

    fn key_input(&self, code: u16, motion: Motion, at_ns: u64) -> Input {
        Input::Key(KeyInput {
            device: self.id,
            code,
            motion,
            at_ns,
        })
    }

    fn wheel(&self, dx: f64, dy: f64, at_ns: u64, batch: &mut Batch) {
        let sign = if self.mouse.natural_scroll { -1.0 } else { 1.0 };
        if (dx != 0.0 || dy != 0.0) && !self.mouse.off {
            batch.push(Input::Wheel {
                dx: dx * sign,
                dy: dy * sign,
                at_ns,
            });
        }
    }

    /// Lets go of what came up unseen, then reports what went down unseen as
    /// already down: which came first is not known.
    fn resync(&mut self, now: Bits, at_ns: u64, batch: &mut Batch) {
        let now = now.and(&self.watched);
        let before = self.down;
        for code in before.codes().filter(|&code| !now.has(code)) {
            self.key(code, 0, at_ns, batch);
        }
        for code in now.codes().filter(|&code| !before.has(code)) {
            self.down.set(code, true);
            if !(BTN_MISC..KEY_OK).contains(&code) {
                batch.push(self.key_input(code, Motion::AlreadyDown, at_ns));
            }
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
    /// The kernel stamps events with the monotonic clock.
    monotonic: bool,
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
    fn open(path: &Path, id: u32, watched: Bits, scope: Scope, batch: &mut Batch) -> Opened {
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
        let monotonic = unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &raw const clock) } == 0;
        let mut device = Self {
            file,
            decoder: Decoder {
                id,
                watched,
                fine_wheel: (moves(fd, REL_HWHEEL_HI_RES), moves(fd, REL_WHEEL_HI_RES)),
                mouse: scope.mouse,
                ..Decoder::default()
            },
            monotonic,
            kinds,
        };
        if kinds.keyboard {
            let mut lights = [0_u64; 1];
            let mut has_lights = [0_u64; 1];
            read_bits(fd, event_bits(EV_LED), &mut has_lights);
            if has_lights[0] >> LED_CAPSL & 1 == 1 && read_bits(fd, EVIOCGLED_NR, &mut lights) {
                batch.push(Input::Locks {
                    caps: lights[0] >> LED_CAPSL & 1 == 1,
                    num: lights[0] >> LED_NUML & 1 == 1,
                });
            }
        }
        let held = held_keys(fd, &watched).unwrap_or_default();
        device.decoder.resync(held, monotonic_ns(), batch);
        Opened::Device(Box::new(device))
    }

    /// False once the device is gone.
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
            let monotonic = self.monotonic;
            let events = buffer[..length].as_chunks::<SIZE>().0.iter().map(|bytes| {
                // SAFETY: `bytes` holds one whole input_event, a plain C
                // struct for which every bit pattern is valid.
                let raw = unsafe { bytes.as_ptr().cast::<libc::input_event>().read_unaligned() };
                RawInput {
                    kind: raw.type_,
                    code: raw.code,
                    value: raw.value,
                    at_ns: if monotonic {
                        raw.time.tv_sec as u64 * 1_000_000_000 + raw.time.tv_usec as u64 * 1_000
                    } else {
                        monotonic_ns()
                    },
                }
            });
            let fd = self.file.as_raw_fd();
            let watched = self.decoder.watched;
            self.decoder
                .decode(events, || held_keys(fd, &watched), batch);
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
    watched: Bits,
    denied: bool,
}

impl Devices {
    /// `keys` are the ones to follow while they are down, besides buttons.
    /// Without `settings` libinput stays out of it.
    pub(super) fn open(
        directory: &Path,
        settings: Option<InputSettings>,
        keys: impl Iterator<Item = u16>,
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
                all_pointers: pointers.is_none(),
                mouse: mouse.unwrap_or_default(),
            },
            pointers,
            // Before the listing, so a device added in between is not missed.
            notices: watch(directory).ok(),
            open: HashMap::new(),
            opened: 0,
            watched: watched(keys),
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

    /// Follows these keys from now on; true when they are others than before,
    /// as after a change of layout.
    pub(super) fn follow(&mut self, keys: impl Iterator<Item = u16>, batch: &mut Batch) -> bool {
        let watched = watched(keys);
        if watched == self.watched {
            return false;
        }
        self.watched = watched;
        batch.uncertain = true;
        for device in self.open.values_mut() {
            device.decoder.watched = watched;
            device.decoder.down = device.decoder.down.and(&watched);
            let held = held_keys(device.file.as_raw_fd(), &watched).unwrap_or_default();
            device.decoder.resync(held, monotonic_ns(), batch);
        }
        true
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
        match Device::open(&path, self.opened, self.watched, self.scope, batch) {
            Opened::Device(device) => {
                self.open.insert(path, *device);
            }
            Opened::Denied => self.denied = true,
            Opened::Other => {}
        }
    }

    /// Waits for input, `stop` or `timeout`, then collects what is there.
    /// False once `stop` is readable.
    ///
    /// It goes back until a look at every device finds nothing. An event that
    /// happened before one already collected was queued before it too, so by
    /// then none is missing, and the batch can be put in order.
    pub(super) fn wait(
        &mut self,
        stop: RawFd,
        timeout: Option<Duration>,
        batch: &mut Batch,
    ) -> bool {
        let mut timeout_ms = timeout.map_or(-1, |timeout| {
            timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        for _ in 0..ROUNDS {
            match self.collect(stop, timeout_ms, batch) {
                Look::Found => timeout_ms = 0,
                Look::Nothing => return true,
                Look::Stopped => return false,
            }
        }
        batch.uncertain = true;
        true
    }

    fn collect(&mut self, stop: RawFd, timeout_ms: i32, batch: &mut Batch) -> Look {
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
            return match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => Look::Found,
                _ => Look::Stopped,
            };
        }
        if polled[0].revents != 0 {
            return Look::Stopped;
        }
        for (path, polled) in paths.iter().zip(&polled[3..]) {
            if polled.revents != 0
                && let Some(device) = self.open.get_mut(path)
                && !device.read(batch)
                && let Some(mut device) = self.open.remove(path)
            {
                batch.uncertain = true;
                device
                    .decoder
                    .resync(Bits::default(), monotonic_ns(), batch);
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
        if ready == 0 {
            Look::Nothing
        } else {
            Look::Found
        }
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

enum Look {
    Found,
    Nothing,
    Stopped,
}

fn watched(keys: impl Iterator<Item = u16>) -> Bits {
    let mut watched = Bits::default();
    for code in keys.chain([BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]) {
        watched.set(code, true);
    }
    watched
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
const EVIOCGKEY_NR: u16 = 0x18;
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

/// Which of `watched` are down. The kernel tells of every key; the others are
/// wiped here.
fn held_keys(fd: RawFd, watched: &Bits) -> Option<Bits> {
    let mut all = Bits::default();
    let held = read_bits(fd, EVIOCGKEY_NR, &mut all.0).then(|| all.and(watched));
    all.0.fill(0);
    std::hint::black_box(&all);
    held
}

#[cfg(test)]
mod tests {
    use super::super::keys::tests::confirmed;
    use super::super::keys::{DrawKey, KeyTracker, Showing, Shown};
    use super::*;
    use crate::capture::protocol::KeyDisplay;

    const CTRL: u16 = 29;
    const A: u16 = 30;

    fn raw(kind: u16, code: u16, value: i32) -> RawInput {
        RawInput {
            kind,
            code,
            value,
            at_ns: 5,
        }
    }

    fn keys(codes: &[u16]) -> Bits {
        watched(codes.iter().copied())
    }

    fn decoder() -> Decoder {
        Decoder {
            watched: keys(&[CTRL]),
            ..Decoder::default()
        }
    }

    fn run(decoder: &mut Decoder, events: &[RawInput], held: Bits) -> Vec<String> {
        let mut batch = Batch::default();
        decoder.decode(events.iter().copied(), || Some(held), &mut batch);
        let mut out = Vec::new();
        batch.take(|input| {
            out.push(match input {
                Input::Key(KeyInput { code, motion, .. }) => {
                    let motion = match motion {
                        Motion::Press => "down",
                        Motion::Repeat => "repeat",
                        Motion::Release => "up",
                        Motion::AlreadyDown => "already",
                    };
                    format!("{motion} {code}")
                }
                Input::Button {
                    button, pressed, ..
                } => format!("{button:?} {pressed}"),
                // Adding zero turns -0 into 0.
                Input::Wheel { dx, dy, .. } => format!("wheel {} {}", dx + 0.0, dy + 0.0),
                Input::Locks { .. } => "locks".into(),
            });
        });
        out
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
        assert_eq!(
            run(&mut decoder(), &events, Bits::default()),
            [
                "down 30",
                "repeat 30",
                "up 30",
                "Right true",
                "wheel 0 1",
                "wheel 1 0"
            ]
        );
    }

    #[test]
    fn a_mouse_that_can_type_still_follows_niris_mouse_settings() {
        let events = [raw(EV_KEY, BTN_RIGHT, 1), raw(EV_REL, REL_WHEEL, -1)];
        let run_with = |mouse| {
            let mut decoder = Decoder { mouse, ..decoder() };
            run(&mut decoder, &events, Bits::default())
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
        let mut decoder = Decoder {
            fine_wheel: (false, true),
            ..decoder()
        };
        let events = [
            raw(EV_REL, REL_WHEEL_HI_RES, 60),
            raw(EV_REL, REL_WHEEL_HI_RES, 60),
            raw(EV_REL, REL_WHEEL, 1),
        ];
        assert_eq!(
            run(&mut decoder, &events, Bits::default()),
            ["wheel 0 -0.5", "wheel 0 -0.5"]
        );
    }

    #[test]
    fn lost_events_let_go_of_ctrl_and_never_replay_typing() {
        let mut decoder = decoder();
        run(&mut decoder, &[raw(EV_KEY, CTRL, 1)], Bits::default());
        let events = [
            raw(EV_SYN, SYN_DROPPED, 0),
            raw(EV_KEY, 31, 1),
            raw(EV_SYN, SYN_REPORT, 0),
            raw(EV_KEY, A, 0),
        ];
        assert_eq!(run(&mut decoder, &events, keys(&[A])), ["up 29"]);
    }

    const C: u16 = 46;
    const ENTER: u16 = 28;

    /// The chords `Shortcuts` shows for a batch.
    fn chords(tracker: &mut KeyTracker, batch: &mut Batch) -> Vec<String> {
        let showing = Showing {
            mode: KeyDisplay::Shortcuts,
            draw_key: DrawKey::default(),
            certain: batch.is_certain(),
        };
        let mut seen = Vec::new();
        batch.take(|input| {
            if let Input::Key(input) = input
                && let Some((Shown::Chord(label), _)) = tracker.key(input, showing)
            {
                seen.push(label);
            }
        });
        seen
    }

    /// A device whose events come down a pipe.
    fn piped(events: &[RawInput]) -> (Device, File) {
        use std::io::Write;
        let mut ends = [0; 2];
        // SAFETY: `ends` holds two descriptors, owned from here on.
        let (read, mut write) = unsafe {
            assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK), 0);
            (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
        };
        for event in events {
            let raw = libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: (event.at_ns / 1_000) as i64,
                },
                type_: event.kind,
                code: event.code,
                value: event.value,
            };
            // SAFETY: input_event is plain data without padding.
            let bytes = unsafe {
                std::slice::from_raw_parts((&raw const raw).cast::<u8>(), size_of_val(&raw))
            };
            write.write_all(bytes).unwrap();
        }
        let device = Device {
            file: read,
            decoder: decoder(),
            monotonic: true,
            kinds: Kinds::default(),
        };
        (device, write)
    }

    fn at(code: u16, value: i32, us: u64) -> RawInput {
        RawInput {
            kind: EV_KEY,
            code,
            value,
            at_ns: us * 1_000,
        }
    }

    fn plugged(keyboards: Vec<Device>) -> Devices {
        let mut devices = Devices {
            directory: PathBuf::new(),
            scope: Scope::default(),
            pointers: None,
            notices: None,
            open: HashMap::new(),
            opened: 0,
            watched: keys(&[CTRL]),
            denied: false,
        };
        for mut keyboard in keyboards {
            devices.opened += 1;
            keyboard.decoder.id = devices.opened;
            let name = format!("keyboard {}", devices.opened);
            devices.open.insert(name.into(), keyboard);
        }
        devices
    }

    #[test]
    fn a_press_from_before_a_resync_is_not_counted_twice() {
        let mut tracker = confirmed("us", "");
        let mut decoder = decoder();
        let mut batch = Batch::default();
        let stale = [
            raw(EV_SYN, SYN_DROPPED, 0),
            raw(EV_SYN, SYN_REPORT, 0),
            raw(EV_KEY, CTRL, 1),
            raw(EV_SYN, SYN_REPORT, 0),
        ];
        decoder.decode(stale.into_iter(), || Some(keys(&[CTRL])), &mut batch);
        assert!(chords(&mut tracker, &mut batch).is_empty());
        let later = [raw(EV_KEY, C, 1), raw(EV_KEY, C, 0), raw(EV_KEY, CTRL, 0)];
        decoder.decode(later.into_iter(), || None, &mut batch);
        assert_eq!(chords(&mut tracker, &mut batch), ["Ctrl+C"]);
        decoder.decode([raw(EV_KEY, C, 1)].into_iter(), || None, &mut batch);
        assert!(chords(&mut tracker, &mut batch).is_empty());
    }

    #[test]
    fn two_keyboards_are_read_in_the_order_of_their_events() {
        for _ in 0..20 {
            let (first, _first) = piped(&[at(CTRL, 1, 10), at(CTRL, 0, 20)]);
            let (second, _second) = piped(&[at(C, 1, 30)]);
            let mut devices = plugged(vec![first, second]);
            let mut batch = Batch::default();
            assert!(devices.wait(-1, Some(Duration::ZERO), &mut batch));
            assert!(batch.is_certain());
            assert!(chords(&mut confirmed("us", ""), &mut batch).is_empty());
        }
    }

    #[test]
    fn a_chord_across_two_keyboards_shows() {
        let (first, _first) = piped(&[at(CTRL, 1, 10)]);
        let (second, _second) = piped(&[at(C, 1, 30)]);
        let mut batch = Batch::default();
        plugged(vec![first, second]).wait(-1, Some(Duration::ZERO), &mut batch);
        assert_eq!(chords(&mut confirmed("us", ""), &mut batch), ["Ctrl+C"]);
    }

    /// Its Ctrl may have come up before or after the other keyboard's `c`.
    #[test]
    fn chords_are_not_guessed_while_a_keyboard_is_lost_or_catching_up() {
        let lost = [raw(EV_SYN, SYN_DROPPED, 0)];
        for unplugged in [false, true] {
            let mut tracker = confirmed("us", "");
            let mut batch = Batch::default();
            let (first, kept) = piped(&[at(CTRL, 1, 10)]);
            let mut devices = plugged(vec![first]);
            devices.wait(-1, Some(Duration::ZERO), &mut batch);
            assert!(chords(&mut tracker, &mut batch).is_empty());
            let (second, _second) = piped(&[at(C, 1, 30), at(ENTER, 1, 40)]);
            devices.open.insert("second".into(), second);
            if unplugged {
                drop(kept);
            } else {
                let first = devices.open.get_mut(Path::new("keyboard 1")).unwrap();
                first.decoder.decode(lost.into_iter(), || None, &mut batch);
            }
            devices.wait(-1, Some(Duration::ZERO), &mut batch);
            assert_eq!(chords(&mut tracker, &mut batch), ["Ctrl+Enter"]);
        }
    }

    #[test]
    fn a_hidden_key_is_not_remembered_as_down() {
        let mut decoder = decoder();
        run(
            &mut decoder,
            &[raw(EV_KEY, A, 1), raw(EV_KEY, CTRL, 1)],
            Bits::default(),
        );
        assert!(!decoder.down.has(A));
        assert!(decoder.down.has(CTRL));
    }

    #[test]
    fn a_directory_without_devices_warns_and_picks_up_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("event0"), b"not a device").unwrap();
        let mut batch = Batch::default();
        let mut devices = Devices::open(directory.path(), None, std::iter::empty(), &mut batch);
        assert!(devices.warning().unwrap().contains("no clicks"));
        std::fs::write(directory.path().join("event1"), b"").unwrap();
        assert!(devices.wait(-1, Some(Duration::from_secs(5)), &mut batch));
        assert!(devices.open.is_empty());
        assert!(batch.inputs.is_empty());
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
        let devices = Devices::open(
            directory.path(),
            None,
            std::iter::empty(),
            &mut Batch::default(),
        );
        assert!(devices.warning().unwrap().contains("\"input\" group"));
    }
}
