//! Keyboards in `/dev/input`, read without grabbing them.
//!
//! Every device has one owner. A device that can type is read here, buttons
//! and wheel included: libinput must never see a key. All other pointers
//! belong to `pointers`.
//!
//! Keys count only from physical keyboards on niri's seat, and from keyd's
//! virtual keyboard, which is what niri itself reads when keyd is in use:
//! keyd grabs the real keyboards, so those are silent here. What remains is
//! that a slow keyd macro, or a program that forges keyd's identity through
//! `/dev/uinput`, could press a modifier and a key the user did not.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::capture::clock::monotonic_ns;
use crate::capture::model::Button;
use crate::capture::protocol::KeyDisplay;

use super::keys::{DrawKey, KeyInput, Motion};
use super::live::KeyGate;
use super::pointers::Pointers;
use super::settings::{InputSettings, Section};

/// Lets every virtual keyboard count. For tests in a throwaway session only.
const ALLOW_VIRTUAL: &str = "DICTATOR_CAPTURE_ALLOW_VIRTUAL_KEYBOARDS";

/// What ydotool types with.
const YDOTOOL: &str = "ydotoold virtual device";

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_LED: u16 = 0x11;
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
    /// From a keyboard that does not count, only releases come.
    Key(KeyInput),
    /// Some key other than the draw key went down, in `KeyDisplay::Off`.
    AnotherKey {
        /// Not a modifier.
        types: bool,
        at_ns: u64,
    },
    Button {
        button: Button,
        pressed: bool,
        touchpad: bool,
        at_ns: u64,
    },
    /// Notches; positive is right and down.
    Wheel {
        dx: f64,
        dy: f64,
        touchpad: bool,
        at_ns: u64,
    },
    /// A keyboard went away or lost events: what it had down is not known.
    Lost { device: u32, at_ns: u64 },
    /// A keyboard's Caps Lock and Num Lock lights when it was opened.
    Locks { caps: bool, num: bool },
}

impl Input {
    pub(super) fn at_ns(&self) -> u64 {
        match *self {
            Self::Key(KeyInput { at_ns, .. })
            | Self::AnotherKey { at_ns, .. }
            | Self::Button { at_ns, .. }
            | Self::Wheel { at_ns, .. }
            | Self::Lost { at_ns, .. } => at_ns,
            Self::Locks { .. } => 0,
        }
    }
}

/// What came in with one look.
#[derive(Default)]
pub(super) struct Batch {
    pub(super) inputs: Vec<Input>,
    /// niri may hear a keyboard that is not read here.
    pub(super) unseen: bool,
    /// There is a keyboard whose keys count.
    pub(super) keyboard: bool,
}

/// Whether a key counts as typing to libinput, which lets modifiers pass.
pub(super) fn is_typing(code: u16) -> bool {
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
}

/// What a device is to niri and to this, from udev and sysfs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Identity {
    seat: String,
    /// libinput, and so niri, leaves it alone.
    ignored: bool,
    /// Has keys as far as libinput is concerned, be it only a few.
    has_keys: bool,
    keyboard: bool,
    is_virtual: bool,
    /// Has the name and the ids keyd gives its keyboard.
    keyd: bool,
    /// Only types for programs, so no real keyboard is behind it.
    injects: bool,
}

/// How far a device's keys can be believed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Standing {
    /// Its presses count.
    Counts,
    /// niri hears it, so it can end a key, but it cannot start one here.
    #[default]
    OnlyEnds,
}

impl Identity {
    fn of(device: &udev::Device) -> Self {
        let property = |name| device.property_value(name).and_then(|value| value.to_str());
        // The kernel's own record of the device, beside its event node.
        let parent = device.parent();
        let attribute = |name| {
            let value = parent.as_ref()?.attribute_value(name)?;
            Some(value.to_str()?.trim().to_owned())
        };
        let is = |name| property(name) == Some("1");
        let is_virtual = device.syspath().starts_with("/sys/devices/virtual");
        Self {
            seat: property("ID_SEAT").unwrap_or("seat0").to_owned(),
            ignored: property("LIBINPUT_IGNORE_DEVICE").is_some_and(|value| value != "0"),
            has_keys: is("ID_INPUT_KEY") || is("ID_INPUT_KEYBOARD"),
            keyboard: is("ID_INPUT_KEYBOARD"),
            is_virtual,
            keyd: is_virtual
                && attribute("name").as_deref() == Some("keyd virtual keyboard")
                && attribute("id/vendor").as_deref() == Some("0fac")
                && attribute("id/product").as_deref() == Some("0ade"),
            injects: is_virtual && attribute("name").as_deref() == Some(YDOTOOL),
        }
    }

