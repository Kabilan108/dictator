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
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use ffmpeg_sys_next as ff;
use memmap2::{MmapOptions, MmapRaw};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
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
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_EVERY_NS: u64 = 50_000_000;

/// What FFmpeg may read past the end of a picture.
const PADDING: usize = 256;
const ROW_ALIGNMENT: usize = 64;

pub(super) struct Picture {
    pub frame: Frame,
    /// When it was on screen: when it got there, or when it was asked for if it
    /// was there already.
    pub at_ns: u64,
    /// When it had been captured, so nothing in it is newer than this.
    pub taken_ns: u64,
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
    /// All of an output, but for an odd last row or column.
    pub fn whole((width, height): (u32, u32)) -> Result<Self> {
        Self {
            x: 0,
            y: 0,
            width: width & !1,
            height: height & !1,
        }
        .checked()
    }

    /// `frame` in the pixels of an output that is `size` pixels large and
    /// placed at `logical`, cut to the output and to the even sizes H.264
    /// needs. `scale` is pixels per logical unit.
    pub fn new(frame: Rect, logical: Rect, size: (u32, u32), scale: f64) -> Result<Self> {
        ensure!(
            logical.width > 0.0 && logical.height > 0.0,
            "the output has no size"
        );
        let span = |from: f64, length: f64, origin: f64, logical: f64, pixels: u32| {
            let pixels = f64::from(pixels);
            // Outputs report their logical size in whole units, so a scale
            // worked out from it is slightly off. It only shows when `scale`
            // belongs to another arrangement of the outputs.
            let agrees = scale > 0.0 && (pixels / scale - logical).abs() <= 1.0;
            let scale = if agrees { scale } else { pixels / logical };
            let edge = |at: f64| ((at - origin) * scale).round().clamp(0.0, pixels);
            let start = edge(from) as u32;
            (start, (edge(from + length) as u32 - start) & !1)
        };
        let (x, width) = span(frame.x, frame.width, logical.x, logical.width, size.0);
        let (y, height) = span(frame.y, frame.height, logical.y, logical.height, size.1);
        Self {
            x,
            y,
            width,
            height,
        }
        .checked()
    }

