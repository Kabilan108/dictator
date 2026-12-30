//! The capture process: what is being recorded, who may ask for what, and
//! what happens to the result.
//!
//! - [`machine`]: every phase and command, with no I/O
//! - [`ports`]: what the other capture parts must provide
//! - `engine`: the thread that carries out the machine's decisions
//! - [`guard`]: pausing when the session locks or sleeps
//! - [`input`]: the real input collector as one of the parts
//! - `gate`: when a request arrived, and closing the input at that moment
//! - `lane`: an ordered queue for each part, and the watchdog over them
//! - [`ui`]: the channel to the overlay and picker on the main thread
//! - `socket`, [`client`], [`cli`]: how everyone else talks to it
//! - [`journal`]: what survives a crash
//! - `clipboard`: offering files and text on the Wayland clipboard
//! - [`jobs`]: the publish and meeting commands

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub use self::engine::Limits;
use self::engine::{Engine, Msg, Wiring};
use self::gate::{Door, Ears, Input, Reel};
use self::guard::Guard;
use self::journal::Journals;
use self::lane::{Calls, Lane};
pub use self::lane::{Watchdog, Watched};
use self::machine::Run;
use self::ports::Parts;
use self::socket::{Bound, Hub};
use super::config::Sources;
use super::model::Stroke;
use super::protocol::{Command, default_socket_path};
use crate::ipc::unix_socket::ensure_private_socket_parent;

pub mod cli;
pub mod client;
mod clipboard;
pub mod desktop;
mod engine;
mod gate;
pub mod guard;
pub mod input;
pub mod jobs;
pub mod journal;
mod lane;
pub mod machine;
pub mod naming;
pub mod ports;
mod socket;
pub mod ui;

#[cfg(test)]
mod fakes;
#[cfg(test)]
mod tests;

/// Where the service keeps and finds things.
#[derive(Clone, Debug)]
pub struct Options {
    pub socket: PathBuf,
    pub sources: Sources,
    /// Holds a folder for every recording whose result is not safe yet.
    pub journals: PathBuf,
    pub guard: Guard,
    pub limits: Limits,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            socket: default_socket_path(),
            sources: Sources::default(),
            journals: crate::utils::STATE_DIR.join("capture"),
            guard: Guard::default(),
            limits: Limits::default(),
        }
    }
}

/// How the overlay, the input collector and the main thread reach the
/// service. Cheap to clone; every call returns at once.
#[derive(Clone)]
pub struct ServiceHandle {
    door: Door,
    /// The recording it was made for, so one that ended cannot disturb the
    /// next.
    run: Run,
}

impl ServiceHandle {
    fn for_run(door: Door, run: Run) -> Self {
        Self { door, run }
    }

    /// For the recording that a state with this `run` was about, such as one
    /// that never had an overlay.
    pub fn for_recording(&self, run: Run) -> Self {
        Self::for_run(self.door.clone(), run)
    }

    /// A command for the recording this was made for. It is refused once that
    /// one is over, and a refusal is only logged; the state says what can be
    /// asked for.
    pub fn send(&self, command: Command) {
        let answer = Box::new(|result: Result<(), String>| {
            if let Err(refusal) = result {
                warn!("a capture command was refused: {refusal}");
            }
        });
        self.door.command(Some(self.run), command, answer);
    }

    /// The overlay started or stopped drawing. `active` is whether it has the
    /// pointer and the keyboard, so that they are not recorded as the app's;
    /// `pen` is whether the pen is on, which a held draw key does not change.
    /// Neither comes back through `Overlay::draw`.
    pub fn set_drawing(&self, active: bool, pen: bool) {
        self.door.send(Msg::Drawing(self.run, active, pen));
    }

    /// The pointer went onto the overlay's own controls, or left them. Until it
    /// leaves, its buttons, wheel and drags are not recorded as the app's. The
    /// keyboard is not affected.
    pub fn set_pointer_taken(&self, taken: bool) {
        self.door.send(Msg::PointerTaken(self.run, taken));
    }

    /// Every stroke of the recording so far, sent whenever one is finished,
    /// undone or cleared. Only read if the overlay does not live to answer
    /// `finish`, and saved in case the process does not either.
    pub fn strokes(&self, strokes: Vec<Stroke>) {
        self.door.send(Msg::Strokes(self.run, strokes));
    }

    /// Finishes the movie under way and ends the service.
    pub fn shut_down(&self) {
        self.door.send(Msg::ShutDown);
    }
}

/// A running service. It works on its own threads, so the caller's thread is
/// free for the UI.
pub struct Service {
    handle: ServiceHandle,
    engine: Option<JoinHandle<Result<(), String>>>,
    server: Option<tokio::task::JoinHandle<()>>,
    closing: CancellationToken,
    runtime: Option<tokio::runtime::Runtime>,
    // Dropped in this order: the socket goes before the next service may
    // start.
    _socket: Bound,
    _lock: File,
}

