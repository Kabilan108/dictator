//! Sets the Wayland clipboard through `ext-data-control-v1`, which asks for no
//! window and no focus.
//!
//! Whoever sets the clipboard has to stay and hand out what is on it, so every
//! offer has a thread with a connection of its own. That ends once something
//! else is copied, here or in another program.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};

use crate::capture::input::{Deadline, connect};

/// A program that asked for the clipboard and does not read it is given up on
/// after this.
const READER_LIMIT: Duration = Duration::from_secs(10);

/// One way to take what was copied: its type and its bytes.
pub(super) type Form = (&'static str, Vec<u8>);

/// Offers every form at once on the compositor at `display`, and returns when
/// it has them. After an error they are not on the clipboard.
pub(super) fn offer(display: &Path, forms: Vec<Form>, limit: Duration) -> Result<(), String> {
    let deadline = Deadline::after(limit);
    // Without room in the channel, "set" is only said to someone who still
    // waits for it.
    let (tell, told) = sync_channel(0);
    let display = display.to_path_buf();
    std::thread::Builder::new()
        .name("capture-clipboard".into())
        .spawn(move || hold(&display, forms, deadline, &tell))
        .map_err(|error| format!("no thread could be started: {error}"))?;
    told.recv_timeout(limit)
        .unwrap_or_else(|_| Err(NO_ANSWER.into()))
}

const NO_ANSWER: &str = "the compositor did not answer";

fn hold(
    display: &Path,
    forms: Vec<Form>,
    deadline: Deadline,
    tell: &SyncSender<Result<(), String>>,
) {
    let set = connect(display, deadline)
        .map_err(|error| format!("the compositor cannot be reached: {error}"))
        .and_then(|stream| Connection::from_socket(stream).map_err(|error| error.to_string()))
        .and_then(|connection| set(&connection, forms, deadline));
    match set {
        // Ending the connection takes an offer back that nobody waited for.
        Ok((mut queue, mut holder)) => {
            if tell.send(Ok(())).is_ok() {
                while !holder.is_done() {
                    if let Err(error) = turn(&mut queue, &mut holder, None) {
                        tracing::debug!("the clipboard was let go: {error}");
                        return;
                    }
                }
            }
        }
        Err(error) => {
            let _ = tell.send(Err(error));
        }
    }
}

fn set(
    connection: &Connection,
    forms: Vec<Form>,
    deadline: Deadline,
) -> Result<(EventQueue<Holder>, Holder), String> {
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    let mut holder = Holder {
        forms,
        ..Holder::default()
    };
    connection.display().get_registry(&handle, ());
    sync(connection, &mut queue, &mut holder, deadline)?;
    let (Some(manager), Some(seat)) = (&holder.manager, &holder.seat) else {
        return Err("the compositor does not let other programs set it".into());
    };
    let source = manager.create_data_source(&handle, ());
    for (mime, _) in &holder.forms {
        source.offer((*mime).to_owned());
    }
    manager
        .get_data_device(seat, &handle, ())
        .set_selection(Some(&source));
    sync(connection, &mut queue, &mut holder, deadline)?;
    Ok((queue, holder))
}

#[derive(Default)]
struct Holder {
    forms: Vec<Form>,
    manager: Option<ExtDataControlManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    synced: bool,
    /// Something else is on the clipboard now.
    replaced: bool,
    transfers: Vec<Transfer>,
}

impl Holder {
    /// A paste that began before the clipboard changed is still finished.
    fn is_done(&self) -> bool {
        self.replaced && self.transfers.is_empty()
    }

    fn send(&mut self, mime: &str, to: File) {
        let Some(form) = self.forms.iter().position(|(known, _)| *known == mime) else {
            return;
        };
        if let Err(error) = set_nonblocking(&to) {
            tracing::debug!("a paste was not answered: {error}");
            return;
        }
        self.transfers.push(Transfer {
            to,
            form,
            sent: 0,
            moved: Instant::now(),
        });
    }

    /// Writes as much as every reader takes.
    fn serve(&mut self) {
        let forms = &self.forms;
        self.transfers
            .retain_mut(|transfer| transfer.advance(&forms[transfer.form].1));
    }
}

/// One program reading the clipboard.
struct Transfer {
    to: File,
    form: usize,
    sent: usize,
    moved: Instant,
}

impl Transfer {
    /// False when it is over.
    fn advance(&mut self, bytes: &[u8]) -> bool {
        while self.sent < bytes.len() {
            match self.to.write(&bytes[self.sent..]) {
                Ok(0) => return false,
                Ok(count) => {
                    self.sent += count;
                    self.moved = Instant::now();
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return self.moved.elapsed() < READER_LIMIT;
                }
                Err(_) => return false,
            }
        }
        false
    }
}

fn set_nonblocking(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: plain system calls on a descriptor that stays open.
    let done = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if done {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Waits until the compositor has handled everything asked of it so far.
fn sync(
    connection: &Connection,
    queue: &mut EventQueue<Holder>,
    holder: &mut Holder,
    deadline: Deadline,
) -> Result<(), String> {
    holder.synced = false;
    connection.display().sync(&queue.handle(), ());
    while !holder.synced {
        let left = deadline.left();
        if left.is_zero() {
            return Err(NO_ANSWER.into());
        }
        turn(queue, holder, Some(left))?;
    }
    Ok(())
}

fn is_busy(error: &WaylandError) -> bool {
    matches!(error, WaylandError::Io(error) if error.kind() == io::ErrorKind::WouldBlock)
}

/// Waits for the compositor and the readers once, for as long as `limit`, and
/// gives each what it can take.
fn turn(
    queue: &mut EventQueue<Holder>,
    holder: &mut Holder,
    limit: Option<Duration>,
) -> Result<(), String> {
    let lost = |error: &dyn std::fmt::Display| format!("the compositor went away: {error}");
    let handled = queue.dispatch_pending(holder).map_err(|e| lost(&e))?;
    holder.serve();
    let blocked = match queue.flush() {
        Err(error) if is_busy(&error) => true,
        flushed => flushed.map(|()| false).map_err(|e| lost(&e))?,
    };
    if handled > 0 {
        return Ok(());
    }
    let Some(read) = queue.prepare_read() else {
        return Ok(());
    };
    let on_wayland = libc::POLLIN | if blocked { libc::POLLOUT } else { 0 };
    let readers = holder.transfers.iter().map(|transfer| {
        let left = READER_LIMIT.saturating_sub(transfer.moved.elapsed());
        (transfer.to.as_raw_fd(), libc::POLLOUT, Some(left))
    });
    let (mut polled, limits): (Vec<_>, Vec<_>) = [(queue.as_fd().as_raw_fd(), on_wayland, limit)]
        .into_iter()
        .chain(readers)
        .map(|(fd, events, limit)| {
            let polled = libc::pollfd {
                fd,
                events,
                revents: 0,
            };
            (polled, limit)
        })
        .unzip();
    let timeout_ms = limits.into_iter().flatten().min().map_or(-1, |limit| {
        limit.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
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
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(()),
            _ => Err(error.to_string()),
        };
    }
    if polled[0].revents & !libc::POLLOUT != 0 {
        match read.read() {
            Err(error) if is_busy(&error) => {}
            read => {
                read.map_err(|e| lost(&e))?;
            }
        }
    }
    queue.dispatch_pending(holder).map_err(|e| lost(&e))?;
    holder.serve();
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for Holder {
    fn event(
        holder: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        if interface == ExtDataControlManagerV1::interface().name {
            holder.manager = Some(registry.bind(name, 1, handle, ()));
        } else if interface == wl_seat::WlSeat::interface().name && holder.seat.is_none() {
            holder.seat = Some(registry.bind(name, 1, handle, ()));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Holder {
    fn event(
        holder: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        holder.synced = true;
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for Holder {
    fn event(
        holder: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                holder.send(&mime_type, File::from(fd));
            }
            ext_data_control_source_v1::Event::Cancelled => {
                holder.replaced = true;
                source.destroy();
            }
            _ => {}
        }
    }
}

/// The device also tells of everything that is copied, which is not wanted.
impl Dispatch<ExtDataControlDeviceV1, ()> for Holder {
    fn event(
        holder: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => id.destroy(),
            // The seat is gone, and its clipboard with it.
            ext_data_control_device_v1::Event::Finished => holder.replaced = true,
            _ => {}
        }
    }

    event_created_child!(Holder, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

delegate_noop!(Holder: ExtDataControlManagerV1);
delegate_noop!(Holder: ignore ExtDataControlOfferV1);
delegate_noop!(Holder: ignore wl_seat::WlSeat);

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
