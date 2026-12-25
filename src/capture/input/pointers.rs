//! Touchpads, mice and trackpoints, through libinput.
//!
//! The kernel only reports fingers; taps, clickfinger clicks, two-finger
//! scrolling and tap-and-drag exist once libinput has read them, as it does
//! for niri. This context is set up like niri's and sees the same devices.
//!
//! libinput never gets a keyboard. It opens nothing itself but asks `Gate`,
//! which refuses every node that can type; `devices` reads those.

use std::cell::Cell;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::rc::Rc;

use input::event::pointer::{
    Axis, ButtonState, PointerEvent, PointerEventTrait, PointerScrollEvent,
};
use input::event::{DeviceEvent, EventTrait};
use input::{
    Device, DeviceCapability, DragLockState, Event, Libinput, LibinputInterface,
    ScrollButtonLockState, ScrollMethod, SendEventsMode,
};

use super::devices::{Batch, Input, Kinds, NOTCH, button, open_node};
use super::settings::{InputSettings, Section};

/// What libinput and niri count one wheel notch as, in a finger's distance.
const FINGER_NOTCH: f64 = 15.0;
/// How long after a key libinput still ignores a touchpad with `dwt`.
const TYPING_NS: u64 = 500_000_000;

/// Decides which nodes libinput may open.
struct Gate {
    denied: Rc<Cell<bool>>,
}

/// `Err` holds the errno that makes libinput pass over the node.
fn admit(path: &Path) -> Result<File, i32> {
    let file = open_node(path).map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    match Kinds::of(file.as_raw_fd()) {
        Some(Kinds {
            keyboard: false,
            pointer: true,
        }) => Ok(file),
        _ => Err(libc::ENODEV),
    }
}

impl LibinputInterface for Gate {
    fn open_restricted(&mut self, path: &Path, _: i32) -> Result<OwnedFd, i32> {
        let opened = admit(path);
        if matches!(opened, Err(libc::EACCES | libc::EPERM)) {
            self.denied.set(true);
        }
        opened.map(OwnedFd::from)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(fd);
    }
}

pub(super) struct Pointers {
    libinput: Libinput,
    settings: InputSettings,
    denied: Rc<Cell<bool>>,
    devices: Vec<Device>,
    touchpads_on: bool,
}

impl Pointers {
    /// Fails where udev is missing, as in a container.
    pub(super) fn open(settings: InputSettings) -> io::Result<Self> {
        let denied = Rc::new(Cell::new(false));
        let mut libinput = Libinput::new_with_udev(Gate {
            denied: Rc::clone(&denied),
        });
        let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
        libinput
            .udev_assign_seat(&seat)
            .map_err(|()| io::Error::other("libinput found no udev seat"))?;
        let mut pointers = Self {
            libinput,
            settings,
            denied,
            devices: Vec::new(),
            touchpads_on: true,
        };
        // The devices already here arrive as events.
        pointers.read(&mut Batch::default())?;
        Ok(pointers)
    }

    pub(super) fn raw_fd(&self) -> RawFd {
        self.libinput.as_raw_fd()
    }

    pub(super) fn any(&self) -> bool {
        !self.devices.is_empty()
    }

    pub(super) fn denied(&self) -> bool {
        self.denied.get()
    }

    /// Follows niri's `toggle-touchpad`.
    pub(super) fn set_touchpads(&mut self, on: bool) {
        if self.touchpads_on != on {
            self.touchpads_on = on;
            for device in &mut self.devices {
                configure(device, &self.settings, on);
            }
        }
    }