    /// `keyds` is how many devices look like keyd's keyboard: of two, one is
    /// not.
    fn standing(&self, keyds: usize, allow_virtual: bool) -> Standing {
        let believed = !self.is_virtual || allow_virtual || self.keyd && keyds == 1;
        if self.keyboard && believed {
            Standing::Counts
        } else {
            Standing::OnlyEnds
        }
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
    standing: Standing,
    fine_wheel: (bool, bool),
    dropping: bool,
    scope: Scope,
}

/// niri's `mouse` section, as far as it matters without libinput.
#[derive(Clone, Copy, Default)]
struct MouseSettings {
    off: bool,
    left_handed: bool,
    natural_scroll: bool,
}

impl MouseSettings {
    fn of(section: &Section) -> Self {
        Self {
            off: section.off,
            left_handed: section.left_handed,
            natural_scroll: section.natural_scroll,
        }
    }
}

/// What to read of the devices.
#[derive(Clone, Default)]
struct Scope {
    /// In `Off` no key but the draw key gets past the decoder.
    keys: KeyGate,
    draw_key: DrawKey,
    mouse: MouseSettings,
}

impl Decoder {
    fn decode(&mut self, event: RawInput, batch: &mut Batch) {
        let RawInput {
            kind,
            code,
            value,
            at_ns,
        } = event;
        let turned = f64::from(value);
        match (kind, code) {
            (EV_SYN, SYN_DROPPED) => {
                self.dropping = true;
                batch.inputs.push(self.lost());
            }
            (EV_SYN, SYN_REPORT) => self.dropping = false,
            _ if self.dropping => {}
            (EV_KEY, _) => self.key(code, value, at_ns, batch),
            (EV_REL, REL_WHEEL) if !self.fine_wheel.1 => self.wheel(0.0, -turned, at_ns, batch),
            (EV_REL, REL_HWHEEL) if !self.fine_wheel.0 => self.wheel(turned, 0.0, at_ns, batch),
            (EV_REL, REL_WHEEL_HI_RES) => self.wheel(0.0, -turned / NOTCH, at_ns, batch),
            (EV_REL, REL_HWHEEL_HI_RES) => self.wheel(turned / NOTCH, 0.0, at_ns, batch),
            _ => {}
        }
    }

    fn lost(&self) -> Input {
        Input::Lost {
            device: self.id,
            at_ns: monotonic_ns(),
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
        let counts = self.standing == Standing::Counts;
        if !counts && motion != Motion::Release {
            return;
        }
        if self.scope.keys.display() != KeyDisplay::Off || self.scope.draw_key.0 == code {
            batch.inputs.push(Input::Key(KeyInput {
                device: self.id,
                code,
                motion,
                at_ns,
            }));
        } else if motion == Motion::Press {
            batch.inputs.push(Input::AnotherKey {
                types: is_typing(code),
                at_ns,
            });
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
            batch.inputs.push(Input::Button {
                button,
                pressed,
                touchpad: false,
                at_ns,
            });
        }
    }

    fn wheel(&self, dx: f64, dy: f64, at_ns: u64, batch: &mut Batch) {
        let mouse = self.scope.mouse;
        let sign = if mouse.natural_scroll { -1.0 } else { 1.0 };
        if (dx != 0.0 || dy != 0.0) && !mouse.off {
            batch.inputs.push(Input::Wheel {
                dx: dx * sign,
                dy: dy * sign,
                touchpad: false,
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
            keyboard: (1..BTN_MISC)
                .chain(KEY_OK..KEY_COUNT as u16)
                .any(|code| keys.has(code)),
            pointer: keys.has(BTN_LEFT) || moves(fd, REL_WHEEL),
        })
    }
}

fn moves(fd: RawFd, axis: u16) -> bool {
    let mut relative = [0_u64; 1];
    read_bits(fd, event_bits(EV_REL), &mut relative) && relative[0] >> axis & 1 == 1
}

struct Device {
    node: PathBuf,
    identity: Identity,
    file: File,
    /// Only asked which keys are down, to confirm a shortcut. Asking `file`
    /// would throw away the events that wait in it.
    state: Option<File>,
    decoder: Decoder,
    kinds: Kinds,
}

impl Device {
    /// `None` for a device that is not read here.
    fn open(
        node: PathBuf,
        identity: Identity,
        decoder: Decoder,
        batch: &mut Batch,
    ) -> io::Result<Option<Self>> {
        let file = open_node(&node)?;
        let fd = file.as_raw_fd();
        let kinds = Kinds::of(fd).ok_or_else(io::Error::last_os_error)?;
        if !kinds.keyboard {
            return Ok(None);
        }
        let clock = libc::CLOCK_MONOTONIC;
        // SAFETY: EVIOCSCLOCKID reads one int through a valid pointer.
        if unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &raw const clock) } != 0 {
            // Without the right times nothing it says can be placed.
            return Err(io::Error::last_os_error());
        }
        if decoder.scope.keys.display() == KeyDisplay::All && identity.keyboard {
            let (mut has_lights, mut lights) = ([0_u64; 1], [0_u64; 1]);
            read_bits(fd, event_bits(EV_LED), &mut has_lights);
            if has_lights[0] >> LED_CAPSL & 1 == 1 && read_bits(fd, EVIOCGLED_NR, &mut lights) {
                batch.inputs.push(Input::Locks {
                    caps: lights[0] >> LED_CAPSL & 1 == 1,
                    num: lights[0] >> LED_NUML & 1 == 1,
                });
            }
        }
        // In every mode, because shortcuts can be turned on later.
        let state = Some(open_deaf(&node)?);
        let fine_wheel = (moves(fd, REL_HWHEEL_HI_RES), moves(fd, REL_WHEEL_HI_RES));
        Ok(Some(Self {
            node,
            identity,
            decoder: Decoder {
                fine_wheel,
                ..decoder
            },
            file,
            state,
            kinds,
        }))
    }

