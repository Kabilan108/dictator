//! Puts pictures and sound on capture time and into the movie.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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
/// How long pictures stay out of the file, so that a stop or pause handled this
/// late still takes them back. Sound waits longer to be placed.
const TAKE_BACK_NS: u64 = 200_000_000;
/// So many missed refreshes are worth telling: a second of a common screen.
const MANY_DROPPED: u64 = 60;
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

/// The recording's clock, which callers pause and resume while the engine is
/// busy. It keeps every pause for the engine to handle, however late that is.
#[derive(Clone, Default)]
pub(super) struct SharedClock(Arc<Mutex<Timeline>>);

#[derive(Default)]
struct Timeline {
    clock: Option<CaptureClock>,
    /// The capture time of each pause so far.
    pauses_ns: Vec<u64>,
}

impl SharedClock {
    fn lock(&self) -> MutexGuard<'_, Timeline> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` before the first picture.
    pub fn get(&self) -> Option<CaptureClock> {
        self.lock().clock.clone()
    }

    fn start(&self, start_ns: u64) {
        self.lock().clock = Some(CaptureClock::new(start_ns));
    }

    /// Returns the clock, and whether this changed it.
    pub fn pause(&self, at_ns: u64) -> Result<(CaptureClock, bool)> {
        let mut timeline = self.lock();
        let clock = timeline.clock.as_mut().context(NOT_STARTED)?;
        let changes = !clock.is_paused();
        clock.pause(at_ns);
        let clock = clock.clone();
        if changes {
            // Capture time stands still from here on.
            timeline.pauses_ns.push(clock.elapsed_ns(u64::MAX));
        }
        Ok((clock, changes))
    }

    /// The same for the end of a pause.
    pub fn resume(&self, at_ns: u64) -> Result<(CaptureClock, bool)> {
        let mut timeline = self.lock();
        let clock = timeline.clock.as_mut().context(NOT_STARTED)?;
        let changes = clock.is_paused();
        clock.resume(at_ns);
        Ok((clock.clone(), changes))
    }

    /// The clock, and the pauses after the first `known`.
    fn since(&self, known: usize) -> (Option<CaptureClock>, Vec<u64>) {
        let timeline = self.lock();
        (timeline.clock.clone(), timeline.pauses_ns[known..].to_vec())
    }
}

const NOT_STARTED: &str = "the recording has not started";

struct Track {
    source: Source,
    aligned: Aligned,
    begun: bool,
    lost: bool,
    /// When the newest chunk arrived.
    heard_ns: u64,
}

