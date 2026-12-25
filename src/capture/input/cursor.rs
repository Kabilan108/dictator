//! The pointer's position, over Wayland.
//!
//! A cursor capture session reports where the pointer is without a surface,
//! a grab or a captured frame.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
};

use super::socket::{self, Deadline};

/// Hears pixels of the output as displayed, or `None` when the pointer left
/// it or was hidden.
pub(super) type OnMoved = Box<dyn FnMut(Option<(i32, i32)>) + Send>;

struct Session {
    output_name: String,
    output: Option<wl_output::WlOutput>,
    pointer: Option<wl_pointer::WlPointer>,
    on_moved: OnMoved,
}

/// The session's compositor.
pub(super) fn display_path() -> Option<PathBuf> {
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
/// once whether the pointer can be followed.
pub(super) fn run(
    connection: &Connection,
    output_name: String,
    stop: &Signal,
    ready: &Sender<Result<(), String>>,
    on_moved: OnMoved,
) {
    let session = Session {
        output_name,
        output: None,
        pointer: None,
        on_moved,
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
    (session.on_moved)(None);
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
    // Names and capabilities come with the first answers.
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
            Event::Position { x, y } => (session.on_moved)(Some((x, y))),
            Event::Leave => (session.on_moved)(None),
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
