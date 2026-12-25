//! Keyboards and mice in `/dev/input`, read without grabbing them.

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

use super::keys::Motion;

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
const NOTCH: f64 = 120.0;

/// What a device did. No `Debug`: it holds the key.
pub(super) enum Input {
    Key {
        code: u16,
        motion: Motion,
        at_ns: u64,
    },
    Button {
        button: Button,
        pressed: bool,
        at_ns: u64,
    },
    /// Notches; positive is right and down.
    Wheel { dx: f64, dy: f64, at_ns: u64 },
    /// A keyboard's Caps Lock and Num Lock lights when it was opened.
    Locks { caps: bool, num: bool },
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Bits([u64; KEY_COUNT / 64]);

impl Bits {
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
    /// Down now, so an unplugged keyboard cannot leave Ctrl stuck.
    down: Bits,
    fine_wheel: (bool, bool),
    dropping: bool,
}

impl Decoder {
    /// `held` asks the kernel what is down, for when events were lost.
    fn decode(
        &mut self,
        event: RawInput,
        held: impl FnOnce() -> Option<Bits>,
        out: &mut dyn FnMut(Input),
    ) {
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
                self.resync(held().unwrap_or_default(), at_ns, out);
            }
            _ if self.dropping => {}
            (EV_KEY, _) => self.key(code, value, at_ns, out),
            (EV_REL, REL_WHEEL) if !self.fine_wheel.1 => wheel(0.0, -f64::from(value), at_ns, out),
            (EV_REL, REL_HWHEEL) if !self.fine_wheel.0 => wheel(f64::from(value), 0.0, at_ns, out),
            (EV_REL, REL_WHEEL_HI_RES) => wheel(0.0, -f64::from(value) / NOTCH, at_ns, out),
            (EV_REL, REL_HWHEEL_HI_RES) => wheel(f64::from(value) / NOTCH, 0.0, at_ns, out),
            _ => {}
        }
    }

    fn key(&mut self, code: u16, value: i32, at_ns: u64, out: &mut dyn FnMut(Input)) {
        let motion = match value {
            0 => Motion::Release,
            1 => Motion::Press,
            _ => Motion::Repeat,
        };
        if motion != Motion::Repeat {
            self.down.set(code, motion == Motion::Press);
        }
        match (code, motion) {
            (BTN_LEFT | BTN_RIGHT | BTN_MIDDLE, Motion::Press | Motion::Release) => {
                out(Input::Button {
                    button: match code {
                        BTN_LEFT => Button::Left,
                        BTN_RIGHT => Button::Right,
                        _ => Button::Middle,
                    },
                    pressed: motion == Motion::Press,
                    at_ns,
                });
            }
            (BTN_MISC..KEY_OK, _) => {}
            _ => out(Input::Key {
                code,
                motion,
                at_ns,
            }),
        }
    }

    /// Lets go of what came up unseen, then reports what went down unseen as
    /// already down: which came first is not known.
    fn resync(&mut self, now: Bits, at_ns: u64, out: &mut dyn FnMut(Input)) {
        let before = self.down;
        for code in before.codes().filter(|&code| !now.has(code)) {
            self.key(code, 0, at_ns, out);
        }
        for code in now.codes().filter(|&code| !before.has(code)) {
            self.down.set(code, true);
            if !(BTN_MISC..KEY_OK).contains(&code) {
                out(Input::Key {
                    code,
                    motion: Motion::AlreadyDown,
                    at_ns,
                });
            }
        }
    }
}

fn wheel(dx: f64, dy: f64, at_ns: u64, out: &mut dyn FnMut(Input)) {
    if dx != 0.0 || dy != 0.0 {
        out(Input::Wheel { dx, dy, at_ns });
    }
}

struct Device {
    file: File,
    decoder: Decoder,
    /// The kernel stamps events with the monotonic clock.
    monotonic: bool,
    kinds: Kinds,
}

#[derive(Clone, Copy, Default)]
struct Kinds {
    keyboard: bool,
    pointer: bool,
}

enum Opened {
    Device(Box<Device>),
    Denied,
    /// Not an input device this slice reads, or gone again.
    Other,
}

