//! Puts pictures and sound on capture time and into the movie.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};

use super::audio::{Aligned, Heard, Listener, SETTLE_NS, Source, ns_to_samples};
use super::ffi::Frame;
use super::movie::{Movie, SAMPLE_RATE};
use super::narration::Narration;
use super::recover;
use super::screen::{Control, Picture};
use super::{AudioRole, AudioTrack, Event, Recording};
use crate::capture::clock::{CaptureClock, monotonic_ns};

const TICK: Duration = Duration::from_millis(50);
/// Inputs handled before sound is written, however many wait.
const MOST_INPUTS: usize = 64;
/// About a minute of both sources, in samples.
pub(super) const MOST_QUEUED: usize = 60 * 3 * SAMPLE_RATE as usize;
/// A still picture is repeated this often, so that the file on disk keeps up
/// with the recording. A repeat takes a few hundred bytes.
const REPEAT_EVERY_NS: u64 = 250_000_000;
/// Repeats are stamped this far back, behind any picture still on its way.
const REPEAT_BEHIND_NS: u64 = 100_000_000;
/// How long a source may lag before silence takes its place.
const AUDIO_LAG_NS: u64 = 3_000_000_000;
/// The same for a source that is not there.
const LOST_AUDIO_LAG_NS: u64 = SETTLE_NS;
/// When the last sound from before a pause is in place.
const PAUSE_SETTLED_NS: u64 = SETTLE_NS + 100_000_000;
/// The longest a refresh takes.
const REFRESH_NS: u64 = 20_000_000;
/// How long starting waits for audio, so that the first words are not lost.
const AUDIO_START_TIMEOUT_NS: u64 = 1_500_000_000;
/// How long stopping waits for the sound up to the stop.
const AUDIO_END_TIMEOUT_NS: u64 = 700_000_000;
/// How much sound from after the stop it takes to place the last from before.
const AUDIO_BEYOND_END_NS: u64 = 200_000_000;
/// Sound kept while nothing is recorded yet.
const AUDIO_BEFORE_START_NS: u64 = 5_000_000_000;

pub(super) enum Input {
    Picture(Picture),
    ScreenEnded(Result<()>),
    Heard(Source, Heard),
    /// Record what was held back.
    Begin,
    Stop {
        at_ns: u64,
    },
    Cancel,
}

/// Where everything for the engine goes. Pictures are bounded by their
/// buffers; sound is bounded here, because `parec` never waits. Past that it is
/// dropped, which later sound shows as a loss, so commands always get through.
#[derive(Clone)]
pub(super) struct Inbox {
    inputs: Sender<Input>,
    queued: Arc<AtomicUsize>,
    /// Nothing from after this moment is recorded any more. Known before the
    /// stop itself gets through what is queued.
    stop_ns: Arc<AtomicU64>,
}

/// The engine's end of an [`Inbox`].
pub(super) struct Outbox {
    inputs: Receiver<Input>,
    queued: Arc<AtomicUsize>,
    stop_ns: Arc<AtomicU64>,
}

pub(super) fn inbox() -> (Inbox, Outbox) {
    let (sender, inputs) = channel();
    let queued = Arc::new(AtomicUsize::new(0));
    let stop_ns = Arc::new(AtomicU64::new(u64::MAX));
    let inbox = Inbox {
        inputs: sender,
        queued: Arc::clone(&queued),
        stop_ns: Arc::clone(&stop_ns),
    };
    let outbox = Outbox {
        inputs,
        queued,
        stop_ns,
    };
    (inbox, outbox)
}

impl Inbox {
    pub fn send(&self, input: Input) {
        if let Input::Heard(source, Heard::Chunk(chunk)) = &input {
            let size = chunk.samples.len();
            if self.queued.fetch_add(size, Ordering::Relaxed) + size > MOST_QUEUED {
                self.queued.fetch_sub(size, Ordering::Relaxed);
                warn!(
                    source = source.name(),
                    "the recorder is behind; sound was dropped"
                );
                return;
            }
        }
        if let Input::Stop { at_ns } = &input {
            self.stop_ns.fetch_min(*at_ns, Ordering::Relaxed);
        }
        // The engine only goes away once it was told to.
        let _ = self.inputs.send(input);
    }
}

