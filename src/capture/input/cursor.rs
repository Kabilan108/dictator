//! The pointer's position and niri's keymap, over Wayland.
//!
//! A cursor capture session reports where the pointer is without a surface,
//! a grab or a captured frame. The keymap comes to every `wl_keyboard` when it
//! is made and again on every change, focused or not; without a surface there
//! never is any focus, so no key ever comes this way.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_callback, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat,
};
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
use super::socket::{self, Deadline};

/// Far above any real keymap.
const KEYMAP_LIMIT: u32 = 4 << 20;

pub(super) enum News {
    /// Pixels of the output as displayed, or `None` when the pointer left it
    /// or was hidden.
    Moved(Option<(i32, i32)>),
    /// The keymap niri reads keys with from now on, or why it is not known.
    Keymap(Result<String, String>),
    Repeat(RepeatRate),
    /// The answer to an `Asker`'s question. Every keymap that was sent before
    /// it has been told of.
    Answered(u64),
}

pub(super) type OnNews = Box<dyn FnMut(News) + Send>;

/// What there was at the start.
pub(super) struct Opened {
    /// The seat's name, which is also udev's.
    pub(super) seat: Option<String>,
    /// Why the pointer cannot be followed.
    pub(super) problem: Option<String>,
    pub(super) asker: Option<Asker>,
}

/// Lets another thread make sure that no keymap is still on its way.
pub(super) struct Asker {
    connection: Connection,
    handle: QueueHandle<Session>,
    asked: AtomicU64,
}

impl Asker {
    /// Never waits. The question's number comes back as `News::Answered`.
    pub(super) fn ask(&self) -> Option<u64> {
        let number = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
        self.connection.display().sync(&self.handle, number);
        self.connection.flush().ok()?;
        Some(number)
    }
}

struct Session {
    output_name: String,
    output: Option<wl_output::WlOutput>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// With more than one it is not known which one a key belongs to.
    seats: usize,
    seat: Option<String>,
    on_news: OnNews,
}

/// The session's compositor.
pub(in crate::capture) fn display_path() -> Option<PathBuf> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    if display.is_absolute() {
        return Some(display);
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display))
}

/// The caller keeps a clone of the socket: shutting that down is what ends a
/// start that a compositor does not answer.
pub(super) fn connect(path: &Path, deadline: Deadline) -> io::Result<(Connection, UnixStream)> {
    let stream = socket::connect(path, deadline)?;
    let clone = stream.try_clone()?;
    let connection = Connection::from_socket(stream).map_err(io::Error::other)?;
    Ok((connection, clone))
}

/// Runs until `stop` is sent or the compositor goes away. `ready` hears
/// once, after the first keymap.
pub(super) fn run(
    connection: &Connection,
    output_name: String,
    stop: &Signal,
    ready: &Sender<Opened>,
    on_news: OnNews,
) {
    let mut session = Session {
        output_name,
        output: None,
        pointer: None,
        keyboard: None,
        seats: 0,
        seat: None,
        on_news,
    };
    let (queue, problem) = match open(connection, &mut session) {
        Ok((queue, followed)) => (Some(queue), followed.err()),
        Err(error) => (None, Some(error)),
    };
    let seat = session.seat.take();
    let asker = queue.as_ref().map(|queue| Asker {
        connection: connection.clone(),
        handle: queue.handle(),
        asked: AtomicU64::new(0),
    });
    let _ = ready.send(Opened {
        seat,
        problem,
        asker,
    });
    if let Some(mut queue) = queue {
        while turn(&mut queue, &mut session, stop) {}
    }
    (session.on_news)(News::Moved(None));
    let gone = "The connection to the compositor ended".to_owned();
    (session.on_news)(News::Keymap(Err(gone)));
}

/// The result inside is whether the pointer can be followed.
type Follows = (EventQueue<Session>, Result<(), String>);