impl Device {
    fn open(path: &Path, out: &mut dyn FnMut(Input)) -> Opened {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Opened::Denied;
            }
            Err(_) => return Opened::Other,
        };
        let fd = file.as_raw_fd();
        let mut keys = Bits::default();
        if !read_bits(fd, event_bits(EV_KEY), &mut keys.0) {
            return Opened::Other;
        }
        let mut relative = [0_u64; 1];
        read_bits(fd, event_bits(EV_REL), &mut relative);
        let moves = |code: u16| relative[0] >> code & 1 == 1;
        let kinds = Kinds {
            keyboard: (1..BTN_MISC).any(|code| keys.has(code)),
            pointer: keys.has(BTN_LEFT) || moves(REL_WHEEL),
        };
        if !kinds.keyboard && !kinds.pointer {
            return Opened::Other;
        }
        let clock = libc::CLOCK_MONOTONIC;
        // SAFETY: EVIOCSCLOCKID reads one int through a valid pointer.
        let monotonic = unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &raw const clock) } == 0;
        let mut device = Self {
            file,
            decoder: Decoder {
                fine_wheel: (moves(REL_HWHEEL_HI_RES), moves(REL_WHEEL_HI_RES)),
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
                out(Input::Locks {
                    caps: lights[0] >> LED_CAPSL & 1 == 1,
                    num: lights[0] >> LED_NUML & 1 == 1,
                });
            }
        }
        let held = held_keys(fd).unwrap_or_default();
        device.decoder.resync(held, monotonic_ns(), out);
        Opened::Device(Box::new(device))
    }

    /// False once the device is gone.
    fn read(&mut self, out: &mut dyn FnMut(Input)) -> bool {
        const SIZE: usize = size_of::<libc::input_event>();
        let mut buffer = [0_u8; SIZE * 64];
        let alive = loop {
            let length = match self.file.read(&mut buffer) {
                Ok(0) => break false,
                Ok(length) => length,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => break error.kind() == io::ErrorKind::WouldBlock,
            };
            let fd = self.file.as_raw_fd();
            for bytes in buffer[..length].chunks_exact(SIZE) {
                // SAFETY: `bytes` holds one whole input_event, a plain C
                // struct for which every bit pattern is valid.
                let raw = unsafe { bytes.as_ptr().cast::<libc::input_event>().read_unaligned() };
                let at_ns = if self.monotonic {
                    raw.time.tv_sec as u64 * 1_000_000_000 + raw.time.tv_usec as u64 * 1_000
                } else {
                    monotonic_ns()
                };
                let event = RawInput {
                    kind: raw.type_,
                    code: raw.code,
                    value: raw.value,
                    at_ns,
                };
                self.decoder.decode(event, || held_keys(fd), out);
            }
        };
        // The keys just read must not stay on the stack.
        buffer.fill(0);
        std::hint::black_box(&buffer);
        alive
    }
}

/// Every keyboard and mouse, including those plugged in later.
pub(super) struct Devices {
    directory: PathBuf,
    watch: Option<File>,
    open: HashMap<PathBuf, Device>,
    denied: bool,
}

impl Devices {
    pub(super) fn open(directory: &Path, out: &mut dyn FnMut(Input)) -> Self {
        let mut devices = Self {
            directory: directory.to_owned(),
            // Before the listing, so a device added in between is not missed.
            watch: watch(directory).ok(),
            open: HashMap::new(),
            denied: false,
        };
        let names: Vec<PathBuf> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        for path in names {
            devices.add(path, out);
        }
        devices
    }

    /// What the recording goes without, ready to show.
    pub(super) fn warning(&self) -> Option<String> {
        let any = |kind: fn(&Kinds) -> bool| self.open.values().any(|device| kind(&device.kinds));
        let missing = match (any(|kinds| kinds.keyboard), any(|kinds| kinds.pointer)) {
            (true, true) => return None,
            (false, false) => "clicks, shown keys and the draw key",
            (false, true) => "shown keys and the draw key",
            (true, false) => "clicks",
        };
        if self.denied {
            Some(format!(
                "No permission to read {}, so this recording has no {missing}. \
                 Add your user to the \"input\" group and log in again.",
                self.directory.display()
            ))
        } else if any(|kinds| kinds.keyboard || kinds.pointer) {
            // A laptop without a mouse is nothing to warn about.
            None
        } else {
            Some(format!(
                "Found no keyboard or mouse in {}, so this recording has no {missing}.",
                self.directory.display()
            ))
        }
    }