impl Service {
    /// Starts serving. Fails when another service already does. `on_exit`
    /// runs when the service has finished its work, whoever ended it. With an
    /// error something is stuck for good, perhaps the UI itself: the process
    /// should end at once, unsuccessfully, for systemd to start it again.
    pub fn start(
        parts: Parts,
        options: Options,
        on_exit: impl FnOnce(&Result<(), String>) + Send + 'static,
    ) -> Result<Self> {
        if options.socket == default_socket_path() {
            ensure_private_socket_parent(&options.socket)?;
        }
        let lock = only_instance(&options.socket)?;
        let mut socket = Bound::new(&options.socket)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("capture-socket")
            .enable_all()
            .build()
            .context("failed to start the capture runtime")?;

        let (tx, rx) = channel();
        let calls = Calls::default();
        let reel = Reel::default();
        let input = Input {
            gate: Arc::default(),
            ears: Lane::new("capture-input", Ears::default(), &calls),
            limit: options.limits.part,
        };
        let door = Door::new(tx.clone(), input.clone(), reel.clone());
        let hub = Arc::new(Hub::default());
        let engine = Engine::new(
            parts,
            options.sources,
            Journals::new(options.journals),
            Wiring {
                tx,
                door: door.clone(),
                input,
                reel,
                calls,
            },
            Box::new({
                let hub = Arc::clone(&hub);
                move |state| hub.publish(state)
            }),
            options.limits,
        );
        let closing = CancellationToken::new();
        let server = {
            let _runtime = runtime.enter();
            let listener = socket.listen()?;
            runtime.spawn(guard::watch(options.guard, door.clone(), closing.clone()));
            runtime.spawn(socket::serve(listener, hub, door.clone(), closing.clone()))
        };
        let engine = std::thread::Builder::new()
            .name("capture-engine".to_string())
            .spawn(move || {
                // The UI must leave its main loop even if this thread fails.
                let ended = catch_unwind(AssertUnwindSafe(|| engine.run(&rx)));
                let failed = Err("the capture engine failed".to_string());
                on_exit(ended.as_ref().unwrap_or(&failed));
                ended.unwrap_or_else(|panic| resume_unwind(panic))
            })
            .context("failed to start the capture engine")?;
        Ok(Self {
            handle: ServiceHandle::for_run(door, 0),
            engine: Some(engine),
            server: Some(server),
            closing,
            runtime: Some(runtime),
            _socket: socket,
            _lock: lock,
        })
    }

    pub fn handle(&self) -> ServiceHandle {
        self.handle.clone()
    }

    /// Shuts down on SIGTERM and SIGINT, which is how systemd and a terminal
    /// end it.
    pub fn stop_on_signals(&self) -> Result<()> {
        use tokio::signal::unix::{SignalKind, signal};
        let runtime = self
            .runtime
            .as_ref()
            .context("the capture service has ended")?;
        let _runtime = runtime.enter();
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let handle = self.handle();
        runtime.spawn(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            handle.shut_down();
        });
        Ok(())
    }

    /// Runs the UI's main loop on this thread for as long as the service
    /// runs. Whatever ends the loop ends the service too, so nothing goes on
    /// recording without a way to see or stop it.
    pub fn run_beside(self, ui: impl FnOnce() -> Result<()>) -> Result<()> {
        let ran = ui();
        self.handle.shut_down();
        let waited = self.wait();
        ran.and(waited)
    }

    /// Waits for the service to end, which something else must ask for.
    pub fn wait(mut self) -> Result<()> {
        self.join()
    }

    fn join(&mut self) -> Result<()> {
        let ended = self.engine.take().map(JoinHandle::join);
        self.closing.cancel();
        if let Some(runtime) = self.runtime.take() {
            if let Some(server) = self.server.take() {
                let _ = runtime.block_on(server);
            }
            runtime.shutdown_timeout(Duration::from_millis(200));
        }
        match ended {
            Some(Err(_)) => Err(anyhow!("the capture engine failed")),
            Some(Ok(Err(stuck))) => Err(anyhow!(stuck)),
            _ => Ok(()),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if self.engine.is_some() {
            self.handle.shut_down();
            let _ = self.join();
        }
    }
}

/// A process that was just being forked keeps the lock and the socket of a
/// service that has ended until it runs its own program, so a restart may find
/// them taken for a moment.
const HANDOVER_LIMIT: Duration = Duration::from_secs(1);

/// Held for as long as the service runs, so there is one recorder per
/// session however many processes try. The kernel releases it after a crash.
fn only_instance(socket: &Path) -> Result<File> {
    let path = socket.with_extension("lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let deadline = Instant::now() + HANDOVER_LIMIT;
    loop {
        // SAFETY: `file` is an open descriptor for the length of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(error).with_context(|| format!("failed to lock {}", path.display()));
        }
        if Instant::now() >= deadline {
            bail!("another dictator-capture is already running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