    /// Hands over what happened. With `dwt` libinput ignores a touchpad while
    /// someone types; as it hears no keys here, the batch says when that was.
    pub(super) fn read(&mut self, batch: &mut Batch) -> io::Result<()> {
        self.libinput.dispatch()?;
        for event in self.libinput.by_ref() {
            match event {
                Event::Device(DeviceEvent::Added(added)) => {
                    let mut device = added.device();
                    if device.has_capability(DeviceCapability::Pointer) {
                        configure(&mut device, &self.settings, self.touchpads_on);
                        self.devices.push(device);
                    }
                }
                Event::Device(DeviceEvent::Removed(removed)) => {
                    let device = removed.device();
                    self.devices.retain(|known| *known != device);
                }
                Event::Pointer(event) => {
                    let at_ns = event.time_usec() * 1_000;
                    let typing = self.settings.touchpad.dwt
                        && batch
                            .typed_ns()
                            .is_some_and(|typed| (typed..typed + TYPING_NS).contains(&at_ns))
                        && is_touchpad(&event.device());
                    if let Some(input) = translate(&event, at_ns) {
                        let ends = matches!(input, Input::Button { pressed: false, .. });
                        if !typing || ends {
                            batch.push(input);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// `PointerEvent::Axis` repeats the scroll events in an older form.
fn translate(event: &PointerEvent, at_ns: u64) -> Option<Input> {
    match event {
        PointerEvent::Button(event) => Some(Input::Button {
            button: button(event.button().try_into().ok()?)?,
            pressed: event.button_state() == ButtonState::Pressed,
            at_ns,
        }),
        PointerEvent::ScrollWheel(event) => scrolled(at_ns, |axis| {
            let turned = event.has_axis(axis).then(|| event.scroll_value_v120(axis));
            turned.unwrap_or(0.0) / NOTCH
        }),
        PointerEvent::ScrollFinger(event) => scrolled(at_ns, |axis| distance(event, axis)),
        PointerEvent::ScrollContinuous(event) => scrolled(at_ns, |axis| distance(event, axis)),
        _ => None,
    }
}

fn distance(event: &impl PointerScrollEvent, axis: Axis) -> f64 {
    let moved = event.has_axis(axis).then(|| event.scroll_value(axis));
    moved.unwrap_or(0.0) / FINGER_NOTCH
}

/// `None` for the empty event that ends a finger's scroll.
fn scrolled(at_ns: u64, notches: impl Fn(Axis) -> f64) -> Option<Input> {
    let (dx, dy) = (notches(Axis::Horizontal), notches(Axis::Vertical));
    (dx != 0.0 || dy != 0.0).then_some(Input::Wheel { dx, dy, at_ns })
}

/// How niri tells touchpads apart.
fn is_touchpad(device: &Device) -> bool {
    device.config_tap_finger_count() > 0
}

/// Follows `apply_libinput_settings` in niri 87b894424. A device refuses what
/// it does not have, which is fine.
fn configure(device: &mut Device, settings: &InputSettings, touchpads_on: bool) {
    // SAFETY: the udev context is the one this libinput context was made with.
    let udev = unsafe { device.udev_device() };
    let has = |name: &str| {
        udev.as_ref()
            .is_some_and(|udev| udev.property_value(name).is_some())
    };
    let touchpad = is_touchpad(device);
    let section = if touchpad {
        &settings.touchpad
    } else if has("ID_INPUT_TRACKBALL") {
        &settings.trackball
    } else if has("ID_INPUT_POINTINGSTICK") {
        &settings.trackpoint
    } else {
        &settings.mouse
    };
    let _ = device.config_send_events_set_mode(if section.off || touchpad && !touchpads_on {
        SendEventsMode::DISABLED
    } else if touchpad && section.disabled_on_external_mouse {
        SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE
    } else {
        SendEventsMode::ENABLED
    });
    if touchpad {
        configure_taps(device, section);
    }
    let _ = device.config_scroll_set_natural_scroll_enabled(section.natural_scroll);
    let _ = device.config_left_handed_set(section.left_handed);
    let _ = device.config_middle_emulation_set_enabled(section.middle_emulation);

    let method = section
        .scroll_method
        .or_else(|| device.config_scroll_default_method());
    if let Some(method) = method {
        let _ = device.config_scroll_set_method(method);
        if method == ScrollMethod::OnButtonDown {
            if let Some(button) = section.scroll_button {
                let _ = device.config_scroll_set_button(button);
            }
            let _ = device.config_scroll_set_button_lock(if section.scroll_button_lock {
                ScrollButtonLockState::Enabled
            } else {
                ScrollButtonLockState::Disabled
            });
        }
    }
}

fn configure_taps(device: &mut Device, section: &Section) {
    let _ = device.config_tap_set_enabled(section.tap);
    let _ = device.config_dwtp_set_enabled(section.dwtp);
    let _ = device.config_tap_set_drag_lock_enabled(if section.drag_lock {
        DragLockState::EnabledTimeout
    } else {
        DragLockState::Disabled
    });
    let drag = section
        .drag
        .unwrap_or_else(|| device.config_tap_default_drag_enabled());
    let _ = device.config_tap_set_drag_enabled(drag);
    let map = section
        .tap_button_map
        .or_else(|| device.config_tap_default_button_map());
    if let Some(map) = map {
        let _ = device.config_tap_set_button_map(map);
    }
    let method = section
        .click_method
        .or_else(|| device.config_click_default_method());
    if let Some(method) = method {
        let _ = device.config_click_set_method(method);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libinput_is_refused_anything_that_is_not_a_pointer() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("event0");
        std::fs::write(&plain, b"not a device").unwrap();
        assert_eq!(admit(&plain).err(), Some(libc::ENODEV));
        assert_eq!(admit(Path::new("/dev/null")).err(), Some(libc::ENODEV));
        let gone = directory.path().join("event1");
        assert_eq!(admit(&gone).err(), Some(libc::ENOENT));
    }
}
