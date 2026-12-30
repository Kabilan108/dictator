//! Against a small compositor that only knows the clipboard.

use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use wayland_protocols::ext::data_control::v1::server::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::{self, ExtDataControlManagerV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
    Resource,
};

use super::*;

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Clipboard {
    source: Option<ExtDataControlSourceV1>,
    /// What each source offers, in order.
    offered: Vec<(ExtDataControlSourceV1, String)>,
}

impl GlobalDispatch<WlSeat, ()> for Clipboard {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        seat: New<WlSeat>,
        (): &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(seat, ());
    }
}

impl GlobalDispatch<ExtDataControlManagerV1, ()> for Clipboard {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        manager: New<ExtDataControlManagerV1>,
        (): &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(manager, ());
    }
}

impl Dispatch<WlSeat, ()> for Clipboard {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlSeat,
        _: wl_seat::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for Clipboard {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtDataControlManagerV1,
        request: ext_data_control_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use ext_data_control_manager_v1::Request;
        match request {
            Request::CreateDataSource { id } => {
                init.init(id, ());
            }
            Request::GetDataDevice { id, .. } => {
                init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Clipboard {
    fn request(
        clipboard: &mut Self,
        _: &Client,
        _: &ExtDataControlDeviceV1,
        request: ext_data_control_device_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let ext_data_control_device_v1::Request::SetSelection { source } = request
            && let Some(last) = std::mem::replace(&mut clipboard.source, source)
        {
            last.cancelled();
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for Clipboard {
    fn request(
        clipboard: &mut Self,
        _: &Client,
        source: &ExtDataControlSourceV1,
        request: ext_data_control_source_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let ext_data_control_source_v1::Request::Offer { mime_type } = request {
            clipboard.offered.push((source.clone(), mime_type));
        }
    }

    fn destroyed(
        clipboard: &mut Self,
        _: wayland_server::backend::ClientId,
        source: &ExtDataControlSourceV1,
        (): &(),
    ) {
        clipboard.source.take_if(|current| current == source);
        clipboard.offered.retain(|(offering, _)| offering != source);
    }
}

type Job = Box<dyn FnOnce(&mut Clipboard) + Send>;

/// A compositor on a socket of its own, which ends with this.
struct Compositor {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    jobs: Sender<Job>,
}

impl Compositor {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("wayland");
        let listener = ListeningSocket::bind_absolute(socket.clone()).unwrap();
        let (jobs, todo) = channel::<Job>();
        std::thread::spawn(move || run(&listener, &todo));
        Self {
            _dir: dir,
            socket,
            jobs,
        }
    }

    fn ask<T: Send + 'static>(
        &self,
        question: impl FnOnce(&mut Clipboard) -> T + Send + 'static,
    ) -> T {
        let (tell, told) = channel();
        let job: Job = Box::new(move |clipboard| tell.send(question(clipboard)).unwrap());
        self.jobs.send(job).unwrap();
        told.recv_timeout(LIMIT).unwrap()
    }

    fn mimes(&self) -> Vec<String> {
        self.ask(|clipboard| {
            let current = clipboard.source.as_ref();
            let offered = clipboard.offered.iter();
            offered
                .filter(|(source, _)| Some(source) == current)
                .map(|(_, mime)| mime.clone())
                .collect()
        })
    }

    /// Asks for the clipboard as a program that pastes does.
    fn paste(&self, mime: &'static str) -> File {
        let (ours, theirs) = std::io::pipe().unwrap();
        self.ask(move |clipboard| {
            let source = clipboard.source.as_ref().expect("nothing is copied");
            let theirs = OwnedFd::from(theirs);
            source.send(mime.into(), theirs.as_fd());
        });
        File::from(OwnedFd::from(ours))
    }

    fn offer(&self, forms: Vec<Form>) -> Result<(), String> {
        offer(&self.socket, forms, LIMIT)
    }
}

fn run(listener: &ListeningSocket, todo: &Receiver<Job>) {
    let mut display = Display::<Clipboard>::new().unwrap();
    let mut clipboard = Clipboard::default();
    let mut handle = display.handle();
    handle.create_global::<Clipboard, WlSeat, ()>(1, ());
    handle.create_global::<Clipboard, ExtDataControlManagerV1, ()>(1, ());
    loop {
        while let Some(stream) = listener.accept().unwrap() {
            handle.insert_client(stream, Arc::new(())).unwrap();
        }
        display.dispatch_clients(&mut clipboard).unwrap();
        match todo.recv_timeout(Duration::from_millis(2)) {
            Ok(job) => job(&mut clipboard),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        display.flush_clients().unwrap();
    }
}

fn read(mut from: File) -> Vec<u8> {
    let mut bytes = Vec::new();
    from.read_to_end(&mut bytes).unwrap();
    bytes
}

fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !check() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn every_form_is_offered_in_order_and_can_be_pasted_more_than_once() {
    let compositor = Compositor::start();
    // More than a pipe holds.
    let long = "words ".repeat(50_000).into_bytes();
    let forms = vec![
        ("text/uri-list", b"file:///a\r\n".to_vec()),
        ("text/plain", long.clone()),
    ];
    compositor.offer(forms).unwrap();
    assert_eq!(compositor.mimes(), ["text/uri-list", "text/plain"]);
    for _ in 0..2 {
        assert_eq!(read(compositor.paste("text/uri-list")), b"file:///a\r\n");
        assert_eq!(read(compositor.paste("text/plain")), long);
    }
    assert!(read(compositor.paste("image/png")).is_empty());
}

#[test]
fn a_program_that_does_not_read_holds_up_nobody() {
    let compositor = Compositor::start();
    let long = vec![b'x'; 1 << 20];
    let first = vec![("text/plain", long.clone())];
    compositor.offer(first).unwrap();
    let stuck = compositor.paste("text/plain");
    drop(compositor.paste("text/plain"));
    assert_eq!(read(compositor.paste("text/plain")), long);
    let second = vec![("text/plain", b"second".to_vec())];
    compositor.offer(second).unwrap();
    assert_eq!(read(compositor.paste("text/plain")), b"second");
    // It began before the clipboard changed and still gets all of it.
    assert_eq!(read(stuck), long);
}

#[test]
fn an_offer_ends_when_something_else_is_copied() {
    let compositor = Compositor::start();
    let offers = |compositor: &Compositor| {
        compositor.ask(|clipboard| clipboard.offered.iter().map(|(s, _)| s.id()).count())
    };
    compositor
        .offer(vec![("text/plain", b"1".to_vec())])
        .unwrap();
    compositor
        .offer(vec![("text/plain", b"2".to_vec())])
        .unwrap();
    eventually("the first offer ends", || offers(&compositor) == 1);
    compositor.ask(|clipboard| clipboard.source.take().unwrap().cancelled());
    eventually("the second offer ends", || offers(&compositor) == 0);
}

#[test]
fn a_compositor_that_does_not_answer_is_an_error_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland");
    let forms = || vec![("text/plain", b"x".to_vec())];
    let limit = Duration::from_millis(200);
    let error = offer(&socket, forms(), limit).unwrap_err();
    assert!(error.contains("cannot be reached"), "{error}");

    let _silent = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let started = Instant::now();
    assert_eq!(offer(&socket, forms(), limit).unwrap_err(), NO_ANSWER);
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// The compositor handles the offer after its caller has given up on it.
#[test]
fn what_was_called_a_failure_does_not_reach_the_clipboard_later() {
    let compositor = Compositor::start();
    let copied = vec![("text/plain", b"before".to_vec())];
    compositor.offer(copied).unwrap();
    let (tell, told) = sync_channel(0);
    drop(told);
    let deadline = Deadline::after(LIMIT);
    let late = vec![("text/plain", b"late".to_vec())];
    hold(&compositor.socket, late, deadline, &tell);
    eventually("the late offer is taken back", || {
        compositor.ask(|clipboard| {
            let source = clipboard.source.as_ref();
            source.is_none_or(|source| !source.is_alive())
        })
    });
}