fn open(connection: &Connection, session: &mut Session) -> Result<Follows, String> {
    let gone = |_| "The Wayland connection closed while starting.".to_owned();
    let (globals, mut queue) = registry_queue_init::<Session>(connection)
        .map_err(|_| "Could not talk to the Wayland compositor.".to_owned())?;
    let handle = queue.handle();
    globals.contents().with_list(|list| {
        for global in list {
            if global.interface == wl_output::WlOutput::interface().name && global.version >= 4 {
                let _: wl_output::WlOutput = globals.registry().bind(global.name, 4, &handle, ());
            }
            session.seats += usize::from(global.interface == wl_seat::WlSeat::interface().name);
        }
    });
    let _: Option<wl_seat::WlSeat> = globals.bind(&handle, 4..=7, ()).ok();
    session.check_seats();
    // Names and capabilities come with the first answers.
    queue.roundtrip(session).map_err(|e| gone(e.to_string()))?;
    queue.roundtrip(session).map_err(|e| gone(e.to_string()))?;
    let followed = follow(&globals, &handle, session);
    queue.roundtrip(session).map_err(|e| gone(e.to_string()))?;
    Ok((queue, followed))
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

/// Waits for news and hands it out; false to stop.
fn turn(queue: &mut EventQueue<Session>, session: &mut Session, stop: &Signal) -> bool {
    if queue.dispatch_pending(session).is_err() || queue.flush().is_err() {
        return false;
    }
    let Some(guard) = queue.prepare_read() else {
        return true;
    };
    let mut polled = [stop.raw(), guard.connection_fd().as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: `polled` is a valid array of two entries.
    let ready = unsafe { libc::poll(polled.as_mut_ptr(), 2, -1) };
    if ready < 0 {
        return io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
    }
    polled[0].revents == 0 && guard.read().is_ok()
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
            Event::Position { x, y } => (session.on_news)(News::Moved(Some((x, y)))),
            Event::Leave => (session.on_news)(News::Moved(None)),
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
        let capabilities = match event {
            wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            } => capabilities,
            wl_seat::Event::Name { name } => {
                session.seat = Some(name);
                return;
            }
            _ => return,
        };
        if capabilities.contains(wl_seat::Capability::Pointer) && session.pointer.is_none() {
            session.pointer = Some(seat.get_pointer(handle, ()));
        }
        if capabilities.contains(wl_seat::Capability::Keyboard) && session.keyboard.is_none() {
            session.keyboard = Some(seat.get_keyboard(handle, ()));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u64> for Session {
    fn event(
        session: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        number: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            (session.on_news)(News::Answered(*number));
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
        use wl_keyboard::{Event, KeymapFormat};
        match event {
            Event::Keymap { format, fd, size } if session.seats == 1 => {
                let known = format == WEnum::Value(KeymapFormat::XkbV1);
                let keymap = known.then(|| read_keymap(&File::from(fd), size).ok());
                let unknown = || "niri's keyboard layout could not be read".to_owned();
                let keymap = keymap.flatten().ok_or_else(unknown);
                (session.on_news)(News::Keymap(keymap));
            }
            Event::RepeatInfo { rate, delay } => {
                let [per_second, delay_ms] = [rate, delay].map(|n| n.max(0) as u32);
                (session.on_news)(News::Repeat(RepeatRate {
                    delay_ms,
                    per_second,
                }));
            }
            _ => {}
        }
    }
}

/// `size` counts the zero at the end.
fn read_keymap(file: &File, size: u32) -> io::Result<String> {
    if size > KEYMAP_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = vec![0; size as usize];
    file.read_exact_at(&mut text, 0)?;
    let end = text.iter().position(|&byte| byte == 0);
    text.truncate(end.unwrap_or(text.len()));
    String::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData.into())
}

impl Session {
    fn check_seats(&mut self) {
        if self.seats > 1 {
            let several = "The session has more than one seat".to_owned();
            (self.on_news)(News::Keymap(Err(several)));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Session {
    fn event(
        session: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event
            && interface == wl_seat::WlSeat::interface().name
        {
            session.seats += 1;
            session.check_seats();
        }
    }
}

delegate_noop!(Session: ignore wl_pointer::WlPointer);
delegate_noop!(Session: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Session: ExtImageCaptureSourceV1);
delegate_noop!(Session: ExtImageCopyCaptureManagerV1);

/// An eventfd: a call to threads that wait in `poll`. Without one, when the
/// system has no descriptors left, it stays silent.
pub(super) struct Signal(Option<File>);

impl Signal {
    pub(super) fn new() -> Self {
        // SAFETY: a plain system call; the descriptor is owned from here on.
        let file = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            (fd >= 0).then(|| File::from_raw_fd(fd))
        };
        Self(file)
    }

    pub(super) fn works(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn raw(&self) -> RawFd {
        self.0.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }

    pub(super) fn send(&self) {
        if let Some(mut file) = self.0.as_ref() {
            let _ = file.write_all(&1_u64.to_ne_bytes());
        }
    }

    /// Makes it silent again.
    pub(super) fn clear(&self) {
        if let Some(mut file) = self.0.as_ref() {
            let _ = file.read_exact(&mut [0; 8]);
        }
    }
}

#[cfg(test)]
#[path = "cursor_tests.rs"]
mod tests;
