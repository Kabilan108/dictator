//! Puts pictures and sound on capture time and into the movie.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};

use super::audio::{Aligned, Heard, Listener, Source, ns_to_samples};
use super::ffi::Frame;
use super::movie::Movie;
use super::narration::Narration;
use super::screen::{Control, Picture};
use super::{AudioRole, AudioTrack, Event, Recording};
use crate::capture::clock::{CaptureClock, monotonic_ns};

const TICK: Duration = Duration::from_millis(50);
/// Inputs handled before sound is written, however many wait.
const MOST_INPUTS: usize = 64;
/// A still picture is repeated this often, so that the file on disk keeps up
/// with the recording and seeking stays quick.
const REPEAT_EVERY_NS: u64 = 1_000_000_000;
/// Repeats are stamped this far back, behind any picture still on its way.
const REPEAT_BEHIND_NS: u64 = 100_000_000;
/// How long a source may lag before silence takes its place.
const AUDIO_LAG_NS: u64 = 3_000_000_000;
/// How long starting waits for audio, so that the first words are not lost.
const AUDIO_START_TIMEOUT_NS: u64 = 1_500_000_000;
/// How long stopping waits for the sound up to the stop.
const AUDIO_END_TIMEOUT_NS: u64 = 700_000_000;

pub(super) enum Input {
    Picture(Picture),
    ScreenEnded(Result<()>),
    Heard(Source, Heard),
    Stop { at_ns: u64 },
    Cancel,
}

pub(super) type SharedClock = Arc<Mutex<Option<CaptureClock>>>;

struct Track {
    source: Source,
    aligned: Aligned,
    begun: bool,
    lost: bool,
    /// When the newest chunk arrived.
    heard_ns: u64,
}

pub(super) struct Engine {
    pub movie: Movie,
    pub movie_path: PathBuf,
    pub narration: Option<Narration>,
    pub narration_path: Option<PathBuf>,
    pub size: (u32, u32),
    pub layout: Vec<AudioTrack>,
    pub clock: SharedClock,
    pub control: Arc<Control>,
    pub listeners: Vec<Listener>,
    screen: Option<JoinHandle<()>>,
    pub events: Sender<Event>,
    pub inputs: Receiver<Input>,
    tracks: Vec<Track>,
    /// Kept to repeat, and when it was last shown.
    shown: Option<(Frame, u64)>,
    /// How much sound the movie has, in samples of capture time.
    heard: u64,
    ended_early: Option<String>,
}

pub(super) struct Parts {
    pub movie: Movie,
    pub movie_path: PathBuf,
    pub narration: Option<(Narration, PathBuf)>,
    pub size: (u32, u32),
    pub layout: Vec<AudioTrack>,
    pub sources: Vec<Source>,
    pub clock: SharedClock,
    pub control: Arc<Control>,
    pub listeners: Vec<Listener>,
    pub screen: JoinHandle<()>,
    pub events: Sender<Event>,
    pub inputs: Receiver<Input>,
}

enum End {
    Stop { at_ns: u64 },
    Cancel,
}

impl Engine {
    pub fn new(parts: Parts) -> Self {
        let (narration, narration_path) = parts.narration.unzip();
        Self {
            movie: parts.movie,
            movie_path: parts.movie_path,
            narration,
            narration_path,
            size: parts.size,
            layout: parts.layout,
            clock: parts.clock,
            control: parts.control,
            listeners: parts.listeners,
            screen: Some(parts.screen),
            events: parts.events,
            inputs: parts.inputs,
            tracks: parts
                .sources
                .into_iter()
                .map(|source| Track {
                    source,
                    aligned: Aligned::new(source.channels()),
                    begun: false,
                    lost: false,
                    heard_ns: 0,
                })
                .collect(),
            shown: None,
            heard: 0,
            ended_early: None,
        }
    }