struct Shown {
    frame: Frame,
    /// When it was on screen.
    own_ns: u64,
    /// When it was last put in the movie.
    at_ns: u64,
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
    /// How many pauses were handled.
    pauses: usize,
    /// Whether what came before the last one still has to be put in the file,
    /// and since when that can be.
    pausing: Option<Option<u64>>,
    /// When the picture was gone; the movie then ends there.
    gone_ns: Option<u64>,
    /// The last picture, kept to repeat.
    shown: Option<Shown>,
    /// The user was told that pictures are missing.
    told_dropped: bool,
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

pub(super) enum End {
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
            pauses: 0,
            pausing: None,
            gone_ns: None,
            shown: None,
            told_dropped: false,
            heard: 0,
            ended_early: None,
        }
    }

    /// Runs until told to stop. `None` after a cancel.
    pub fn run(mut self) -> Result<Option<Recording>> {
        let (end, failure) = match self.record() {
            Ok(end) => {
                self.control.stop();
                (end, None)
            }
            Err(err) => {
                self.fail(format!("{err:#}"));
                self.close();
                // What was written stays until the caller decides.
                (self.wait_for_end(), Some(err))
            }
        };
        let End::Stop { at_ns } = end else {
            self.delete();
            return Ok(None);
        };
        if failure.is_none() {
            self.await_last_sound(at_ns);
            self.close();
        }
        self.end(at_ns, failure).map(Some)
    }

    /// Ends the files at `at_ns`, whatever they already have.
    pub(super) fn end(
        mut self,
        at_ns: u64,
        mut failure: Option<anyhow::Error>,
    ) -> Result<Recording> {
        if failure.is_none() {
            failure = self.take_the_rest(at_ns).err();
        }
        let clock = self.handle_pauses();
        // What is stamped with the end itself is not in the recording.
        let end_ns = clock.as_ref().map_or(0, |clock| clock.elapsed_ns(at_ns));
        self.movie.take_back(end_ns);
        self.tell_dropped();
        let (Some(clock), true) = (clock, self.movie.has_any_before(end_ns)) else {
            let why = self.ended_early.take();
            self.delete();
            let why = why.unwrap_or_else(|| "there was no picture to keep".to_owned());
            bail!("nothing was recorded: {why}");
        };
        let is_past = self.movie.is_past(end_ns) || self.heard > ns_to_samples(end_ns);
        if failure.is_none() {
            failure = self.write_up_to(&clock, end_ns).err();
        }
        if failure.is_none() && !is_past {
            match self.movie.finish(end_ns) {
                Ok(()) => return self.report(clock, end_ns),
                Err(err) => failure = Some(err),
            }
        }
        self.cut(clock, end_ns, failure)
    }

    /// Gives the movie everything there is from before `end_ns`.
    fn write_up_to(&mut self, clock: &CaptureClock, end_ns: u64) -> Result<()> {
        for track in &mut self.tracks {
            track.aligned.settle_all(clock);
            track.aligned.pad_to(ns_to_samples(end_ns));
        }
        self.write_audio(ns_to_samples(end_ns))?;
        // After a pause the last picture is written as ending there, and none
        // may have come since.
        self.movie.hold_last(end_ns)
    }

    /// Whether something that a source gave is in the movie.
    fn has_sound(&self, end_ns: u64) -> bool {
        let end = ns_to_samples(end_ns).min(self.heard);
        self.tracks
            .iter()
            .any(|track| track.aligned.has_own_before(end))
    }

    /// The narration ends with the movie whatever became of that.
    fn finish_narration(&mut self, end_ns: u64) {
        if let Some(narration) = &mut self.narration
            && let Err(err) = narration.finish_at(end_ns)
        {
            warn!(err = format!("{err:#}"), "the narration is incomplete");
            self.ended_early.get_or_insert(format!("{err:#}"));
        }
    }

    /// Ends a recording whose files already go past `end_ns`, or could not be
    /// written that far.
    fn cut(
        mut self,
        clock: CaptureClock,
        end_ns: u64,
        failure: Option<anyhow::Error>,
    ) -> Result<Recording> {
        if let Some(err) = &failure {
            self.ended_early.get_or_insert(format!("{err:#}"));
        }
        self.finish_narration(end_ns);
        let has_sound = self.has_sound(end_ns);
        let Self { movie, shown, .. } = self;
        let encoder = movie.encoder();
        // The pictures' memory goes after the encoder that used it.
        let (marks, written) = movie.finish_in_fragments(end_ns);
        if let Err(err) = written {
            warn!(
                err = format!("{err:#}"),
                "a part of the movie was not written"
            );
            self.ended_early.get_or_insert(format!("{err:#}"));
        }
        drop(shown);
        let recover::Cut {
            info,
            pictures,
            sounds,
            failure,
        } = recover::cut(&self.movie_path, &marks, end_ns).with_context(|| {
            let why = self.ended_early.as_deref().unwrap_or("it was stopped late");
            format!(
                "nothing playable was saved to {}: {why}",
                self.movie_path.display()
            )
        })?;
        if let Some(err) = failure {
            self.ended_early.get_or_insert(format!("{err:#}"));
        }
        // Of a very short recording there can be no sound.
        let mut tracks = self.layout;
        tracks.retain(|track| sounds.get(track.index).is_some_and(|there| *there));
        for (index, track) in tracks.iter_mut().enumerate() {
            track.index = index;
        }
        info!(
            duration_ms = info.duration_ms,
            pictures,
            why = self.ended_early,
            "recording cut"
        );
        Ok(Recording {
            size_bytes: std::fs::metadata(&self.movie_path)?.len(),
            movie: self.movie_path,
            narration: self.narration_path,
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            encoder,
            has_sound: has_sound && !tracks.is_empty(),
            audio_tracks: tracks,
            pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock,
            ended_early: self.ended_early,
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
        loop {
            if !capturing
                && (self.tracks.iter().all(|track| track.begun || track.lost)
                    || monotonic_ns() - opened_ns > AUDIO_START_TIMEOUT_NS)
            {
                capturing = true;
                self.control.capture();
            }
            let end = self.batch(monotonic_ns, |inputs, is_first| {
                if is_first {
                    inputs.recv_timeout(TICK)
                } else {
                    inputs.try_recv()
                }
            })?;
            if let Some(end) = end {
                return Ok(end);
            }
        }
    }

    /// Takes what `next` gives, up to a limit, and brings the files up to date.
    pub(super) fn batch(
        &mut self,
        mut now: impl FnMut() -> u64,
        mut next: impl FnMut(&Outbox, bool) -> Result<Input, RecvTimeoutError>,
    ) -> Result<Option<End>> {
        // Everything from before this has been queued by now.
        let before_ns = now();
        let mut caught_up = false;
        for turn in 0..MOST_INPUTS {
            match next(&self.inputs, turn == 0) {
                Ok(input) => {
                    if let Some(end) = self.take(input)? {
                        return Ok(Some(end));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    caught_up = true;
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => bail!("the recorder was abandoned"),
            }
        }
        self.advance(before_ns, now(), caught_up)?;
        Ok(None)
    }

    pub(super) fn take(&mut self, input: Input) -> Result<Option<End>> {
        match input {
            Input::Stop { at_ns } => {
                return Ok(Some(End::Stop {
                    at_ns: self.gone_ns.unwrap_or(u64::MAX).min(at_ns),
                }));
            }
            Input::Cancel => return Ok(Some(End::Cancel)),
            Input::Picture(picture) => self.show(picture)?,
            Input::ScreenEnded(result) => {
                let error = match result {
                    Ok(()) => "the screen capture stopped".to_owned(),
                    Err(err) => format!("{err:#}"),
                };
                self.gone_ns = Some(monotonic_ns());
                self.fail(error);
                // Nobody will hear the sound after the last picture.
                self.listeners.clear();
            }
            Input::Heard(source, heard) => self.hear(source, heard),
            Input::Begin => self.begin()?,
        }
        Ok(None)
    }

    /// Brings the files up to `before_ns`. `caught_up` tells that every input
    /// from before then was taken, which was done at `now_ns`.
    pub(super) fn advance(&mut self, before_ns: u64, now_ns: u64, caught_up: bool) -> Result<()> {
        if caught_up {
            self.seen_ns = self.seen_ns.max(before_ns);
        }
        if self.gone_ns.is_some() {
            return Ok(());
        }
        self.tell_dropped();
        // A repeat is stamped with the present, so one made while pictures wait
        // would jump ahead of them.
        if caught_up && self.inputs.stop_ns() == u64::MAX {
            self.repeat(before_ns)?;
        }
        self.tick(before_ns, now_ns)
    }

    fn tell_dropped(&mut self) {
        if !self.told_dropped && self.control.dropped.load(Ordering::Relaxed) >= MANY_DROPPED {
            self.told_dropped = true;
            let _ = self.events.send(Event::Warning(
                "The computer was too busy, so pictures are missing from the recording".into(),
            ));
        }
    }

    /// Handles the pauses since the last time, in order, and returns the clock
    /// with them in it. This comes before anything that puts pictures or sound
    /// on capture time or in the file.
    fn handle_pauses(&mut self) -> Option<CaptureClock> {
        let (clock, pauses_ns) = self.clock.since(self.pauses);
        for end_ns in pauses_ns {
            self.pauses += 1;
            self.pausing = Some(None);
            // What came after the pause but before word of it.
            self.movie.take_back(end_ns);
            self.shown
                .take_if(|shown| shown.at_ns.max(shown.own_ns) >= end_ns);
            for track in &mut self.tracks {
                track.aligned.take_back(ns_to_samples(end_ns));
            }
        }
        clock
    }

    /// Records what was held back, except for what a pause has taken out since.
    fn begin(&mut self) -> Result<()> {
        for picture in self.held.take().into_iter().flatten() {
            self.show(picture)?;
        }
        Ok(())
    }

    fn show(&mut self, picture: Picture) -> Result<()> {
        if self.clock.get().is_none() {
            let start_ns = picture.at_ns;
            info!(start_ns, "recording started");
            self.clock.start(start_ns);
            let _ = self.events.send(Event::Started { start_ns });
        }
        if picture.at_ns >= self.inputs.stop_ns() {
            return Ok(());
        }
        if let Some(held) = &mut self.held {
            held.push(picture);
            return Ok(());
        }
        let Some(at) = self
            .handle_pauses()
            .and_then(|clock| clock.at_ns(picture.at_ns))
        else {
            return Ok(());
        };
        self.movie.show(&picture.frame, at)?;
        self.shown = Some(Shown {
            frame: picture.frame,
            own_ns: at,
            at_ns: at,
        });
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
    fn repeat(&mut self, now_ns: u64) -> Result<()> {
        if let (Some(clock), Some(shown)) = (self.handle_pauses(), &mut self.shown) {
            let due = clock.elapsed_ns(now_ns.saturating_sub(REPEAT_BEHIND_NS));
            if due >= shown.at_ns + REPEAT_EVERY_NS {
                self.movie.repeat(&shown.frame, shown.own_ns, due)?;
                shown.at_ns = due;
            }
        }
        Ok(())
    }

    fn tick(&mut self, before_ns: u64, now_ns: u64) -> Result<()> {
        let Some(clock) = self.handle_pauses() else {
            let from = self.seen_ns.saturating_sub(AUDIO_BEFORE_START_NS);
            for track in &mut self.tracks {
                track.aligned.forget_before(from);
            }
            return Ok(());
        };
        if self.held.is_some() {
            return Ok(());
        }
        let stop_ns = self.inputs.stop_ns();
        let over_ns = before_ns.saturating_sub(TAKE_BACK_NS).min(stop_ns);
        self.movie.release(clock.elapsed_ns(over_ns))?;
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
            let overdue = clock.elapsed_ns(seen.saturating_sub(lag));
            track.aligned.pad_to(ns_to_samples(overdue));
        }
        let ready = self.tracks.iter().map(|track| track.aligned.end()).min();
        if stop_ns < u64::MAX {
            let end = ns_to_samples(clock.elapsed_ns(stop_ns));
            return self.write_audio(ready.unwrap_or(0).min(end));
        }
        self.write_audio(ready.unwrap_or(0))?;
        self.flush_before_pause(&clock, now_ns)
    }

    /// A pause can last, so what came before it does not wait for what comes
    /// after.
    fn flush_before_pause(&mut self, clock: &CaptureClock, now_ns: u64) -> Result<()> {
        let (Some(since), true) = (self.pausing, clock.is_paused()) else {
            return Ok(());
        };
        // From now on, not from when it was asked for or when this batch began:
        // after a stall, pictures from before the pause may still be waiting.
        let since = *self.pausing.insert(since.or(Some(now_ns)));
        if since.is_none_or(|since| self.seen_ns < since + PAUSE_SETTLED_NS)
            || self.movie.pictures == 0
        {
            return Ok(());
        }
        self.pausing = None;
        // Capture time stands still, whatever the time is.
        let end_ns = clock.elapsed_ns(u64::MAX);
        for track in &mut self.tracks {
            track.aligned.pad_to(ns_to_samples(end_ns));
        }
        self.write_audio(ns_to_samples(end_ns))?;
        let last = self.shown.as_ref().map(|shown| &shown.frame);
        self.movie.flush(end_ns, last)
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

    /// Ends a recording whose movie is finished.
    fn report(mut self, clock: CaptureClock, end_ns: u64) -> Result<Recording> {
        self.finish_narration(end_ns);
        let has_sound = self.has_sound(end_ns);
        self.shown = None;
        let encoder = self.movie.encoder();
        let recording = Recording {
            size_bytes: std::fs::metadata(&self.movie_path)
                .with_context(|| format!("read {}", self.movie_path.display()))?
                .len(),
            movie: self.movie_path,
            narration: self.narration_path,
            duration_ms: end_ns / 1_000_000,
            width: self.size.0,
            height: self.size.1,
            encoder,
            has_sound,
            audio_tracks: self.layout,
            pictures: self.movie.pictures,
            dropped: self.control.dropped.load(Ordering::Relaxed),
            clock,
            ended_early: self.ended_early,
        };
        info!(
            duration_ms = recording.duration_ms,
            pictures = recording.pictures,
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
