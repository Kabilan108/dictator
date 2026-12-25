//! The pointer's position and the session's keymap, over Wayland.
//!
//! A cursor capture session reports where the pointer is without a surface,
//! a grab or a captured frame. Binding the seat's keyboard only yields its
//! keymap: without a focused surface no key ever arrives here.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
};

use super::keys::RepeatRate;

/// Real keymaps are around 60 KiB.
const KEYMAP_LIMIT: u32 = 4 << 20;

pub(super) enum Seen {
    /// Pixels of the output as displayed; `None` when the pointer left it or
    /// was hidden.
    Pointer(Option<(i32, i32)>),
    Keymap(String),
    Repeat(RepeatRate),
}

pub(super) type OnSeen = Box<dyn FnMut(Seen) + Send>;

struct Session {
    output_name: String,
    output: Option<wl_output::WlOutput>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    on_seen: OnSeen,
}

/// Connects to the session's compositor. The caller keeps a clone of the
/// socket: shutting that down is what ends a wait for a compositor that does
/// not answer.
pub(super) fn connect() -> std::io::Result<UnixStream> {
    let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").ok_or_else(missing)?);
    if display.is_absolute() {
        return UnixStream::connect(display);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(missing)?;
    UnixStream::connect(PathBuf::from(runtime).join(display))
}

/// Runs until `stop` is readable or the compositor goes away. `ready` hears
/// once whether the pointer can be followed.
pub(super) fn run(
    connection: &Connection,
    output_name: String,
    stop: RawFd,
    ready: &Sender<Result<(), String>>,
    on_seen: OnSeen,
) {
    let session = Session {
        output_name,
        output: None,
        pointer: None,
        keyboard: None,
        on_seen,
    };
    let (mut queue, mut session, problem) = match open(connection, session) {
        Ok(opened) => opened,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(problem.map_or(Ok(()), Err));
    while turn(&mut queue, &mut session, stop) {}
    (session.on_seen)(Seen::Pointer(None));
}

type Opened = (EventQueue<Session>, Session, Option<String>);

fn open(connection: &Connection, mut session: Session) -> Result<Opened, String> {
    let gone = |_| "The Wayland connection closed while starting.".to_owned();
    let (globals, mut queue) = registry_queue_init::<Session>(connection)
        .map_err(|_| "Could not talk to the Wayland compositor.".to_owned())?;
    let handle = queue.handle();
    globals.contents().with_list(|list| {
        for global in list {
            if global.interface == wl_output::WlOutput::interface().name && global.version >= 4 {
                let _: wl_output::WlOutput = globals.registry().bind(global.name, 4, &handle, ());
            }
        }
    });
    let _: Option<wl_seat::WlSeat> = globals.bind(&handle, 4..=7, ()).ok();
    // Names and capabilities, then the keymap of the keyboard bound on them.
    queue
        .roundtrip(&mut session)
        .map_err(|e| gone(e.to_string()))?;
    queue
        .roundtrip(&mut session)
        .map_err(|e| gone(e.to_string()))?;
    let problem = follow(&globals, &handle, &session).err();
    queue
        .roundtrip(&mut session)
        .map_err(|e| gone(e.to_string()))?;
    Ok((queue, session, problem))
}

fn follow(
    globals: &GlobalList,
    handle: &QueueHandle<Session>,
    session: &Session,
) -> Result<(), String> {
    let unsupported = |_| {
        "The compositor cannot report the pointer's position, \
         so this recording has no clicks or pointer."
            .to_owned()
    };
    let sources: ExtOutputImageCaptureSourceManagerV1 =
        globals.bind(handle, 1..=1, ()).map_err(unsupported)?;
    let captures: ExtImageCopyCaptureManagerV1 =
        globals.bind(handle, 1..=1, ()).map_err(unsupported)?;
    let output = session
        .output
        .as_ref()
        .ok_or_else(|| format!("Found no output named {}.", session.output_name))?;
    let pointer = session
        .pointer
        .as_ref()
        .ok_or("The session has no pointer.")?;
    let source = sources.create_source(output, handle, ());
    let _: ExtImageCopyCaptureCursorSessionV1 =
        captures.create_pointer_cursor_session(&source, pointer, handle, ());
    source.destroy();
    Ok(())
}

fn turn(queue: &mut EventQueue<Session>, session: &mut Session, stop: RawFd) -> bool {
    if queue.dispatch_pending(session).is_err() || queue.flush().is_err() {
        return false;
    }
    let Some(guard) = queue.prepare_read() else {
        return true;
    };
    let mut polled = [stop, guard.connection_fd().as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: `polled` is a valid array of two entries.
    let ready = unsafe { libc::poll(polled.as_mut_ptr(), 2, -1) };
    if ready < 0 {
        return std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
    }
    if polled[0].revents != 0 {
        return false;
    }
    guard.read().is_ok()
}

fn read_keymap(fd: OwnedFd, size: u32) -> Option<String> {
    if size > KEYMAP_LIMIT {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    File::from(fd).read_exact_at(&mut bytes, 0).ok()?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    bytes.truncate(end);
    String::from_utf8(bytes).ok()
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for Session {
    fn event(
        session: &mut Self,
        _: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        match event {
            Event::Position { x, y } => (session.on_seen)(Seen::Pointer(Some((x, y)))),
            Event::Leave => (session.on_seen)(Seen::Pointer(None)),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Session {
    fn event(
        session: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && name == session.output_name
        {
            session.output = Some(output.clone());
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Session {
    fn event(
        session: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        if capabilities.contains(wl_seat::Capability::Pointer) && session.pointer.is_none() {
            session.pointer = Some(seat.get_pointer(handle, ()));
        }
        if capabilities.contains(wl_seat::Capability::Keyboard) && session.keyboard.is_none() {
            session.keyboard = Some(seat.get_keyboard(handle, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Session {
    fn event(
        session: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                if let Some(keymap) = read_keymap(fd, size) {
                    (session.on_seen)(Seen::Keymap(keymap));
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                (session.on_seen)(Seen::Repeat(RepeatRate {
                    delay_ms: delay.max(0) as u32,
                    per_second: rate.max(0) as u32,
                }));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Session {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Session: ignore wl_pointer::WlPointer);
delegate_noop!(Session: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Session: ExtImageCaptureSourceV1);
delegate_noop!(Session: ExtImageCopyCaptureManagerV1);

/// An eventfd that ends the input threads.
pub(super) struct StopSignal(File);

impl StopSignal {
    pub(super) fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: a plain system call; the descriptor is owned from here on.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and nothing else owns it.
        Ok(Self(unsafe { File::from_raw_fd(fd) }))
    }

    pub(super) fn raw(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }

    pub(super) fn send(&self) {
        use std::io::Write;
        let _ = (&self.0).write_all(&1_u64.to_ne_bytes());
    }
}