    /// Runs until told to stop. `None` after a cancel.
    pub fn run(mut self) -> Result<Option<Recording>> {
        let end = match self.record() {
            Ok(end) => {
                self.control.stop();
                end
            }
            Err(err) => {
                self.fail(format!("{err:#}"));
                self.close();
                // What was written stays until the caller decides.
                match self.wait_for_end() {
                    End::Cancel => End::Cancel,
                    End::Stop { .. } => {
                        return Err(err.context(saved_so_far(&self.movie_path)));
                    }
                }
            }
        };
        match end {
            End::Cancel => {
                self.delete();
                Ok(None)
            }
            End::Stop { at_ns } => {
                self.await_last_sound(at_ns);
                self.close();
                if self.clock().is_none() {
                    let why = self.ended_early.take();
                    self.delete();
                    let why = why.unwrap_or_else(|| "the screen gave no picture".to_owned());
                    bail!("nothing was recorded: {why}");
                }
                let saved = saved_so_far(&self.movie_path);
                self.finish(at_ns).context(saved).map(Some)
            }
        }
    }

    fn delete(mut self) {
        self.close();
        let Self {
            movie,
            narration,
            movie_path,
            narration_path,
            ..
        } = self;
        drop((movie, narration));
        for path in std::iter::once(movie_path).chain(narration_path) {
            if let Err(err) = std::fs::remove_file(&path) {
                warn!(path = %path.display(), err = %err, "could not delete a recording");
            }
        }
    }

    /// Ends every other thread. The capture thread has to be gone before the
    /// movie is, since both use the GPU's pictures.
    fn close(&mut self) {
        self.control.stop();
        self.listeners.clear();
        if let Some(screen) = self.screen.take()
            && screen.join().is_err()
        {
            warn!("the screen capture thread panicked");
        }
    }

    fn fail(&mut self, error: String) {
        warn!(err = error, "the recording ended early");
        let _ = self.events.send(Event::Failed(error.clone()));
        self.ended_early.get_or_insert(error);
    }

    fn wait_for_end(&self) -> End {
        loop {
            match self.inputs.recv() {
                Ok(Input::Stop { at_ns }) => return End::Stop { at_ns },
                Ok(Input::Cancel) => return End::Cancel,
                Ok(_) => {}
                Err(_) => {
                    return End::Stop {
                        at_ns: monotonic_ns(),
                    };
                }
            }
        }
    }

    fn record(&mut self) -> Result<End> {
        let opened_ns = monotonic_ns();
        let mut capturing = false;
        // Set when the picture is gone; the movie then ends there.
        let mut last_ns = None;
        loop {
            if !capturing
                && (self.tracks.iter().all(|track| track.begun || track.lost)
                    || monotonic_ns() - opened_ns > AUDIO_START_TIMEOUT_NS)
            {
                capturing = true;
                self.control.capture();
            }
            let mut caught_up = false;
            for turn in 0..MOST_INPUTS {
                let input = if turn == 0 {
                    self.inputs.recv_timeout(TICK)
                } else {
                    self.inputs.try_recv().map_err(|err| match err {
                        TryRecvError::Empty => RecvTimeoutError::Timeout,
                        TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                    })
                };
                match input {
                    Ok(Input::Stop { at_ns }) => {
                        return Ok(End::Stop {
                            at_ns: last_ns.unwrap_or(at_ns),
                        });
                    }
                    Ok(Input::Cancel) => return Ok(End::Cancel),
                    Ok(Input::Picture(picture)) => self.show(picture)?,
                    Ok(Input::ScreenEnded(result)) => {
                        let error = match result {
                            Ok(()) => "the screen capture stopped".to_owned(),
                            Err(err) => format!("{err:#}"),
                        };
                        last_ns = Some(monotonic_ns());
                        self.fail(error);
                        // Nobody will hear the sound after the last picture.
                        self.listeners.clear();
                    }
                    Ok(Input::Heard(source, heard)) => self.hear(source, heard),
                    Err(RecvTimeoutError::Timeout) => {
                        caught_up = true;
                        break;
                    }
                    Err(RecvTimeoutError::Disconnected) => bail!("the recorder was abandoned"),
                }
            }
            if last_ns.is_none() {
                // A repeat is stamped with the present, so one made while
                // pictures wait would jump ahead of them.
                if caught_up {
                    self.repeat()?;
                }
                self.tick()?;
            }
        }
    }