    /// Reads everything there is. An error is the end of it.
    fn read(&mut self, batch: &mut Batch) -> io::Result<()> {
        const SIZE: usize = size_of::<libc::input_event>();
        let mut buffer = [0_u8; SIZE * 64];
        let end = loop {
            let length = match self.file.read(&mut buffer) {
                Ok(0) => break Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(length) => length,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(error) => break Err(error),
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
        end
    }
}

/// Opens a node for reading only, without waiting for input.
pub(super) fn open_node(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// Opens a node that is never told of any event.
fn open_deaf(path: &Path) -> io::Result<File> {
    let file = open_node(path)?;
    // No type at all: this is `struct input_mask` with an empty list for
    // `EV_SYN`, which stands for the types.
    let mask = [0_u64; 2];
    // SAFETY: EVIOCSMASK reads the 16 bytes of `mask`, and no codes.
    if unsafe { libc::ioctl(file.as_raw_fd(), EVIOCSMASK, mask.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// Whether the device is not there any more, for niri as well.
fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENODEV | libc::ENXIO)
    )
}

/// How a recording reads its devices.
pub(super) struct Setup {
    pub(super) seat: String,
    pub(super) keys: KeyGate,
    pub(super) draw_key: DrawKey,
    pub(super) settings: InputSettings,
}

/// Every keyboard and pointer, including those plugged in later.
pub(super) struct Devices {
    seat: String,
    scope: Scope,
    allow_virtual: bool,
    /// Tells of devices once udev knows them.
    arrivals: Option<udev::MonitorSocket>,
    pointers: Option<Pointers>,
    open: Vec<Device>,
    opened: u32,
    denied: bool,
    /// Whether udev tells of every device.
    all_told: bool,
    /// Keyboards that niri may hear and that could not be opened.
    unread: BTreeSet<PathBuf>,
}

impl Devices {
    fn new(seat: String, scope: Scope, allow_virtual: bool) -> Self {
        Self {
            seat,
            scope,
            allow_virtual,
            arrivals: None,
            pointers: None,
            open: Vec::new(),
            opened: 0,
            denied: false,
            all_told: true,
            unread: BTreeSet::new(),
        }
    }

    pub(super) fn open(setup: Setup, batch: &mut Batch) -> Self {
        let allow_virtual = std::env::var_os(ALLOW_VIRTUAL).is_some_and(|value| value == "1");
        if allow_virtual {
            tracing::warn!("{ALLOW_VIRTUAL} is set: keys count from any virtual keyboard");
        }
        let scope = Scope {
            keys: setup.keys,
            draw_key: setup.draw_key,
            mouse: MouseSettings::of(&setup.settings.mouse),
        };
        let mut devices = Self::new(setup.seat, scope, allow_virtual);
        devices.pointers = Pointers::open(setup.settings, &devices.seat)
            .inspect_err(|error| tracing::warn!("Reading no mice: {error}"))
            .ok();
        // Before the listing, so a device added in between is not missed.
        devices.arrivals = udev::MonitorBuilder::new()
            .and_then(|monitor| monitor.match_subsystem("input"))
            .and_then(udev::MonitorBuilder::listen)
            .ok();
        let known = known_devices();
        devices.all_told = devices.arrivals.is_some() && known.is_ok();
        for device in known.unwrap_or_default() {
            devices.add(&device, batch);
        }
        devices
    }

    /// Whether a key is physically down, also while another program has the
    /// keyboard to itself. `None` if that cannot be told.
    pub(super) fn is_down(&self, device: u32, code: u16) -> Option<bool> {
        let device = self.open.iter().find(|open| open.decoder.id == device)?;
        let mut keys = Bits::default();
        let state = device.state.as_ref()?.as_raw_fd();
        read_bits(state, EVIOCGKEY_NR, &mut keys.0).then(|| keys.has(code))
    }

    /// Follows niri's `toggle-touchpad`.
    pub(super) fn set_touchpads(&mut self, on: bool) {
        if let Some(pointers) = &mut self.pointers {
            pointers.set_touchpads(on);
        }
    }

    /// What the recording goes without, ready to show.
    pub(super) fn warning(&self) -> Option<String> {
        let standing = |standing| {
            let keyboards = self.open.iter().filter(|device| device.identity.keyboard);
            let mut others = keyboards.filter(|device| !device.identity.injects);
            others.any(|device| device.decoder.standing == standing)
        };
        let pointers = self.pointers.as_ref();
        let pointer = pointers.is_some_and(Pointers::any)
            || self.open.iter().any(|device| device.kinds.pointer);
        let denied = self.denied || pointers.is_some_and(Pointers::denied);
        missing(
            standing(Standing::Counts),
            standing(Standing::OnlyEnds),
            pointer,
            denied,
        )
    }

    fn add(&mut self, device: &udev::Device, batch: &mut Batch) {
        let is_event = device
            .sysname()
            .to_str()
            .is_some_and(|n| n.starts_with("event"));
        let Some(node) = device.devnode().filter(|_| is_event) else {
            return;
        };
        self.add_node(node, Identity::of(device), batch);
    }

    fn add_node(&mut self, node: &Path, identity: Identity, batch: &mut Batch) {
        if identity.seat != self.seat
            || identity.ignored
            || self.open.iter().any(|open| open.node == node)
        {
            return;
        }
        self.opened += 1;
        let decoder = Decoder {
            id: self.opened,
            scope: self.scope.clone(),
            ..Decoder::default()
        };
        let has_keys = identity.has_keys;
        match Device::open(node.to_owned(), identity, decoder, batch) {
            Ok(Some(device)) => {
                self.open.push(device);
                self.judge(batch);
            }
            Ok(None) => {}
            Err(error) => {
                self.denied |= error.kind() == io::ErrorKind::PermissionDenied;
                if has_keys && !is_gone(&error) {
                    self.unread.insert(node.to_owned());
                }
            }
        }
    }

    /// Whether niri may hear a keyboard that is not read here, while presses
    /// come from another. keyd's keyboards do not count: keyd has them to
    /// itself, but they still open.
    fn unseen(&self) -> bool {
        (!self.all_told || !self.unread.is_empty()) && self.any_counts()
    }

    fn any_counts(&self) -> bool {
        let mut open = self.open.iter();
        open.any(|device| device.decoder.standing == Standing::Counts)
    }

    /// Decides anew whose keys count, after a device came or went. keyd
    /// grabs and lets go of the others when it does, so whenever anything
    /// changes nothing that is down counts any more.
    fn judge(&mut self, batch: &mut Batch) {
        let keyds = self.open.iter().filter(|device| device.identity.keyd);
        let keyds = keyds.count();
        for device in &mut self.open {
            let standing = device.identity.standing(keyds, self.allow_virtual);
            if standing != device.decoder.standing || device.identity.keyd {
                device.decoder.standing = standing;
                batch.inputs.push(device.decoder.lost());
            }
        }
    }

    /// Waits for input, `stop`, `wake` or `timeout`, then collects what is
    /// there. `None` once `stop` is readable, or else a time up to which
    /// nothing is missing: the start of a look at every device that did not
    /// wait.
    pub(super) fn wait(
        &mut self,
        stop: RawFd,
        wake: RawFd,
        timeout: Option<Duration>,
        batch: &mut Batch,
    ) -> Option<u64> {
        let timeout_ms = timeout.map_or(-1, |timeout| {
            timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        if !self.collect([stop, wake], timeout_ms, batch) {
            return None;
        }
        let looked_ns = monotonic_ns();
        self.collect([stop, -1], 0, batch).then_some(looked_ns)
    }

    /// False to stop.
    fn collect(&mut self, [stop, wake]: [RawFd; 2], timeout_ms: i32, batch: &mut Batch) -> bool {
        let raw = |fd: Option<RawFd>| fd.unwrap_or(-1);
        let arrivals = raw(self.arrivals.as_ref().map(AsRawFd::as_raw_fd));
        let pointers = raw(self.pointers.as_ref().map(Pointers::raw_fd));
        let mut polled: Vec<libc::pollfd> = [stop, wake, arrivals, pointers]
            .into_iter()
            .chain(self.open.iter().map(|device| device.file.as_raw_fd()))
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
        let is_ready = |index: usize| polled[index].revents != 0;
        if is_ready(0) {
            return false;
        }
        let mut lost = false;
        let mut index = 3;
        let unread = &mut self.unread;
        self.open.retain_mut(|device| {
            index += 1;
            let read = if is_ready(index) {
                device.read(batch)
            } else {
                Ok(())
            };
            if let Err(error) = &read {
                batch.inputs.push(device.decoder.lost());
                lost = true;
                if device.identity.has_keys && !is_gone(error) {
                    unread.insert(device.node.clone());
                }
            }
            read.is_ok()
        });
        if lost {
            self.judge(batch);
        }
        if is_ready(2) {
            for (event, device) in self.news() {
                if let Some(node) = device.devnode() {
                    self.unread.remove(node);
                }
                if event != udev::EventType::Add {
                    continue;
                }
                let first = batch.inputs.len();
                self.add(&device, batch);
                // Its lights are off until niri sets them.
                let mut added = batch.inputs.split_off(first);
                added.retain(|input| !matches!(input, Input::Locks { .. }));
                batch.inputs.append(&mut added);
            }
        }
        if is_ready(3)
            && let Some(pointers) = &mut self.pointers
            && let Err(error) = pointers.read(batch)
        {
            tracing::warn!("libinput stopped, and clicks with it: {error}");
            self.pointers = None;
        }
        batch.unseen = self.unseen();
        batch.keyboard = self.any_counts();
        true
    }

    /// Devices that came and went.
    fn news(&self) -> Vec<(udev::EventType, udev::Device)> {
        use udev::EventType::{Add, Remove};
        let events = self.arrivals.iter().flat_map(udev::MonitorSocket::iter);
        events
            .filter(|event| matches!(event.event_type(), Add | Remove))
            .map(|event| (event.event_type(), event.device()))
            .collect()
    }
}

fn known_devices() -> io::Result<Vec<udev::Device>> {
    let mut devices = udev::Enumerator::new()?;
    devices.match_subsystem("input")?;
    devices.match_is_initialized()?;
    Ok(devices.scan_devices()?.collect())
}

/// What a recording goes without, given whether it has a keyboard that
/// counts, one that does not, and a pointer.
fn missing(keyboard: bool, doubtful: bool, pointer: bool, denied: bool) -> Option<String> {
    if keyboard && doubtful && !denied {
        return Some(
            "There is a virtual keyboard that is not keyd's. If the keys come from it, as \
             with another key remapper, this recording has no shortcuts or draw key."
                .into(),
        );
    }
    let missing = match (keyboard, pointer) {
        (true, true) => return None,
        (false, false) => "clicks, shortcuts or draw key",
        (false, true) => "shortcuts or draw key",
        // A laptop without a mouse is nothing to warn about.
        (true, false) if !denied => return None,
        (true, false) => "clicks",
    };
    Some(if denied {
        format!(
            "No permission to read /dev/input, so this recording has no {missing}. \
             Add your user to the \"input\" group and log in again."
        )
    } else if doubtful {
        format!(
            "The keys come from a virtual keyboard that is not keyd's, such as another key \
             remapper's, so this recording has no {missing}."
        )
    } else {
        format!("Found no keyboard or mouse, so this recording has no {missing}.")
    })
}

/// `_IOW('E', 0xa0, int)`.
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;
/// `_IOW('E', 0x93, struct input_mask)`.
const EVIOCSMASK: libc::c_ulong = 0x4010_4593;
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

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