impl Outbox {
    fn stop_ns(&self) -> u64 {
        self.stop_ns.load(Ordering::Relaxed)
    }

    fn count(&self, input: Input) -> Input {
        if let Input::Heard(_, Heard::Chunk(chunk)) = &input {
            self.queued
                .fetch_sub(chunk.samples.len(), Ordering::Relaxed);
        }
        input
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Input, RecvTimeoutError> {
        self.inputs
            .recv_timeout(timeout)
            .map(|input| self.count(input))
    }

    fn try_recv(&self) -> Result<Input, RecvTimeoutError> {
        match self.inputs.try_recv() {
            Ok(input) => Ok(self.count(input)),
            Err(TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
            Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
        }
    }

    /// Waits for as long as it takes. `None` once nobody can send.
    pub fn recv(&self) -> Option<Input> {
        self.inputs.recv().ok().map(|input| self.count(input))
    }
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
    pub inputs: Outbox,
    tracks: Vec<Track>,
    /// Pictures that wait for [`Input::Begin`], if it has not come yet. There
    /// are never more than the screen has buffers.
    held: Option<Vec<Picture>>,
    /// Every input from before this moment has been handled.
    seen_ns: u64,
    /// When a pause was first seen, until everything before it is in the file.
    pausing_ns: Option<u64>,
    was_paused: bool,
    /// Kept to repeat, and when it was last shown.
    shown: Option<(Frame, u64)>,
    /// When the last picture was on screen, and when it was captured.
    newest: Option<(u64, u64)>,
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
    pub inputs: Outbox,
    /// Record nothing before [`Input::Begin`].
    pub hold: bool,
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
            held: parts.hold.then(Vec::new),
            seen_ns: 0,
            pausing_ns: None,
            was_paused: false,
            shown: None,
            newest: None,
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
                    End::Stop { .. } => return self.salvage(err).map(Some),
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
                if let Err(err) = self.take_the_rest(at_ns) {
                    return self.salvage(err).map(Some);
                }
                if self.movie.pictures == 0 {
                    let why = self.ended_early.take();
                    self.delete();
                    let why = why.unwrap_or_else(|| "there was no picture to keep".to_owned());
                    bail!("nothing was recorded: {why}");
                }
                if self.is_past(at_ns) {
                    self.cut(at_ns).map(Some)
                } else {
                    self.finish(at_ns).map(Some)
                }
            }
        }
    }

    /// The movie already has something from after `at_ns`.
    fn is_past(&self, at_ns: u64) -> bool {
        let Some(clock) = self.clock() else {
            return false;
        };
        let end_ns = elapsed_ns(&clock, at_ns);
        // A picture can be stamped a refresh ahead of when it was captured,
        // which makes it no newer.
        self.newest
            .is_some_and(|(shown, taken)| shown >= at_ns && taken > at_ns)
            || self.movie.newest_ns() > end_ns + REFRESH_NS
            || self.heard > ns_to_samples(end_ns)
    }

    /// Ends a recording at a time it has already gone past.
    fn cut(mut self, at_ns: u64) -> Result<Recording> {
        let clock = self.clock().context("the recording never started")?;
        let end_ns = elapsed_ns(&clock, at_ns);
        if end_ns < 1_000_000 {
            self.delete();
            bail!("nothing was recorded: it ended before it began");
        }
        for track in &mut self.tracks {
            track.aligned.settle_all(&clock);
            track.aligned.pad_to(ns_to_samples(end_ns));
        }
        let mut written = self.write_audio(ns_to_samples(end_ns));
        if let Some(narration) = &mut self.narration {
            written = written.and(narration.finish_at(end_ns));
        }
        if let Err(err) = written {
            warn!(err = %err, "some sound was not written");
            self.ended_early.get_or_insert(format!("{err:#}"));
        }
        let Self {
            movie,
            narration,
            shown,
            ..
        } = self;
        let (pictures, encoder) = (movie.pictures, movie.encoder());
        // The pictures' memory goes after the encoder that used it.
        let marks = movie.finish_in_fragments();
        drop((narration, shown));
        let info = recover::cut(&self.movie_path, &marks, end_ns)?;
        info!(duration_ms = info.duration_ms, "recording cut to its stop");
        Ok(Recording {
            size_bytes: std::fs::metadata(&self.movie_path)?.len(),
            movie: self.movie_path,
            narration: self.narration_path,
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            encoder,
            audio_tracks: self.layout,
            pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock,
            ended_early: self.ended_early,
        })
    }

    /// Makes the most of a movie that could not be written to its end. The
    /// writing thread has cut it to its last complete fragment.
    fn salvage(self, err: anyhow::Error) -> Result<Recording> {
        let Self {
            movie,
            narration,
            shown,
            tracks,
            ..
        } = self;
        let (pictures, encoder) = (movie.pictures, movie.encoder());
        // Closes the files before they are read, and the pictures' memory
        // after the encoder that used it.
        drop((movie, narration, shown, tracks));
        let reason = self.ended_early.unwrap_or_else(|| format!("{err:#}"));
        let info = match recover::recover(&self.movie_path) {
            Ok(info) => info,
            Err(unusable) => {
                return Err(err.context(format!(
                    "nothing playable was saved to {}: {unusable:#}",
                    self.movie_path.display()
                )));
            }
        };
        warn!(
            err = reason,
            duration_ms = info.duration_ms,
            "saved what was written"
        );
        Ok(Recording {
            size_bytes: std::fs::metadata(&self.movie_path)?.len(),
            movie: self.movie_path,
            narration: self.narration_path,
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            encoder,
            audio_tracks: self.layout,
            pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock: self
                .clock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .context("the recording never started")?,
            ended_early: Some(reason),
        })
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
                Some(Input::Stop { at_ns }) => return End::Stop { at_ns },
                Some(Input::Cancel) => return End::Cancel,
                Some(_) => {}
                None => {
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
            let before_ns = monotonic_ns();
            for turn in 0..MOST_INPUTS {
                let input = if turn == 0 {
                    self.inputs.recv_timeout(TICK)
                } else {
                    self.inputs.try_recv()
                };
                match input {
                    Ok(Input::Stop { at_ns }) => {
                        return Ok(End::Stop {
                            at_ns: last_ns.unwrap_or(u64::MAX).min(at_ns),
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
                    Ok(Input::Begin) => self.begin()?,
                    Err(RecvTimeoutError::Timeout) => {
                        caught_up = true;
                        self.seen_ns = self.seen_ns.max(before_ns);
                        break;
                    }
                    Err(RecvTimeoutError::Disconnected) => bail!("the recorder was abandoned"),
                }
            }
            if last_ns.is_none() {
                // A repeat is stamped with the present, so one made while
                // pictures wait would jump ahead of them.
                if caught_up && self.inputs.stop_ns() == u64::MAX {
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

    /// Records what was held back, except for what a pause has taken out since.
    fn begin(&mut self) -> Result<()> {
        for picture in self.held.take().into_iter().flatten() {
            self.show(picture)?;
        }
        Ok(())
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
        if picture.at_ns >= self.inputs.stop_ns() {
            return Ok(());
        }
        if let Some(held) = &mut self.held {
            held.push(picture);
            return Ok(());
        }
        let Some(at) = clock.at_ns(picture.at_ns) else {
            return Ok(());
        };
        // After a pause from the very start, the first picture comes a moment
        // into capture time, where a movie would begin with nothing.
        let at = if self.movie.pictures == 0 { 0 } else { at };
        self.movie.show(&picture.frame, at)?;
        self.shown = Some((picture.frame, at));
        self.newest = Some((picture.at_ns, picture.taken_ns));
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
                // Sound is queued in the order it arrives.
                self.seen_ns = self.seen_ns.max(chunk.arrived_ns);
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
            let from = self.seen_ns.saturating_sub(AUDIO_BEFORE_START_NS);
            for track in &mut self.tracks {
                track.aligned.forget_before(from);
            }
            return Ok(());
        };
        if self.held.is_some() {
            return Ok(());
        }
        // Not the present: after a stall, sound that came in time may still be
        // queued, and silence must not take its place.
        let seen = self.seen_ns;
        for track in &mut self.tracks {
            // The start waited for sources that have yet to begin.
            let lag = if track.lost || !track.begun {
                LOST_AUDIO_LAG_NS
            } else {
                AUDIO_LAG_NS
            };
            track.aligned.settle(seen, &clock);
            let overdue = elapsed_ns(&clock, seen.saturating_sub(lag));
            track.aligned.pad_to(ns_to_samples(overdue));
        }
        let ready = self.tracks.iter().map(|track| track.aligned.end()).min();
        let stop_ns = self.inputs.stop_ns();
        if stop_ns < u64::MAX {
            let end = ns_to_samples(elapsed_ns(&clock, stop_ns));
            return self.write_audio(ready.unwrap_or(0).min(end));
        }
        self.write_audio(ready.unwrap_or(0))?;
        self.flush_before_pause(&clock)
    }

    /// A pause can last, so what came before it does not wait for what comes
    /// after.
    fn flush_before_pause(&mut self, clock: &CaptureClock) -> Result<()> {
        let paused = clock.is_paused();
        if paused != std::mem::replace(&mut self.was_paused, paused) {
            self.pausing_ns = paused.then_some(self.seen_ns);
        }
        let settled = |since| self.seen_ns >= since + PAUSE_SETTLED_NS;
        if !self.pausing_ns.is_some_and(settled) || self.shown.is_none() {
            return Ok(());
        }
        self.pausing_ns = None;
        let end_ns = elapsed_ns(clock, self.seen_ns);
        for track in &mut self.tracks {
            track.aligned.pad_to(ns_to_samples(end_ns));
        }
        self.write_audio(ns_to_samples(end_ns))?;
        self.movie.flush(end_ns)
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

    /// Takes in what was queued behind the stop but came before it. Without
    /// [`Input::Begin`] nothing may be kept.
    fn take_the_rest(&mut self, at_ns: u64) -> Result<()> {
        if self.held.is_some() {
            return Ok(());
        }
        while let Ok(input) = self.inputs.try_recv() {
            match input {
                Input::Picture(picture) if picture.at_ns < at_ns => self.show(picture)?,
                Input::Heard(source, heard @ Heard::Chunk(_)) => self.hear(source, heard),
                _ => {}
            }
        }
        Ok(())
    }

    fn finish(mut self, at_ns: u64) -> Result<Recording> {
        match self.complete(at_ns) {
            Ok(recording) => Ok(recording),
            Err(err) => self.salvage(err),
        }
    }

    fn complete(&mut self, at_ns: u64) -> Result<Recording> {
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
        if let Some(narration) = &mut self.narration {
            narration.finish()?;
        }
        let size_bytes = std::fs::metadata(&self.movie_path)
            .with_context(|| format!("read {}", self.movie_path.display()))?
            .len();
        let recording = Recording {
            movie: self.movie_path.clone(),
            narration: self.narration_path.clone(),
            duration_ms: end_ns / 1_000_000,
            size_bytes,
            width: self.size.0,
            height: self.size.1,
            encoder,
            audio_tracks: self.layout.clone(),
            pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock,
            ended_early: self.ended_early.clone(),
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
            .any(|track| !track.lost && track.begun && track.heard_ns < at_ns + AUDIO_BEYOND_END_NS)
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
