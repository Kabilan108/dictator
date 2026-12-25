//! Records an output region and audio to a movie, and reads movies back.
//!
//! [`Recorder::start`] returns once the encoder is open. The recording starts
//! with its first picture, which [`Event::Started`] announces. Three kinds of
//! thread do the work: one asks the compositor for pictures (`screen`), one
//! per audio source reads `parec` (`audio`), and one puts both on capture time
//! and encodes them (`engine`).

mod audio;
mod cuda;
mod decode;
mod disk;
mod engine;
mod export;
mod ffi;
mod gpu;
mod movie;
mod narration;
mod recover;
mod screen;
mod video;

#[cfg(test)]
mod tests;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use self::audio::{Listener, Source};
use self::engine::{Engine, Inbox, Input, Parts, SharedClock, abandoned, inbox};
use self::movie::{AudioFormat, Movie};
use self::narration::Narration;
use self::screen::{Control, Screen};
use self::video::VideoFormat;
use super::clock::{CaptureClock, monotonic_ns};
use super::model::Target;

pub use decode::{AudioInfo, MovieInfo, frames_at, frames_every, probe};
pub use export::export;
pub use recover::recover;
pub use video::Encoder;

/// Sets up the GPU drivers for the life of the process. Call it before
/// anything else in the process uses Vulkan: the drivers crash when two
/// threads set them up at once. A driver that fails or is missing is only
/// logged; recordings then go without it. Later calls do nothing.
pub fn prepare() {
    for (driver, prepared) in [("Vulkan", gpu::prepare()), ("CUDA", cuda::prepare())] {
        if let Err(err) = prepared {
            tracing::info!(driver, err = format!("{err:#}"), "recordings go without it");
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// The most pictures a second; a still screen gives fewer.
    pub fps: u32,
    pub microphone: bool,
    pub desktop_audio: bool,
    pub cursor: bool,
    /// Tried in order until one opens.
    pub encoders: Vec<Encoder>,
    /// Record nothing until [`Recorder::begin`]. The clock still starts with
    /// the first picture, so a caller that learns of [`Event::Started`] can
    /// pause from that very moment before any picture is in the movie. Stopping
    /// or dropping a recorder that never began keeps nothing.
    pub hold: bool,
    /// Makes a [`Recorder::start`] in progress give up. It means nothing to a
    /// recording that has started.
    pub cancel: CancellationToken,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            fps: 60,
            microphone: false,
            desktop_audio: false,
            cursor: true,
            encoders: Encoder::ALL.to_vec(),
            hold: false,
            cancel: CancellationToken::new(),
        }
    }
}