    fn clock(&self) -> Option<CaptureClock> {
        self.clock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn show(&mut self, picture: Picture) -> Result<()> {
        let clock = {
            let mut clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
            match &*clock {
                Some(clock) => clock.clone(),
                None => {
                    let start_ns = picture.at_ns;
                    info!(start_ns, "recording started");
                    let _ = self.events.send(Event::Started { start_ns });
                    clock.insert(CaptureClock::new(start_ns)).clone()
                }
            }
        };
        // A session's first picture may be stamped with when the screen last
        // changed, before a resume.
        let at = clock.at_ns(picture.at_ns).or_else(|| {
            (picture.first && !clock.is_paused()).then(|| elapsed_ns(&clock, monotonic_ns()))
        });
        let Some(at) = at else {
            return Ok(());
        };
        self.movie.show(&picture.frame, at)?;
        self.shown = Some((picture.frame, at));
        Ok(())
    }

    fn hear(&mut self, source: Source, heard: Heard) {
        let Some(track) = self.tracks.iter_mut().find(|track| track.source == source) else {
            return;
        };
        match heard {
            Heard::Chunk(chunk) => {
                track.begun = true;
                track.heard_ns = chunk.arrived_ns;
                if std::mem::take(&mut track.lost) {
                    let _ = self
                        .events
                        .send(Event::Warning(format!("The {} is back", source.name())));
                }
                track.aligned.push(chunk);
            }
            Heard::Lost(error) => {
                if !std::mem::replace(&mut track.lost, true) {
                    let _ = self.events.send(Event::Warning(format!(
                        "The {} is not being recorded: {error}",
                        source.name()
                    )));
                }
            }
        }
    }

    /// Shows the last picture again if it has been up for long.
    fn repeat(&mut self) -> Result<()> {
        if let (Some(clock), Some((frame, at))) = (self.clock(), &mut self.shown) {
            let due = elapsed_ns(&clock, monotonic_ns().saturating_sub(REPEAT_BEHIND_NS));
            if due >= *at + REPEAT_EVERY_NS {
                self.movie.show(frame, due)?;
                *at = due;
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        let Some(clock) = self.clock() else {
            return Ok(());
        };
        let now = monotonic_ns();
        let overdue = ns_to_samples(elapsed_ns(&clock, now.saturating_sub(AUDIO_LAG_NS)));
        for track in &mut self.tracks {
            track.aligned.settle(now, &clock);
            track.aligned.pad_to(overdue);
        }
        let ready = self.tracks.iter().map(|track| track.aligned.end()).min();
        self.write_audio(ready.unwrap_or(0))
    }

    /// Moves the sound up to sample `end` into the movie.
    fn write_audio(&mut self, end: u64) -> Result<()> {
        if end <= self.heard || self.tracks.is_empty() {
            return Ok(());
        }
        self.heard = end;
        let taken: Vec<(Source, Vec<f32>)> = self
            .tracks
            .iter_mut()
            .map(|track| (track.source, track.aligned.take_to(end)))
            .collect();
        let of = |wanted: Source| {
            taken
                .iter()
                .find(|(source, _)| *source == wanted)
                .map(|(_, samples)| samples.as_slice())
        };
        for (index, track) in self.layout.iter().enumerate() {
            match track.role {
                AudioRole::Mixed => {
                    let desktop = of(Source::Desktop).unwrap_or_default();
                    let microphone = of(Source::Microphone).unwrap_or_default();
                    self.movie.hear(index, &mix(desktop, microphone))?;
                }
                AudioRole::Desktop => {
                    self.movie
                        .hear(index, of(Source::Desktop).unwrap_or_default())?;
                }
                AudioRole::Microphone => {
                    self.movie
                        .hear(index, of(Source::Microphone).unwrap_or_default())?;
                }
            }
        }
        if let (Some(narration), Some(samples)) = (&mut self.narration, of(Source::Microphone)) {
            narration.push(samples)?;
        }
        Ok(())
    }

    fn finish(mut self, at_ns: u64) -> Result<Recording> {
        // Pictures taken before the stop may still be queued.
        while let Ok(input) = self.inputs.try_recv() {
            match input {
                Input::Picture(picture) if picture.at_ns < at_ns => self.show(picture)?,
                Input::Heard(source, heard @ Heard::Chunk(_)) => self.hear(source, heard),
                _ => {}
            }
        }
        let clock = self.clock().context("the recording never started")?;
        let shown = self.shown.as_ref().map_or(0, |(_, at)| *at);
        // A picture can be stamped a refresh ahead of the stop.
        let end_ns = elapsed_ns(&clock, at_ns).max(shown + 1_000_000);
        for track in &mut self.tracks {
            track.aligned.settle_all(&clock);
            track.aligned.pad_to(ns_to_samples(end_ns));
        }
        self.write_audio(ns_to_samples(end_ns))?;
        self.shown = None;

        let pictures = self.movie.pictures;
        let encoder = self.movie.encoder();
        self.movie.finish(end_ns)?;
        if let Some(narration) = self.narration {
            narration.finish()?;
        }
        let size_bytes = std::fs::metadata(&self.movie_path)
            .with_context(|| format!("read {}", self.movie_path.display()))?
            .len();
        let recording = Recording {
            movie: self.movie_path,
            narration: self.narration_path,
            duration_ms: end_ns / 1_000_000,
            size_bytes,
            width: self.size.0,
            height: self.size.1,
            encoder,
            audio_tracks: self.layout,
            pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock,
            ended_early: self.ended_early,
        };
        info!(
            duration_ms = recording.duration_ms,
            pictures,
            dropped = recording.dropped,
            encoder = encoder.name(),
            "recording finished"
        );
        Ok(recording)
    }

    /// Sound arrives a little after it was made; waits for what belongs before
    /// the stop.
    fn await_last_sound(&mut self, at_ns: u64) {
        let deadline = at_ns + AUDIO_END_TIMEOUT_NS;
        while self
            .tracks
            .iter()
            .any(|track| !track.lost && track.begun && track.heard_ns < at_ns + 60_000_000)
        {
            let now = monotonic_ns();
            if now >= deadline || self.listeners.is_empty() {
                return;
            }
            match self
                .inputs
                .recv_timeout(Duration::from_nanos(deadline - now))
            {
                Ok(Input::Heard(source, heard)) => self.hear(source, heard),
                Ok(Input::Picture(picture)) if picture.at_ns < at_ns => {
                    if let Err(err) = self.show(picture) {
                        warn!(err = %err, "could not add the last picture");
                    }
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }
}

fn saved_so_far(movie: &Path) -> String {
    format!(
        "the recording could not be finished; {} holds what was saved",
        movie.display()
    )
}

/// Capture time at `now`, standing still during a pause.
fn elapsed_ns(clock: &CaptureClock, now: u64) -> u64 {
    clock
        .at_ns(now)
        .unwrap_or_else(|| clock.elapsed_ms(now) * 1_000_000)
}

/// Stereo desktop audio with the microphone in the middle.
fn mix(desktop: &[f32], microphone: &[f32]) -> Vec<f32> {
    desktop
        .as_chunks::<2>()
        .0
        .iter()
        .zip(microphone)
        .flat_map(|([left, right], voice)| [left + voice, right + voice])
        .map(|sample| sample.clamp(-1.0, 1.0))
        .collect()
}

pub(super) fn abandoned() -> anyhow::Error {
    anyhow!("the recorder thread panicked")
}
