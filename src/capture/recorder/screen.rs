//! Pictures of one output through `ext-image-copy-capture-v1`, into GPU memory
//! where that works and shared memory where it does not.
//!
//! The compositor only answers a capture request once the output changed, so a
//! still screen costs nothing. Every resume opens a new session, whose first
//! picture comes at once: nothing drawn during a pause reaches the movie, and
//! what is on screen afterwards does not wait for the next change.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ffmpeg_sys_next as ff;
use memmap2::MmapRaw;
use tracing::{info, warn};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options as CaptureOptions},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

use super::cuda::Cuda;
use super::ffi::Frame;
use super::gpu::{Gpu, GpuPicture, XRGB8888};
use crate::capture::clock::monotonic_ns;
use crate::capture::model::{Rect, Target, TargetMode};

/// One being filled, one waiting, one in the encoder, one kept for repeating,
/// and one spare for a slow moment.
const BUFFERS: usize = 5;
const RETRY_AFTER_NS: u64 = 100_000_000;
const MAX_FAILURES: u32 = 30;
/// A presentation time further than this from now is not from our clock.
const PLAUSIBLE_NS: u64 = 1_000_000_000;
const FIRST_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Picture {
    pub frame: Frame,
    pub at_ns: u64,
    /// The first of a session, which shows the screen as it already was.
    pub first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Waiting,
    Capturing { session: u64 },
    Paused,
    Stopped,
}

/// Tells the capture thread what to do from other threads.
pub(super) struct Control {
    mode: Mutex<Mode>,
    sessions: AtomicU64,
    wake: Arc<Wake>,
    /// Refreshes skipped because every buffer was still being encoded.
    pub dropped: AtomicU64,
}