/// Files to write; neither may exist yet.
#[derive(Clone, Debug)]
pub struct Outputs {
    pub movie: PathBuf,
    /// The microphone as 16 kHz mono WAV; unused without a microphone.
    pub narration: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The first picture, at this `CLOCK_MONOTONIC` time: capture time zero.
    Started { start_ns: u64 },
    /// Something is missing, but the recording goes on.
    Warning(String),
    /// Nothing more is recorded, but the recorder waits for `stop`, which
    /// returns what there is, or `cancel`. Sent at most once and never because
    /// of a `stop`, though one sent just before it may be read after.
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioRole {
    Mixed,
    Desktop,
    Microphone,
}

/// One audio track of the movie, as meeting commands expect to be told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrack {
    /// Counts audio tracks only.
    pub index: usize,
    pub role: AudioRole,
    pub sources: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Recording {
    pub movie: PathBuf,
    pub narration: Option<PathBuf>,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub encoder: Encoder,
    pub audio_tracks: Vec<AudioTrack>,
    /// Pictures in the movie, repeats of a still screen included.
    pub pictures: u64,
    /// Refreshes missed because the encoder was behind.
    pub dropped: u64,
    /// Converts event times to the movie's.
    pub clock: CaptureClock,
    /// Why the recording ended before `stop`, if it did.
    pub ended_early: Option<String>,
}

/// A recording in progress. Dropping it stops it and keeps the movie, unless
/// it was held and never began.
pub struct Recorder {
    clock: SharedClock,
    control: Arc<Control>,
    inputs: Inbox,
    engine: Option<JoinHandle<Result<Option<Recording>>>>,
}

impl Recorder {
    /// Starts recording `target.frame` of `target.output`, or all of the
    /// output when the mode is `Display` and the frame empty.
    pub fn start(
        target: &Target,
        options: &Options,
        outputs: Outputs,
    ) -> Result<(Self, Receiver<Event>)> {
        let mut screen = Screen::connect(target, options.cursor, &options.cancel)?;
        let size = screen.size();
        let sources: Vec<Source> = [
            (options.desktop_audio, Source::Desktop),
            (options.microphone, Source::Microphone),
        ]
        .into_iter()
        .filter_map(|(wanted, source)| wanted.then_some(source))
        .collect();
        let layout = audio_layout(&sources);

        // Audio takes about as long to open as the encoder, so open both at once.
        let (inputs, engine_inputs) = inbox();
        let listeners = sources
            .iter()
            .map(|&source| {
                let inputs = inputs.clone();
                Listener::start(source, move |heard| {
                    inputs.send(Input::Heard(source, heard));
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let file = create_private(&outputs.movie)
            .with_context(|| format!("create {}", outputs.movie.display()))?;
        let mut created = Created(vec![outputs.movie.clone()]);
        let encoders = Encoder::order(&options.encoders, size);
        let cuda = if encoders.first() == Some(&Encoder::Nvenc) {
            screen.allocate_for_cuda()
        } else {
            None
        };
        if cuda.is_none() {
            screen.allocate_for_cpu()?;
        }
        ensure_wanted(&options.cancel)?;
        let mut movie = Movie::create(
            file,
            VideoFormat {
                width: size.0,
                height: size.1,
                pixels: screen.pixels(),
                fps: options.fps,
            },
            &encoders,
            cuda.as_deref(),
            &layout.iter().map(AudioTrack::format).collect::<Vec<_>>(),
        )?;
        if cuda.is_some() && !movie.is_on_gpu() {
            let expected = screen.pixels();
            screen.allocate_for_cpu()?;
            ensure!(screen.pixels() == expected, "the pixel format changed");
        }
        movie.keep(screen.gpu_pictures());
        ensure_wanted(&options.cancel)?;
        let narration = match outputs.narration.filter(|_| options.microphone) {
            Some(path) => {
                let narration = Narration::create(&path)?;
                created.0.push(path.clone());
                Some((narration, path))
            }
            None => None,
        };

        let (events, receiver) = channel();
        let clock = SharedClock::default();
        let control = Control::new()?;
        let screen = {
            let (inputs, control, fps) = (inputs.clone(), Arc::clone(&control), options.fps);
            std::thread::Builder::new()
                .name("capture-screen".into())
                .spawn(move || {
                    let result = screen.run(fps, &control, |picture| {
                        inputs.send(Input::Picture(picture));
                    });
                    inputs.send(Input::ScreenEnded(result));
                })
                .context("could not start the capture thread")?
        };
        // From here on an early return has to stop the capture thread.
        let engine = Engine::new(Parts {
            movie,
            movie_path: outputs.movie,
            narration,
            size,
            layout,
            sources,
            clock: Arc::clone(&clock),
            control: Arc::clone(&control),
            listeners,
            screen,
            events,
            inputs: engine_inputs,
            hold: options.hold,
        });
        let started = std::thread::Builder::new()
            .name("capture-encode".into())
            .spawn(move || engine.run())
            .context("could not start the encoding thread");
        let engine = match started {
            Ok(engine) => engine,
            Err(err) => {
                control.stop();
                return Err(err);
            }
        };
        created.0.clear();
        Ok((
            Self {
                clock,
                control,
                inputs,
                engine: Some(engine),
            },
            receiver,
        ))
    }

    /// The recording's clock so far, or `None` before the first picture.
    pub fn clock(&self) -> Option<CaptureClock> {
        self.clock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records what [`Options::hold`] kept back, without what pauses have taken
    /// out by now. Later calls do nothing.
    pub fn begin(&self) {
        self.inputs.send(Input::Begin);
    }

    /// Pauses at this `CLOCK_MONOTONIC` time, which should be about now, and
    /// returns the clock with the pause in it. Pausing twice changes nothing.
    ///
    /// Pictures from after `at_ns` are taken back as long as they are not in
    /// the file, which they are about 200 ms after they were shown. When this is
    /// called later than that, what was recorded between `at_ns` and
    /// about 200 ms before the call stays in the movie, squeezed into a moment. Only
    /// [`stop`](Self::stop) takes out more. Sound has about 300 ms.
    pub fn pause(&self, at_ns: u64) -> Result<CaptureClock> {
        let (clock, changed) = self.change(|clock| clock.pause(at_ns))?;
        if changed {
            self.control.pause();
        }
        Ok(clock)
    }

    /// Resumes at this time and returns the clock with the whole pause in it.
    /// Without a pause it changes nothing.
    pub fn resume(&self, at_ns: u64) -> Result<CaptureClock> {
        let (clock, changed) = self.change(|clock| clock.resume(at_ns))?;
        if changed {
            self.control.capture();
        }
        Ok(clock)
    }

    /// Returns the clock, and whether `change` did anything.
    fn change(&self, change: impl FnOnce(&mut CaptureClock)) -> Result<(CaptureClock, bool)> {
        let mut clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
        let clock = clock.as_mut().context("the recording has not started")?;
        let was_paused = clock.is_paused();
        change(clock);
        Ok((clock.clone(), clock.is_paused() != was_paused))
    }

    /// Ends the recording at this `CLOCK_MONOTONIC` time and finishes its files,
    /// which can take a moment. The time may have passed: pictures and sound
    /// from after it are not in the files. When this is called within about
    /// 200 ms of `at_ns` they never were. Later, taking them out costs one copy of
    /// the movie, during which a kill can leave up to about 0.7 s from after
    /// `at_ns` behind. Without room for the copy the movie ends up to about
    /// 0.7 s early instead and is [`unfinished`](MovieInfo::unfinished).
    ///
    /// If they could not be written to the end, say because the disk filled up,
    /// this still returns the movie of what was, with
    /// [`Recording::ended_early`] set. Such a movie may need [`recover`] once
    /// there is room; [`probe`] tells. An error means nothing playable is left.
    pub fn stop(mut self, at_ns: u64) -> Result<Recording> {
        self.end(Input::Stop {
            at_ns: at_ns.min(monotonic_ns()),
        })?
        .context("the recording was cancelled")
    }

    /// Ends the recording and deletes its files.
    pub fn cancel(mut self) -> Result<()> {
        self.end(Input::Cancel).map(drop)
    }

    fn end(&mut self, how: Input) -> Result<Option<Recording>> {
        let engine = self.engine.take().context("the recording has ended")?;
        self.inputs.send(how);
        engine.join().map_err(|_| abandoned())?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.engine.is_some()
            && let Err(err) = self.end(Input::Stop {
                at_ns: monotonic_ns(),
            })
        {
            tracing::warn!(err = %err, "could not finish an abandoned recording");
        }
    }
}

impl AudioTrack {
    fn format(&self) -> AudioFormat<'static> {
        match self.role {
            AudioRole::Mixed => AudioFormat {
                channels: 2,
                title: "Mix",
            },
            AudioRole::Desktop => AudioFormat {
                channels: 2,
                title: "Desktop",
            },
            AudioRole::Microphone => AudioFormat {
                channels: 1,
                title: "Microphone",
            },
        }
    }
}

/// With two sources the first track is their mix, which is the one players
/// choose; the separate tracks keep the voices apart for meeting notes.
fn audio_layout(sources: &[Source]) -> Vec<AudioTrack> {
    let input = |source: &Source| match source {
        Source::Desktop => (AudioRole::Desktop, "default_output"),
        Source::Microphone => (AudioRole::Microphone, "default_input"),
    };
    let mut tracks: Vec<(AudioRole, Vec<String>)> = sources
        .iter()
        .map(input)
        .map(|(role, name)| (role, vec![name.to_owned()]))
        .collect();
    if tracks.len() > 1 {
        let all = tracks.iter().flat_map(|(_, names)| names.clone()).collect();
        tracks.insert(0, (AudioRole::Mixed, all));
    }
    tracks
        .into_iter()
        .enumerate()
        .map(|(index, (role, sources))| AudioTrack {
            index,
            role,
            sources,
        })
        .collect()
}

fn ensure_wanted(cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "the recording was cancelled");
    Ok(())
}

/// A new file only the user can read. An existing one is an error, never
/// overwritten.
fn create_private(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    ensure!(path.is_absolute(), "a recording needs an absolute path");
    Ok(File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

/// Files made for a recording that may yet fail to start.
struct Created(Vec<PathBuf>);

impl Drop for Created {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}