    fn checked(self) -> Result<Self> {
        ensure!(
            self.width >= 2 && self.height >= 2,
            "the selected area is not on the output"
        );
        Ok(self)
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
    /// Ends the waits of getting ready.
    cancel: CancellationToken,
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
    /// Fails soon after `cancel` fires, even if the compositor never answers.
    pub fn connect(target: &Target, cursor: bool, cancel: &CancellationToken) -> Result<Self> {
        let connection =
            Connection::connect_to_env().context("could not connect to the compositor")?;
        Self::connect_on(&connection, target, cursor, cancel)
    }

    fn connect_on(
        connection: &Connection,
        target: &Target,
        cursor: bool,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let mut queue = connection.new_event_queue::<State>();
        let handle = queue.handle();
        let mut state = State::default();
        let globals = Globals::list(connection, &mut queue, &mut state, cancel)?;
        let missing = "the compositor does not support ext-image-copy-capture-v1";
        let manager: ExtImageCopyCaptureManagerV1 = globals.bind(&handle, 1).context(missing)?;
        let sources: ExtOutputImageCaptureSourceManagerV1 =
            globals.bind(&handle, 1).context(missing)?;
        let shm: wl_shm::WlShm = globals
            .bind(&handle, 1)
            .context("the compositor has no shared memory")?;
        let xdg_outputs: ZxdgOutputManagerV1 = globals
            .bind(&handle, 3)
            .context("the compositor does not say where outputs are")?;

        bind_outputs(&globals, &handle, &xdg_outputs, &mut state);
        let what = "say which outputs there are";
        sync(connection, &mut queue, &mut state, cancel, what)?;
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
            cancel: cancel.clone(),
        };
        screen.open_session(0);
        await_answer(
            &mut screen.queue,
            &mut screen.state,
            cancel,
            "offer the screen",
            |state| state.offer.complete || state.stopped,
        )?;
        ensure!(!screen.state.stopped, "the compositor refused the capture");
        screen.whole = screen.state.offer.size;
        let size = turn.upright(screen.whole);
        screen.crop = if target.mode == TargetMode::Display {
            Crop::whole(size)?
        } else {
            Crop::new(target.frame, logical, size, target.scale)?
        };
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

    fn open_gpu(&self, globals: &Globals) -> Result<(Arc<Gpu>, ZwpLinuxDmabufV1)> {
        let offer = &self.state.offer;
        let device = offer
            .device
            .context("the compositor offers no GPU memory")?;
        let importer = globals
            .bind(&self.queue.handle(), 3)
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
            .filter_map(|buffer| match &buffer.store.memory {
                Memory::Gpu(picture) => Some(Arc::clone(picture)),
                Memory::Mapped(_) => None,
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
            let handle = self.queue.handle();
            let buffer = Buffer::shared(&self.shm, &self.shape(), format, &handle)?;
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
            let answered = await_answer(
                &mut self.queue,
                &mut self.state,
                &self.cancel,
                "take the GPU's memory",
                |state| state.imported.is_some(),
            );
            params.destroy();
            if answered.is_err() {
                // Its answer to this would pass for one to the next.
                self.gpu = None;
            }
            answered?;
            let buffer = self
                .state
                .imported
                .take()
                .flatten()
                .context("the compositor refused the GPU's memory")?;
            let store = Store::new(Memory::Gpu(Arc::new(picture)), &self.shape())?;
            self.buffers.push(Buffer { store, buffer });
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

    /// Captures until told to stop, giving each new picture to `show`, at most
    /// `fps` a second.
    pub fn run(mut self, fps: u32, control: &Control, mut show: impl FnMut(Picture)) -> Result<()> {
        let interval = 1_000_000_000 / u64::from(fps.max(1));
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
                    let taken_ns = monotonic_ns();
                    let presented_ns = plausible(self.state.capture.presented_ns);
                    let at_ns = presented_ns.max(self.state.capture.asked_ns);
                    if let Some(index) = self.state.capture.buffer.take()
                        && changed
                    {
                        let store = &self.buffers[index].store;
                        let frame = store.picture(&self.shape(), &control.wake)?;
                        show(Picture {
                            frame,
                            at_ns,
                            taken_ns,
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
                let free = self
                    .buffers
                    .iter()
                    .position(|buffer| buffer.store.is_free());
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
            wait(
                &mut self.queue,
                &mut self.state,
                Some(&control.wake),
                timeout,
            )?;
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
            asked_ns: monotonic_ns(),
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

    fn shape(&self) -> Shape {
        Shape {
            whole: self.whole,
            area: self.buffer_area(),
            turn: self.turn,
            size: self.size(),
            pixels: self.pixels,
        }
    }
}

/// Writes the upright picture of `size` pixels at `from` to `to`.
///
/// # Safety
/// `from` must point at the picture as `turn` lays it out, `stride` bytes a
/// row, and `to` at room for it with `to_stride` bytes a row.
unsafe fn turn_pixels(
    (from, stride): (*const u8, usize),
    turn: Turn,
    (to, to_stride): (*mut u8, usize),
    size: (u32, u32),
) {
    /// Small enough that a tile's rows and columns stay in the cache.
    const TILE: usize = 32;
    let place = |x, y| {
        let (x, y) = turn.locate(x, y, size);
        y as isize * stride as isize + x as isize * 4
    };
    // Every turn moves a fixed distance per pixel and per row.
    let start = place(0, 0);
    let (across, down) = (place(1, 0) - start, place(0, 1) - start);
    let (width, height) = (size.0 as usize, size.1 as usize);
    // SAFETY: `locate` stays inside the picture, and `to` has room for it.
    unsafe {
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

/// Dispatches events, waiting for some at most `timeout_ns`.
fn wait(
    queue: &mut EventQueue<State>,
    state: &mut State,
    wake: Option<&Wake>,
    timeout_ns: Option<u64>,
) -> Result<()> {
    if queue.dispatch_pending(state)? > 0 {
        return Ok(());
    }
    let blocked = match queue.flush() {
        Err(err) if is_busy(&err) => true,
        flushed => {
            flushed.context("lost the compositor")?;
            false
        }
    };
    let Some(read) = queue.prepare_read() else {
        return Ok(());
    };
    let mut fds = [
        libc::pollfd {
            fd: queue.as_fd().as_raw_fd(),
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
        queue.dispatch_pending(state)?;
    }
    Ok(())
}

/// Waits until `answered`, for a while and only as long as `cancel` allows.
fn await_answer(
    queue: &mut EventQueue<State>,
    state: &mut State,
    cancel: &CancellationToken,
    what: &str,
    answered: impl Fn(&State) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    while !answered(state) {
        super::ensure_wanted(cancel)?;
        ensure!(
            Instant::now() < deadline,
            "the compositor did not {what} in time"
        );
        wait(queue, state, None, Some(CANCEL_EVERY_NS))?;
    }
    Ok(())
}

/// Waits until the compositor has handled everything asked of it so far.
fn sync(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    cancel: &CancellationToken,
    what: &str,
) -> Result<()> {
    state.synced = false;
    connection.display().sync(&queue.handle(), ());
    await_answer(queue, state, cancel, what, |state| state.synced)
}

/// What the compositor offers. `wayland_client` can list it too, but only
/// while blocking.
struct Globals {
    registry: wl_registry::WlRegistry,
    list: Vec<Global>,
}

struct Global {
    name: u32,
    interface: String,
    version: u32,
}

impl Globals {
    fn list(
        connection: &Connection,
        queue: &mut EventQueue<State>,
        state: &mut State,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let registry = connection.display().get_registry(&queue.handle(), ());
        sync(connection, queue, state, cancel, "list its interfaces")?;
        Ok(Self {
            registry,
            list: std::mem::take(&mut state.globals),
        })
    }

    /// Binds the interface of `I` at up to version `most`.
    fn bind<I>(&self, handle: &QueueHandle<State>, most: u32) -> Result<I>
    where
        I: Proxy + 'static,
        State: Dispatch<I, ()>,
    {
        let wanted = I::interface().name;
        let global = self
            .list
            .iter()
            .find(|global| global.interface == wanted)
            .with_context(|| format!("there is no {wanted}"))?;
        let version = global.version.min(most);
        Ok(self.registry.bind(global.name, version, handle, ()))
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

/// How a picture lies in what the compositor filled, and what becomes of it.
#[derive(Clone, Copy, Debug)]
struct Shape {
    /// The output, as it lies in the buffer.
    whole: (u32, u32),
    /// The recorded part of that.
    area: Crop,
    turn: Turn,
    /// The recorded part once upright.
    size: (u32, u32),
    pixels: ff::AVPixelFormat,
}

/// An allocation FFmpeg can read pictures from, [`PADDING`] included.
#[derive(Clone)]
enum Memory {
    Mapped(Arc<MmapRaw>),
    /// Holds the recorded part, once copied.
    Gpu(Arc<GpuPicture>),
}

impl Memory {
    fn span(&self) -> (*mut u8, usize) {
        match self {
            Self::Mapped(memory) => (memory.as_mut_ptr(), memory.len()),
            Self::Gpu(picture) => picture.span(),
        }
    }
}

/// Where pictures go, one at a time: not captured into again until FFmpeg has
/// let go of the last one. That bounds the memory a slow encoder can hold.
struct Store {
    /// What the compositor fills.
    memory: Memory,
    /// Where a turned output is put upright.
    upright: Option<Arc<MmapRaw>>,
    lent: Arc<AtomicBool>,
}

/// Keeps a store's memory alive and marks it free once FFmpeg lets go.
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

impl Store {
    fn new(memory: Memory, shape: &Shape) -> Result<Self> {
        let upright = if shape.turn.is_none() {
            None
        } else {
            let length = shape.upright_stride() * shape.size.1 as usize + PADDING;
            let memory = MmapOptions::new()
                .len(length)
                .map_anon()
                .context("could not allocate a picture")?;
            Some(Arc::new(MmapRaw::from(memory)))
        };
        Ok(Self {
            memory,
            upright,
            lent: Arc::new(AtomicBool::new(false)),
        })
    }

    fn is_free(&self) -> bool {
        !self.lent.load(Ordering::Acquire)
    }

    /// What the compositor left in the memory, upright and cropped.
    fn picture(&self, shape: &Shape, wake: &Arc<Wake>) -> Result<Frame> {
        let (offset, stride) = match &self.memory {
            Memory::Mapped(_) => {
                let stride = shape.whole.0 as usize * 4;
                let Crop { x, y, .. } = shape.area;
                (y as usize * stride + x as usize * 4, stride)
            }
            Memory::Gpu(picture) => {
                picture.copy()?;
                (0, picture.stride)
            }
        };
        let Some(upright) = &self.upright else {
            return self.lend(&self.memory, (offset, stride), shape, wake);
        };
        let to = (upright.as_mut_ptr(), shape.upright_stride());
        // SAFETY: the compositor is done with the area, and the store is free,
        // so nobody reads the upright copy, which has room for the picture.
        unsafe {
            let from = self.memory.span().0.add(offset).cast_const();
            turn_pixels((from, stride), shape.turn, to, shape.size);
        }
        self.lend(&Memory::Mapped(Arc::clone(upright)), (0, to.1), shape, wake)
    }

    /// A frame over `memory` that holds on to this store. Nothing is copied.
    fn lend(
        &self,
        memory: &Memory,
        (offset, stride): (usize, usize),
        shape: &Shape,
        wake: &Arc<Wake>,
    ) -> Result<Frame> {
        let (width, height) = shape.size;
        let (start, length) = memory.span();
        let end = offset + stride * (height as usize - 1) + width as usize * 4;
        ensure!(end + PADDING <= length, "a picture outgrows its memory");
        let frame = Frame::new()?;
        self.lent.store(true, Ordering::Release);
        let lease = Box::into_raw(Box::new(Lease {
            _memory: memory.clone(),
            lent: Arc::clone(&self.lent),
            wake: Arc::clone(wake),
        }));
        // SAFETY: the reference covers the whole allocation, which the lease
        // keeps alive until `end_lease`, and the picture lies inside it.
        unsafe {
            let raw = frame.as_ptr();
            (*raw).buf[0] = ff::av_buffer_create(
                start,
                length,
                Some(end_lease),
                lease.cast(),
                ff::AV_BUFFER_FLAG_READONLY,
            );
            if (*raw).buf[0].is_null() {
                drop(Box::from_raw(lease));
                bail!("out of memory for a picture");
            }
            (*raw).width = width as i32;
            (*raw).height = height as i32;
            (*raw).format = shape.pixels as i32;
            // CUDA addresses are not ours to do arithmetic on as pointers.
            (*raw).data[0] = start.wrapping_add(offset);
            (*raw).linesize[0] = stride as i32;
        }
        if let Memory::Gpu(picture) = memory
            && let Some(cuda) = picture.cuda()
        {
            cuda.describe(&frame)?;
        }
        Ok(frame)
    }
}

impl Shape {
    fn upright_stride(&self) -> usize {
        (self.size.0 as usize * 4).next_multiple_of(ROW_ALIGNMENT)
    }
}

struct Buffer {
    store: Store,
    buffer: wl_buffer::WlBuffer,
}

impl Buffer {
    fn shared(
        shm: &wl_shm::WlShm,
        shape: &Shape,
        format: wl_shm::Format,
        handle: &QueueHandle<State>,
    ) -> Result<Self> {
        let (width, height) = shape.whole;
        let stride = width as usize * 4;
        let size = stride * height as usize + PADDING;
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
        let store = Store::new(Memory::Mapped(Arc::new(memory)), shape)?;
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
        Ok(Self { store, buffer })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

#[derive(Default)]
struct State {
    globals: Vec<Global>,
    outputs: Vec<OutputInfo>,
    /// Events of sessions other than this one are leftovers.
    generation: u64,
    offer: Offer,
    stopped: bool,
    capture: Capture,
    /// The compositor's answer to the last GPU buffer; empty if it refused.
    imported: Option<Option<wl_buffer::WlBuffer>>,
    /// Everything asked for before the last [`sync`] is answered.
    synced: bool,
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
    asked_ns: u64,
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
    globals: &Globals,
    handle: &QueueHandle<State>,
    xdg_outputs: &ZxdgOutputManagerV1,
    state: &mut State,
) {
    let outputs = globals
        .list
        .iter()
        .filter(|global| global.interface == "wl_output");
    for global in outputs {
        let index = state.outputs.len();
        let output: wl_output::WlOutput =
            globals
                .registry
                .bind(global.name, global.version.min(4), handle, index);
        xdg_outputs.get_xdg_output(&output, handle, index);
        state.outputs.push(OutputInfo {
            output,
            name: None,
            transform: wl_output::Transform::Normal,
            logical: Rect::default(),
        });
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push(Global {
                name,
                interface,
                version,
            });
        }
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

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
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
        let crop = Crop::new(rect(1930.0, 110.0, 100.5, 50.0), logical, (3440, 1440), 2.0).unwrap();
        assert_eq!(
            (crop.x, crop.y, crop.width, crop.height),
            (20, 20, 200, 100)
        );
        let odd = Crop::new(rect(1920.0, 100.0, 50.5, 33.5), logical, (3440, 1440), 2.0).unwrap();
        assert_eq!((odd.width, odd.height), (100, 66));
    }

    #[test]
    fn a_region_is_cut_to_its_output() {
        let logical = rect(0.0, 0.0, 1000.0, 500.0);
        let crop = Crop::new(rect(-50.0, 400.0, 200.0, 200.0), logical, (1500, 750), 1.5).unwrap();
        assert_eq!(
            (crop.x, crop.y, crop.width, crop.height),
            (0, 600, 224, 150)
        );
        assert!(Crop::new(rect(2000.0, 0.0, 100.0, 100.0), logical, (1500, 750), 1.5).is_err());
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
            let mut upright = [9u32; 6];
            let from = (buffer.as_ptr().cast(), width * 4);
            // SAFETY: `buffer` holds the picture as `turn` lays it out, and
            // `upright` has room for it.
            unsafe { turn_pixels(from, turn, (upright.as_mut_ptr().cast(), 12), (3, 2)) };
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

    #[test]
    fn a_fractional_scale_loses_no_pixels() {
        // 2560 pixels at 1.5 are 1706.67 units, which outputs report rounded.
        for reported in [1706.0, 1707.0] {
            let logical = rect(100.0, 0.0, reported, 960.0);
            let size = (2560, 1440);
            let crop = |x, width| {
                let crop = Crop::new(rect(100.0 + x, 0.0, width, 960.0), logical, size, 1.5);
                let crop = crop.unwrap();
                (crop.x, crop.width)
            };
            assert_eq!(crop(0.0, 2560.0 / 1.5), (0, 2560));
            // The far edge of a region is as exact as the near one.
            assert_eq!(crop(1600.0, 100.0), (2400, 150));
        }
        let whole = Crop::whole((2560, 1441)).unwrap();
        assert_eq!((whole.width, whole.height), (2560, 1440));
        // A scale from before the output changed says nothing about it now.
        let logical = rect(0.0, 0.0, 1280.0, 720.0);
        let crop = Crop::new(logical, logical, (2560, 1440), 1.5).unwrap();
        assert_eq!((crop.width, crop.height), (2560, 1440));
    }

    /// A store as shared memory has it, for the bottom right of a small output.
    fn corner_store(turn: Turn) -> (Store, Shape) {
        let whole = (70, 50);
        let size = (32, 20);
        let (width, height) = turn.upright(size);
        let shape = Shape {
            whole,
            area: Crop {
                x: whole.0 - width,
                y: whole.1 - height,
                width,
                height,
            },
            turn,
            size,
            pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        };
        let length = whole.0 as usize * 4 * whole.1 as usize + PADDING;
        let memory = MmapOptions::new().len(length).map_anon().unwrap();
        let memory = Memory::Mapped(Arc::new(MmapRaw::from(memory)));
        (Store::new(memory, &shape).unwrap(), shape)
    }

    fn turns() -> impl Iterator<Item = Turn> {
        (0..8).map(|value| Turn {
            quarters: value & 3,
            flipped: value & 4 != 0,
        })
    }

    #[test]
    fn ffmpeg_owns_every_byte_it_may_read() {
        let wake = Arc::new(Wake::new().unwrap());
        for turn in turns() {
            let (store, shape) = corner_store(turn);
            let frame = store.picture(&shape, &wake).unwrap();
            // SAFETY: the frame is valid.
            unsafe {
                let raw = frame.as_ptr();
                let buffer = ff::av_frame_get_plane_buffer(raw, 0);
                assert!(!buffer.is_null(), "{turn:?}: the picture has no owner");
                let owned = (*buffer).data as usize..(*buffer).data as usize + (*buffer).size;
                let first = (*raw).data[0] as usize;
                let rows = (*raw).linesize[0] as usize * (frame.height() as usize - 1);
                let end = first + rows + frame.width() as usize * 4;
                assert!(
                    owned.contains(&first) && end + PADDING <= owned.end,
                    "{turn:?}"
                );
            }
        }
    }

    #[test]
    fn a_picture_the_encoder_holds_is_not_captured_over() {
        let wake = Arc::new(Wake::new().unwrap());
        for turn in turns() {
            let (store, shape) = corner_store(turn);
            let picture = store.picture(&shape, &wake).unwrap();
            let held = picture.share().unwrap();
            drop(picture);
            assert!(!store.is_free(), "{turn:?}");
            drop(held);
            assert!(store.is_free(), "{turn:?}");
        }
    }

    #[test]
    fn a_silent_compositor_does_not_hold_up_a_cancelled_start() {
        let connect = |cancel: &CancellationToken| {
            let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let connection = Connection::from_socket(ours).unwrap();
            let before = Instant::now();
            let refused = Screen::connect_on(&connection, &Target::default(), true, cancel);
            (refused.err().unwrap().to_string(), before.elapsed())
        };
        let cancel = CancellationToken::new();
        std::thread::spawn({
            let cancel = cancel.clone();
            move || {
                std::thread::sleep(Duration::from_millis(100));
                cancel.cancel();
            }
        });
        let (why, took) = connect(&cancel);
        assert!(why.contains("cancelled"), "{why}");
        assert!(took < Duration::from_secs(2), "{took:?}");

        let (why, took) = connect(&CancellationToken::new());
        assert!(why.contains("list its interfaces in time"), "{why}");
        assert!(took >= ANSWER_TIMEOUT, "{took:?}");
    }
}