impl Control {
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            mode: Mutex::new(Mode::Waiting),
            sessions: AtomicU64::new(0),
            wake: Arc::new(Wake::new()?),
            dropped: AtomicU64::new(0),
        }))
    }

    pub fn capture(&self) {
        let session = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        self.set(Mode::Capturing { session });
    }

    pub fn pause(&self) {
        self.set(Mode::Paused);
    }

    pub fn stop(&self) {
        self.set(Mode::Stopped);
    }

    fn set(&self, mode: Mode) {
        let mut current = self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        if *current != Mode::Stopped {
            *current = mode;
        }
        drop(current);
        self.wake.notify();
    }

    fn mode(&self) -> Mode {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Wake(OwnedFd);

impl Wake {
    fn new() -> Result<Self> {
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        ensure!(
            fd >= 0,
            "could not create an event: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: as above.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn notify(&self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: writes eight bytes from a live array. The write only fails
        // when a wake-up is already pending.
        unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }

    fn clear(&self) {
        let mut count = [0u8; 8];
        // SAFETY: reads into a live array of the size an eventfd returns.
        unsafe { libc::read(self.0.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
    }
}

/// The recorded part of an output, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Crop {
    /// `frame` in the pixels of an output showing `logical` with `size`
    /// pixels, cut to the output and to the even sizes H.264 needs.
    pub fn new(frame: Rect, logical: Rect, size: (u32, u32)) -> Result<Self> {
        ensure!(
            logical.width > 0.0 && logical.height > 0.0,
            "the output has no size"
        );
        let span = |from: f64, length: f64, origin: f64, logical: f64, pixels: u32| {
            let scale = f64::from(pixels) / logical;
            let edge = |at: f64| {
                ((at - origin) * scale)
                    .round()
                    .clamp(0.0, f64::from(pixels))
            };
            let start = edge(from) as u32;
            (start, (edge(from + length) as u32 - start) & !1)
        };
        let (x, width) = span(frame.x, frame.width, logical.x, logical.width, size.0);
        let (y, height) = span(frame.y, frame.height, logical.y, logical.height, size.1);
        ensure!(
            width >= 2 && height >= 2,
            "the selected area is not on the output"
        );
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// How an output's upright pixels lie in its buffer: `wl_output.transform`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Turn {
    quarters: u8,
    flipped: bool,
}

impl Turn {
    fn from(transform: wl_output::Transform) -> Self {
        let value = transform as u32 as u8;
        Self {
            quarters: value & 3,
            flipped: value & 4 != 0,
        }
    }

    fn is_none(self) -> bool {
        self.quarters == 0 && !self.flipped
    }

    fn upright(self, (width, height): (u32, u32)) -> (u32, u32) {
        if self.quarters % 2 == 1 {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// Where upright pixel `x`, `y` of an upright `size` is in the buffer.
    fn locate(self, x: u32, y: u32, (width, height): (u32, u32)) -> (u32, u32) {
        let x = if self.flipped { width - 1 - x } else { x };
        match self.quarters {
            0 => (x, y),
            1 => (y, width - 1 - x),
            2 => (width - 1 - x, height - 1 - y),
            _ => (height - 1 - y, x),
        }
    }
}

/// A connected capture of one output, ready to run.
pub(super) struct Screen {
    queue: EventQueue<State>,
    state: State,
    manager: ExtImageCopyCaptureManagerV1,
    source: ExtImageCaptureSourceV1,
    shm: wl_shm::WlShm,
    options: CaptureOptions,
    session: Option<ExtImageCopyCaptureSessionV1>,
    crop: Crop,
    turn: Turn,
    /// The output's size as it lies in a buffer.
    whole: (u32, u32),
    gpu: Option<(Arc<Gpu>, ZwpLinuxDmabufV1)>,
    buffers: Vec<Buffer>,
    pixels: ff::AVPixelFormat,
}

/// What FFmpeg calls a shared-memory format it can encode.
fn pixels_of(format: wl_shm::Format) -> Option<ff::AVPixelFormat> {
    // Wayland names little-endian words, FFmpeg the bytes in memory.
    match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => {
            Some(ff::AVPixelFormat::AV_PIX_FMT_BGR0)
        }
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => {
            Some(ff::AVPixelFormat::AV_PIX_FMT_RGB0)
        }
        _ => None,
    }
}

impl Screen {
    pub fn connect(target: &Target, cursor: bool) -> Result<Self> {
        let connection =
            Connection::connect_to_env().context("could not connect to the compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .context("could not list the compositor's interfaces")?;
        let handle = queue.handle();
        let missing = "the compositor does not support ext-image-copy-capture-v1";
        let manager: ExtImageCopyCaptureManagerV1 =
            globals.bind(&handle, 1..=1, ()).context(missing)?;
        let sources: ExtOutputImageCaptureSourceManagerV1 =
            globals.bind(&handle, 1..=1, ()).context(missing)?;
        let shm: wl_shm::WlShm = globals
            .bind(&handle, 1..=1, ())
            .context("the compositor has no shared memory")?;
        let xdg_outputs: ZxdgOutputManagerV1 = globals
            .bind(&handle, 1..=3, ())
            .context("the compositor does not say where outputs are")?;

        let mut state = State::default();
        bind_outputs(&globals, &handle, &xdg_outputs, &mut state);
        queue.roundtrip(&mut state)?;
        let output = state
            .outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(&target.output))
            .with_context(|| {
                let names: Vec<_> = state
                    .outputs
                    .iter()
                    .filter_map(|o| o.name.as_deref())
                    .collect();
                format!(
                    "there is no output {} (only {})",
                    target.output,
                    names.join(", ")
                )
            })?;
        let logical = output.logical;
        let turn = Turn::from(output.transform);
        let source = sources.create_source(&output.output, &handle, ());

        let mut screen = Self {
            queue,
            state,
            manager,
            source,
            shm,
            options: if cursor {
                CaptureOptions::PaintCursors
            } else {
                CaptureOptions::empty()
            },
            session: None,
            crop: Crop {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            turn,
            whole: (0, 0),
            gpu: None,
            buffers: Vec::new(),
            pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        };
        screen.open_session(0);
        screen.wait_for_constraints(&connection)?;
        screen.whole = screen.state.offer.size;
        let size = turn.upright(screen.whole);
        let whole = target.mode == TargetMode::Display && target.frame.width <= 0.0;
        screen.crop = Crop::new(if whole { logical } else { target.frame }, logical, size)?;
        screen.gpu = match screen.open_gpu(&globals) {
            Ok(gpu) => Some(gpu),
            Err(err) => {
                warn!(
                    err = format!("{err:#}"),
                    "pictures go through shared memory"
                );
                None
            }
        };
        Ok(screen)
    }

    fn open_gpu(&self, globals: &GlobalList) -> Result<(Arc<Gpu>, ZwpLinuxDmabufV1)> {
        let offer = &self.state.offer;
        let device = offer
            .device
            .context("the compositor offers no GPU memory")?;
        let importer = globals
            .bind(&self.queue.handle(), 3..=3, ())
            .context("the compositor takes no GPU memory")?;
        Ok((Gpu::open(device, &offer.modifiers)?, importer))
    }

    /// The movie's size.
    pub fn size(&self) -> (u32, u32) {
        (self.crop.width, self.crop.height)
    }

    /// The format of pictures in system memory.
    pub fn pixels(&self) -> ff::AVPixelFormat {
        self.pixels
    }

    /// Makes buffers that go to the NVIDIA encoder without touching the CPU, or
    /// `None` where that cannot work.
    pub fn allocate_for_cuda(&mut self) -> Option<Arc<Cuda>> {
        let (gpu, _) = self.gpu.as_ref()?;
        if !self.turn.is_none() {
            return None;
        }
        let made = Cuda::open(gpu.uuid, self.size())
            .and_then(|cuda| self.allocate_on_gpu(Some(&cuda)).map(|()| cuda));
        match made {
            Ok(cuda) => {
                info!("pictures stay on the GPU");
                Some(cuda)
            }
            Err(err) => {
                info!(err = format!("{err:#}"), "CUDA cannot take the pictures");
                None
            }
        }
    }

    /// The GPU pictures behind the buffers.
    pub fn gpu_pictures(&self) -> Vec<Arc<GpuPicture>> {
        self.buffers
            .iter()
            .filter_map(|buffer| match &buffer.memory {
                Memory::Gpu(picture) => Some(Arc::clone(picture)),
                Memory::Shared(_) => None,
            })
            .collect()
    }

    /// Makes buffers that end in system memory.
    pub fn allocate_for_cpu(&mut self) -> Result<()> {
        if self.gpu.is_some() {
            match self.allocate_on_gpu(None) {
                Ok(()) => {
                    info!("the GPU copies pictures to system memory");
                    self.pixels = ff::AVPixelFormat::AV_PIX_FMT_BGR0;
                    return Ok(());
                }
                Err(err) => {
                    warn!(
                        err = format!("{err:#}"),
                        "pictures go through shared memory"
                    );
                }
            }
        }
        let (format, pixels) = self.state.offer.shared_format()?;
        self.buffers.clear();
        for _ in 0..BUFFERS {
            let buffer = Buffer::shared(&self.shm, self.whole, format, &self.queue.handle())?;
            self.buffers.push(buffer);
        }
        self.pixels = pixels;
        Ok(())
    }

    fn allocate_on_gpu(&mut self, cuda: Option<&Arc<Cuda>>) -> Result<()> {
        let (gpu, importer) = self.gpu.clone().context("there is no GPU")?;
        let area = self.buffer_area();
        let part = (area.x, area.y, area.width, area.height);
        self.buffers.clear();
        for _ in 0..BUFFERS {
            let (picture, shared) = GpuPicture::new(&gpu, self.whole, part, cuda)?;
            let handle = self.queue.handle();
            let params = importer.create_params(&handle, ());
            params.add(
                shared.fd.as_fd(),
                0,
                shared.offset,
                shared.stride,
                (shared.modifier >> 32) as u32,
                shared.modifier as u32,
            );
            params.create(
                self.whole.0 as i32,
                self.whole.1 as i32,
                XRGB8888,
                zwp_linux_buffer_params_v1::Flags::empty(),
            );
            self.state.imported = None;
            while self.state.imported.is_none() {
                self.queue
                    .blocking_dispatch(&mut self.state)
                    .context("lost the compositor")?;
            }
            params.destroy();
            let buffer = self
                .state
                .imported
                .take()
                .flatten()
                .context("the compositor refused the GPU's memory")?;
            self.buffers
                .push(Buffer::new(Memory::Gpu(Arc::new(picture)), buffer));
        }
        Ok(())
    }

    fn wait_for_constraints(&mut self, connection: &Connection) -> Result<()> {
        let deadline = monotonic_ns() + FIRST_ANSWER_TIMEOUT.as_nanos() as u64;
        while !self.state.offer.complete {
            ensure!(!self.state.stopped, "the compositor refused the capture");
            let now = monotonic_ns();
            ensure!(now < deadline, "the compositor did not answer");
            self.wait(connection.as_fd().as_raw_fd(), None, Some(deadline - now))?;
        }
        Ok(())
    }

    fn open_session(&mut self, generation: u64) {
        self.close_session();
        self.state.generation = generation;
        self.state.offer = Offer::default();
        self.state.stopped = false;
        self.state.capture = Capture::default();
        self.session = Some(self.manager.create_session(
            &self.source,
            self.options,
            &self.queue.handle(),
            generation,
        ));
    }

    fn close_session(&mut self) {
        if let Some(frame) = self.state.capture.frame.take() {
            frame.destroy();
        }
        if let Some(session) = self.session.take() {
            session.destroy();
        }
    }

    /// Dispatches events, waiting for some at most `timeout_ns`.
    fn wait(&mut self, wayland: i32, wake: Option<&Wake>, timeout_ns: Option<u64>) -> Result<()> {
        if self.queue.dispatch_pending(&mut self.state)? > 0 {
            return Ok(());
        }
        let blocked = match self.queue.flush() {
            Err(err) if is_busy(&err) => true,
            flushed => {
                flushed.context("lost the compositor")?;
                false
            }
        };
        let Some(read) = self.queue.prepare_read() else {
            return Ok(());
        };
        let mut fds = [
            libc::pollfd {
                fd: wayland,
                events: libc::POLLIN | if blocked { libc::POLLOUT } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: wake.map_or(-1, |wake| wake.0.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = timeout_ns.map(|ns| libc::timespec {
            tv_sec: (ns / 1_000_000_000) as i64,
            tv_nsec: (ns % 1_000_000_000) as i64,
        });
        let timeout = timeout
            .as_ref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: both arrays outlive the call; negative descriptors are skipped.
        let ready = unsafe { libc::ppoll(fds.as_mut_ptr(), 2, timeout, std::ptr::null()) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("could not wait for the compositor");
            }
            return Ok(());
        }
        if fds[1].revents != 0
            && let Some(wake) = wake
        {
            wake.clear();
        }
        if fds[0].revents & !libc::POLLOUT != 0 {
            match read.read() {
                Err(err) if is_busy(&err) => {}
                read => {
                    read.context("lost the compositor")?;
                }
            }
            self.queue.dispatch_pending(&mut self.state)?;
        }
        Ok(())
    }

    /// Captures until told to stop, giving each new picture to `show`, at most
    /// `fps` a second.
    pub fn run(mut self, fps: u32, control: &Control, mut show: impl FnMut(Picture)) -> Result<()> {
        let interval = 1_000_000_000 / u64::from(fps.max(1));
        let wayland = self.queue.as_fd().as_raw_fd();
        let mut session = 0;
        let mut first = true;
        let mut due = 0;
        let mut failures = 0;
        let mut blocked_since: Option<u64> = None;
        loop {
            match control.mode() {
                Mode::Stopped => {
                    self.close_session();
                    let _ = self.queue.flush();
                    return Ok(());
                }
                Mode::Waiting => {}
                Mode::Paused => {
                    self.close_session();
                    blocked_since = None;
                }
                Mode::Capturing { session: wanted } => {
                    if session != wanted {
                        session = wanted;
                        first = true;
                        due = 0;
                        self.open_session(wanted);
                    }
                }
            }
            ensure!(!self.state.stopped, "the output is gone");
            if self.state.offer.complete && self.state.offer.size != self.whole {
                bail!("the output changed its resolution");
            }

            match self.state.capture.result.take() {
                Some(Ok(())) => {
                    failures = 0;
                    let changed = first || self.state.capture.touches(self.buffer_area());
                    let at_ns = plausible(self.state.capture.presented_ns);
                    if let Some(index) = self.state.capture.buffer.take()
                        && changed
                    {
                        let frame = self.picture(&self.buffers[index], &control.wake)?;
                        show(Picture {
                            frame,
                            at_ns,
                            first,
                        });
                        first = false;
                    }
                }
                Some(Err(reason)) => {
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        bail!("the compositor keeps refusing pictures ({reason})");
                    }
                    warn!(reason, "a picture failed; asking again");
                    due = monotonic_ns() + RETRY_AFTER_NS;
                    self.state.capture.buffer = None;
                }
                None => {}
            }

            let mut timeout = None;
            let idle = self.state.capture.frame.is_none();
            if idle && self.session.is_some() && session > 0 && self.state.offer.complete {
                let now = monotonic_ns();
                let free = self.buffers.iter().position(Buffer::is_free);
                if now < due {
                    timeout = Some(due - now);
                } else if let Some(index) = free {
                    if let Some(since) = blocked_since.take() {
                        let missed = now.saturating_sub(since) / interval;
                        control.dropped.fetch_add(missed, Ordering::Relaxed);
                    }
                    // Adding to when the last one was due rather than to now
                    // keeps the average rate at `fps` on a faster output.
                    due = (due + interval).max(now.saturating_sub(interval));
                    self.request(index);
                } else {
                    blocked_since.get_or_insert(now);
                }
            }
            self.wait(wayland, Some(&control.wake), timeout)?;
        }
    }

    fn request(&mut self, index: usize) {
        let Some(session) = &self.session else {
            return;
        };
        let frame = session.create_frame(&self.queue.handle(), self.state.generation);
        frame.attach_buffer(&self.buffers[index].buffer);
        frame.damage_buffer(0, 0, self.whole.0 as i32, self.whole.1 as i32);
        frame.capture();
        self.state.capture = Capture {
            frame: Some(frame),
            buffer: Some(index),
            ..Capture::default()
        };
    }

    /// The crop as it lies in the buffer.
    fn buffer_area(&self) -> Crop {
        let size = self.turn.upright(self.whole);
        let Crop {
            x,
            y,
            width,
            height,
        } = self.crop;
        let a = self.turn.locate(x, y, size);
        let b = self.turn.locate(x + width - 1, y + height - 1, size);
        Crop {
            x: a.0.min(b.0),
            y: a.1.min(b.1),
            width: a.0.abs_diff(b.0) + 1,
            height: a.1.abs_diff(b.1) + 1,
        }
    }

    /// What was captured into `buffer`, upright and cropped. Where the picture
    /// is upright already nothing is copied: the buffer is not captured into
    /// again until every reference to the frame is gone.
    fn picture(&self, buffer: &Buffer, wake: &Arc<Wake>) -> Result<Frame> {
        let area = self.buffer_area();
        let (pixels, stride) = match &buffer.memory {
            Memory::Shared(memory) => {
                let stride = self.whole.0 as usize * 4;
                let offset = area.y as usize * stride + area.x as usize * 4;
                // SAFETY: the area lies inside the mapping.
                (Some(unsafe { memory.as_ptr().add(offset) }), stride)
            }
            Memory::Gpu(picture) => {
                picture.copy()?;
                (picture.cpu(), picture.stride)
            }
        };
        if let Some(from) = pixels
            && !self.turn.is_none()
        {
            let mut frame = Frame::video(self.crop.width, self.crop.height, self.pixels)?;
            // SAFETY: `from` holds the area, which nobody writes any more.
            unsafe { turn_pixels(from, stride, self.turn, &mut frame) };
            return Ok(frame);
        }
        let frame = buffer.lend(wake)?;
        // SAFETY: the frame is ours, and its lease keeps the pixels alive.
        unsafe {
            let raw = frame.as_ptr();
            (*raw).width = area.width as i32;
            (*raw).height = area.height as i32;
            if let Some(from) = pixels {
                (*raw).format = self.pixels as i32;
                (*raw).data[0] = from.cast_mut();
                (*raw).linesize[0] = stride as i32;
            }
        }
        if let Memory::Gpu(picture) = &buffer.memory
            && let Some(memory) = picture.cuda()
        {
            memory.describe(&frame, stride)?;
        }
        Ok(frame)
    }
}

/// Fills `frame` with the upright picture at `from`.
///
/// # Safety
/// `from` must point at the picture as `turn` lays it out, `stride` bytes a row.
unsafe fn turn_pixels(from: *const u8, stride: usize, turn: Turn, frame: &mut Frame) {
    /// Small enough that a tile's rows and columns stay in the cache.
    const TILE: usize = 32;
    let size = (frame.width(), frame.height());
    let place = |x, y| {
        let (x, y) = turn.locate(x, y, size);
        y as isize * stride as isize + x as isize * 4
    };
    // Every turn moves a fixed distance per pixel and per row.
    let start = place(0, 0);
    let (across, down) = (place(1, 0) - start, place(0, 1) - start);
    let (width, height) = (size.0 as usize, size.1 as usize);
    // SAFETY: `locate` stays inside the picture, and the frame has its buffer.
    unsafe {
        let raw = frame.as_ptr();
        let (to, to_stride) = ((*raw).data[0], (*raw).linesize[0] as usize);
        let from_row = |y: usize| from.offset(start + down * y as isize);
        if across == 4 {
            for y in 0..height {
                std::ptr::copy_nonoverlapping(from_row(y), to.add(y * to_stride), width * 4);
            }
            return;
        }
        for top in (0..height).step_by(TILE) {
            for left in (0..width).step_by(TILE) {
                for y in top..(top + TILE).min(height) {
                    let from = from_row(y);
                    let to = to.add(y * to_stride).cast::<u32>();
                    for x in left..(left + TILE).min(width) {
                        let pixel = from.offset(across * x as isize).cast::<u32>();
                        to.add(x).write_unaligned(pixel.read_unaligned());
                    }
                }
            }
        }
    }
}

/// The socket has nothing to give or no room right now, which is no error.
fn is_busy(err: &WaylandError) -> bool {
    matches!(err, WaylandError::Io(err) if err.kind() == std::io::ErrorKind::WouldBlock)
}

fn plausible(presented_ns: Option<u64>) -> u64 {
    let now = monotonic_ns();
    presented_ns
        .filter(|at| at.abs_diff(now) < PLAUSIBLE_NS)
        .unwrap_or(now)
}

#[derive(Clone)]
enum Memory {
    /// The whole output.
    Shared(Arc<MmapRaw>),
    /// The recorded part, once copied.
    Gpu(Arc<GpuPicture>),
}

struct Buffer {
    memory: Memory,
    buffer: wl_buffer::WlBuffer,
    lent: Arc<AtomicBool>,
}

/// Keeps a buffer's memory alive and marks it free once FFmpeg lets go.
struct Lease {
    _memory: Memory,
    lent: Arc<AtomicBool>,
    wake: Arc<Wake>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.lent.store(false, Ordering::Release);
        self.wake.notify();
    }
}

unsafe extern "C" fn end_lease(opaque: *mut libc::c_void, _data: *mut u8) {
    // SAFETY: `opaque` is the box `lend` leaked, released exactly once.
    drop(unsafe { Box::from_raw(opaque.cast::<Lease>()) });
}

impl Buffer {
    fn new(memory: Memory, buffer: wl_buffer::WlBuffer) -> Self {
        Self {
            memory,
            buffer,
            lent: Arc::new(AtomicBool::new(false)),
        }
    }

    fn shared(
        shm: &wl_shm::WlShm,
        (width, height): (u32, u32),
        format: wl_shm::Format,
        handle: &QueueHandle<State>,
    ) -> Result<Self> {
        let stride = width as usize * 4;
        let size = stride * height as usize;
        // SAFETY: a new descriptor that nothing else owns.
        let file = unsafe {
            let fd = libc::memfd_create(c"dictator-capture".as_ptr(), libc::MFD_CLOEXEC);
            ensure!(
                fd >= 0,
                "could not allocate a picture: {}",
                std::io::Error::last_os_error()
            );
            File::from_raw_fd(fd)
        };
        file.set_len(size as u64)
            .context("could not allocate a picture")?;
        let memory = MmapRaw::map_raw(&file).context("could not map a picture")?;
        let size = i32::try_from(size).context("the output is too large")?;
        let pool = shm.create_pool(file.as_fd(), size, handle, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            handle,
            (),
        );
        pool.destroy();
        Ok(Self::new(Memory::Shared(Arc::new(memory)), buffer))
    }

    fn is_free(&self) -> bool {
        !self.lent.load(Ordering::Acquire)
    }

    /// An empty frame that holds on to this buffer.
    fn lend(&self, wake: &Arc<Wake>) -> Result<Frame> {
        let frame = Frame::new()?;
        self.lent.store(true, Ordering::Release);
        let lease = Box::into_raw(Box::new(Lease {
            _memory: self.memory.clone(),
            lent: Arc::clone(&self.lent),
            wake: Arc::clone(wake),
        }));
        // SAFETY: FFmpeg only counts references to this buffer; the pixels are
        // reached through the frame's own pointers. `end_lease` runs when the
        // last reference goes.
        unsafe {
            let reference = ff::av_buffer_create(
                lease.cast(),
                size_of::<Lease>(),
                Some(end_lease),
                lease.cast(),
                ff::AV_BUFFER_FLAG_READONLY,
            );
            if reference.is_null() {
                drop(Box::from_raw(lease));
                bail!("out of memory for a picture");
            }
            (*frame.as_ptr()).buf[0] = reference;
        }
        Ok(frame)
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

#[derive(Default)]
struct State {
    outputs: Vec<OutputInfo>,
    /// Events of sessions other than this one are leftovers.
    generation: u64,
    offer: Offer,
    stopped: bool,
    capture: Capture,
    /// The compositor's answer to the last GPU buffer; empty if it refused.
    imported: Option<Option<wl_buffer::WlBuffer>>,
}

struct OutputInfo {
    output: wl_output::WlOutput,
    name: Option<String>,
    transform: wl_output::Transform,
    logical: Rect,
}

/// What buffers a session takes.
#[derive(Default)]
struct Offer {
    size: (u32, u32),
    formats: Vec<wl_shm::Format>,
    device: Option<libc::dev_t>,
    /// For [`XRGB8888`] in GPU memory.
    modifiers: Vec<u64>,
    complete: bool,
}

impl Offer {
    fn shared_format(&self) -> Result<(wl_shm::Format, ff::AVPixelFormat)> {
        self.formats
            .iter()
            .find_map(|&format| Some((format, pixels_of(format)?)))
            .with_context(|| {
                format!(
                    "the compositor offers no 32-bit pictures, only {:?}",
                    self.formats
                )
            })
    }
}

/// The picture being captured.
#[derive(Default)]
struct Capture {
    frame: Option<ExtImageCopyCaptureFrameV1>,
    buffer: Option<usize>,
    damage: Vec<(i32, i32, i32, i32)>,
    presented_ns: Option<u64>,
    result: Option<std::result::Result<(), &'static str>>,
}

impl Capture {
    /// Something inside `area` changed since the last picture.
    fn touches(&self, area: Crop) -> bool {
        let overlaps = |at: i32, length: i32, from: u32, size: u32| {
            i64::from(at) < i64::from(from) + i64::from(size)
                && i64::from(at) + i64::from(length) > i64::from(from)
        };
        self.damage.is_empty()
            || self.damage.iter().any(|&(x, y, width, height)| {
                overlaps(x, width, area.x, area.width) && overlaps(y, height, area.y, area.height)
            })
    }
}

fn bind_outputs(
    globals: &GlobalList,
    handle: &QueueHandle<State>,
    xdg_outputs: &ZxdgOutputManagerV1,
    state: &mut State,
) {
    let outputs: Vec<_> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|global| global.interface == "wl_output")
            .map(|global| (global.name, global.version.min(4)))
            .collect()
    });
    for (name, version) in outputs {
        let index = state.outputs.len();
        let output: wl_output::WlOutput = globals.registry().bind(name, version, handle, index);
        xdg_outputs.get_xdg_output(&output, handle, index);
        state.outputs.push(OutputInfo {
            output,
            name: None,
            transform: wl_output::Transform::Normal,
            logical: Rect::default(),
        });
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => output.transform = transform,
            wl_output::Event::Name { name } => output.name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.logical.x = f64::from(x);
                output.logical.y = f64::from(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.logical.width = f64::from(width);
                output.logical.height = f64::from(height);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        generation: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        if *generation != state.generation {
            return;
        }
        // A new batch of constraints replaces the last one.
        if state.offer.complete && !matches!(event, Event::Stopped | Event::Done) {
            state.offer = Offer {
                size: state.offer.size,
                ..Offer::default()
            };
        }
        match event {
            Event::BufferSize { width, height } => state.offer.size = (width, height),
            Event::ShmFormat {
                format: WEnum::Value(format),
            } => state.offer.formats.push(format),
            Event::DmabufDevice { device } => {
                state.offer.device = device.try_into().ok().map(libc::dev_t::from_ne_bytes);
            }
            Event::DmabufFormat { format, modifiers } if format == XRGB8888 => {
                state.offer.modifiers = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|modifier| u64::from_ne_bytes(*modifier))
                    .collect();
            }
            Event::Done => state.offer.complete = true,
            Event::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for State {
    fn event(
        state: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        generation: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        if *generation != state.generation {
            return;
        }
        let capture = &mut state.capture;
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => capture.damage.push((x, y, width, height)),
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo);
                capture.presented_ns = seconds
                    .checked_mul(1_000_000_000)
                    .and_then(|ns| ns.checked_add(u64::from(tv_nsec)));
            }
            Event::Ready => {
                capture.result = Some(Ok(()));
                capture.frame = None;
                frame.destroy();
            }
            Event::Failed { reason } => {
                if reason == WEnum::Value(FailureReason::Stopped) {
                    state.stopped = true;
                }
                capture.result = Some(Err(match reason {
                    WEnum::Value(FailureReason::BufferConstraints) => "wrong buffer",
                    WEnum::Value(FailureReason::Stopped) => "stopped",
                    _ => "unknown reason",
                }));
                capture.frame = None;
                frame.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.imported = Some(Some(buffer));
            }
            zwp_linux_buffer_params_v1::Event::Failed => state.imported = Some(None),
            _ => {}
        }
    }

    event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, ()),
    ]);
}

delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ZxdgOutputManagerV1);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_region_becomes_even_pixels_of_its_output() {
        let logical = rect(1920.0, 100.0, 1720.0, 720.0);
        let crop = Crop::new(rect(1930.0, 110.0, 100.5, 50.0), logical, (3440, 1440)).unwrap();
        assert_eq!(
            (crop.x, crop.y, crop.width, crop.height),
            (20, 20, 200, 100)
        );
        let odd = Crop::new(rect(1920.0, 100.0, 50.5, 33.5), logical, (3440, 1440)).unwrap();
        assert_eq!((odd.width, odd.height), (100, 66));
    }

    #[test]
    fn a_region_is_cut_to_its_output() {
        let logical = rect(0.0, 0.0, 1000.0, 500.0);
        let crop = Crop::new(rect(-50.0, 400.0, 200.0, 200.0), logical, (1500, 750)).unwrap();
        assert_eq!(
            (crop.x, crop.y, crop.width, crop.height),
            (0, 600, 224, 150)
        );
        assert!(Crop::new(rect(2000.0, 0.0, 100.0, 100.0), logical, (1500, 750)).is_err());
    }

    #[test]
    fn every_turn_is_undone() {
        // An upright 3x2 picture holding 0..6, as each transform stores it.
        let stored: [(u32, [u32; 6]); 8] = [
            (0, [0, 1, 2, 3, 4, 5]),
            (1, [2, 5, 1, 4, 0, 3]),
            (2, [5, 4, 3, 2, 1, 0]),
            (3, [3, 0, 4, 1, 5, 2]),
            (4, [2, 1, 0, 5, 4, 3]),
            (5, [0, 3, 1, 4, 2, 5]),
            (6, [3, 4, 5, 0, 1, 2]),
            (7, [5, 2, 4, 1, 3, 0]),
        ];
        for (value, buffer) in stored {
            let turn = Turn {
                quarters: value as u8 & 3,
                flipped: value & 4 != 0,
            };
            let width = if turn.quarters % 2 == 1 { 2 } else { 3 };
            let mut frame = Frame::video(3, 2, ff::AVPixelFormat::AV_PIX_FMT_BGR0).unwrap();
            // SAFETY: `buffer` holds the picture as `turn` lays it out.
            unsafe { turn_pixels(buffer.as_ptr().cast(), width * 4, turn, &mut frame) };
            let upright: Vec<u32> = frame
                .rows(12)
                .flat_map(|row| row.as_chunks::<4>().0.iter())
                .map(|pixel| u32::from_ne_bytes(*pixel))
                .collect();
            assert_eq!(upright, [0, 1, 2, 3, 4, 5], "transform {value}");
        }
    }

    #[test]
    fn only_changes_inside_the_region_count() {
        let area = Crop {
            x: 100,
            y: 100,
            width: 50,
            height: 50,
        };
        let capture = |damage| Capture {
            damage,
            ..Capture::default()
        };
        assert!(!capture(vec![(0, 0, 100, 400), (150, 0, 20, 400)]).touches(area));
        assert!(capture(vec![(0, 0, 10, 10), (149, 149, 5, 5)]).touches(area));
        assert!(capture(Vec::new()).touches(area));
    }
}