    fn add(&mut self, path: PathBuf, out: &mut dyn FnMut(Input)) {
        let is_event = |name: &OsStr| name.as_bytes().starts_with(b"event");
        if !path.file_name().is_some_and(is_event) || self.open.contains_key(&path) {
            return;
        }
        match Device::open(&path, out) {
            Opened::Device(device) => {
                self.open.insert(path, *device);
            }
            Opened::Denied => self.denied = true,
            Opened::Other => {}
        }
    }

    /// Waits for input, `stop` or `timeout`, then reads what is there. False
    /// once `stop` is readable.
    pub(super) fn wait(
        &mut self,
        stop: RawFd,
        timeout: Option<Duration>,
        out: &mut dyn FnMut(Input),
    ) -> bool {
        let paths: Vec<PathBuf> = self.open.keys().cloned().collect();
        let watch = self.watch.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let mut polled: Vec<libc::pollfd> = [stop, watch]
            .into_iter()
            .chain(paths.iter().map(|path| self.open[path].file.as_raw_fd()))
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let timeout_ms = timeout.map_or(-1, |timeout| {
            timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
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
        for (path, polled) in paths.iter().zip(&polled[2..]) {
            if polled.revents != 0
                && let Some(device) = self.open.get_mut(path)
                && !device.read(out)
                && let Some(mut device) = self.open.remove(path)
            {
                device.decoder.resync(Bits::default(), monotonic_ns(), out);
            }
        }
        if polled[1].revents != 0 {
            for path in self.appeared() {
                // Its lights are off until niri sets them.
                self.add(path, &mut |input| {
                    if !matches!(input, Input::Locks { .. }) {
                        out(input);
                    }
                });
            }
        }
        true
    }

    fn appeared(&mut self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut buffer = [0_u8; 4096];
        while let Some(Ok(length @ 1..)) = self.watch.as_mut().map(|watch| watch.read(&mut buffer))
        {
            let mut rest = &buffer[..length];
            while rest.len() >= size_of::<libc::inotify_event>() {
                // SAFETY: the kernel writes whole inotify_event records.
                let event =
                    unsafe { rest.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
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

fn held_keys(fd: RawFd) -> Option<Bits> {
    let mut bits = Bits::default();
    read_bits(fd, EVIOCGKEY_NR, &mut bits.0).then_some(bits)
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
            at_ns: 5,
        }
    }

    fn run(decoder: &mut Decoder, events: &[RawInput], held: Bits) -> Vec<String> {
        let mut out = Vec::new();
        for &event in events {
            decoder.decode(event, || Some(held), &mut |input| {
                out.push(match input {
                    Input::Key { code, motion, .. } => {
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
                    Input::Wheel { dx, dy, .. } => format!("wheel {dx} {dy}"),
                    Input::Locks { .. } => "locks".into(),
                });
            });
        }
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
            run(&mut Decoder::default(), &events, Bits::default()),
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
    fn a_fine_wheel_is_not_counted_twice() {
        let mut decoder = Decoder {
            fine_wheel: (false, true),
            ..Decoder::default()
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
        let mut decoder = Decoder::default();
        run(&mut decoder, &[raw(EV_KEY, CTRL, 1)], Bits::default());
        let mut held = Bits::default();
        held.set(A, true);
        let events = [
            raw(EV_SYN, SYN_DROPPED, 0),
            raw(EV_KEY, 31, 1),
            raw(EV_SYN, SYN_REPORT, 0),
            raw(EV_KEY, A, 0),
        ];
        assert_eq!(
            run(&mut decoder, &events, held),
            ["up 29", "already 30", "up 30"]
        );
    }

    #[test]
    fn a_directory_without_devices_warns_and_picks_up_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("event0"), b"not a device").unwrap();
        let mut seen = 0;
        let mut devices = Devices::open(directory.path(), &mut |_| seen += 1);
        assert!(devices.warning().unwrap().contains("no clicks"));
        std::fs::write(directory.path().join("event1"), b"").unwrap();
        assert!(devices.wait(-1, Some(Duration::from_secs(5)), &mut |_| {}));
        assert!(devices.open.is_empty());
        assert_eq!(seen, 0);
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
        let devices = Devices::open(directory.path(), &mut |_| {});
        assert!(devices.warning().unwrap().contains("\"input\" group"));
    }
}
