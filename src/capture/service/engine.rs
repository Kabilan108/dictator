//! Carries out what the [`Machine`] decides. One thread owns all of it and
//! reads one channel; anything slow runs on a worker thread that answers
//! through the same channel, so a command is never stuck behind a transcript
//! or an upload.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use chrono::Local;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::desktop::COPY_LIMIT;
use super::gate::{Arrival, Door, Input, Reel, Tape, pause_tape};
use super::jobs::{self, Failure};
use super::journal::{Content, Entry, Journals, Reached};
use super::lane::{Calls, Lane, Watchdog};
use super::machine::{
    After, Copied, Effect, Info, JobContext, JobId, JobOutput, Machine, NO_SOUND, Now, OutcomeId,
    Recovered, Run, UNFINISHED, sentences, tracks_in,
};
use super::naming;
use super::ports::{
    Clip, Collected, InputSetup, Movie, Overlay, OverlaySetup, Parts, Picked, Pipeline,
    PipelineInput, PipelineOutput, Recorder, Recording, RecordingSpec, Unrecovered,
};
use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::config::{Sources, Stamp};
use crate::capture::input::{LiveFeed, Readable};
use crate::capture::model::{Event, Session, Stroke};
use crate::capture::protocol::{CaptureResult, Command, JobKind, Phase, Preset, Progress, State};

/// How often a running recording's ink and events are saved.
const CHECKPOINT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(15)
};
/// How often the settings, and a finished recording's file, are checked.
pub(super) const REVIEW: Duration = Duration::from_secs(2);
/// How long a service that ends because a part hangs waits for the others.
const LAST_CALL: Duration = Duration::from_secs(5);
/// A disk this slow is still taken to be working.
const SLOW_DISK_BYTES_PER_SECOND: u64 = 20_000_000;
/// How long the overlay waits to hear about the clipboard.
pub(super) const COPY_PATIENCE: Duration = Duration::from_secs(2);
/// How long a copy may take from when it was asked for, with a zip to make for
/// an old bundle. Whoever asked gives up after 10 seconds, and nothing may reach
/// the clipboard after that.
const WHOLE_COPY: Duration = Duration::from_millis(7500);
/// How long a new recording waits for the last one's overlay to go.
const CLEAR_LIMIT: Duration = Duration::from_secs(3);
const MAX_RECOVERIES: u32 = 2;

/// How long work that nothing can interrupt may take.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// One call to the overlay, the input or the recorder. They have shorter
    /// limits of their own, so this is reached only by one that hangs.
    pub part: Duration,
    /// Finishing a small movie. Larger ones get more.
    pub stop: Duration,
    /// Without any progress on a bundle.
    pub analysis: Duration,
    /// Finishing up in a shutdown.
    pub shut_down: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            // Longer than an overlay may take to open.
            part: Duration::from_secs(20),
            stop: Duration::from_secs(30),
            analysis: Duration::from_secs(10 * 60),
            shut_down: Duration::from_secs(45),
        }
    }
}

pub(super) type Answer = Box<dyn FnOnce(Result<(), String>) + Send>;
pub(super) type Finish = Result<(Movie, PathBuf, u64), NotFinished>;
pub(super) enum NotFinished {
    /// It was paused from its first picture to its last.
    Empty,
    Failed(String),
}

impl From<String> for NotFinished {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

pub(super) enum Msg {
    /// From the overlay of a recording, or for whatever is going on.
    Command(Option<Run>, Command, Arrival, Answer),
    /// Whether the pen is on.
    Drawing(Run, bool),
    Strokes(Run, Vec<Stroke>),
    Picked(Run, Result<Option<Picked>, String>),
    Started(Run, Result<Box<dyn Recording>, String>),
    /// When it ended, and why.
    Died(Run, u64, String),
    Locked(bool, Arrival),
    Asleep(bool, Arrival),
    LockRequested(Arrival),
    /// The input is there, or what is missing.
    Listening(Run, Listening),
    /// The overlay is on screen, or why not.
    Shown(Run, Result<(), String>),
    /// What the collector saw so far.
    Heard(Run, Collected),
    /// Which finished recording it was for, how it went, and who asked.
    Copied(OutcomeId, Result<(), String>, Option<Answer>),
    /// Whether locking is noticed at all, or why not.
    Guarded(Result<(), String>),
    /// One of the things a finished recording is made of.
    Ended(Run, Part),
    Progress(Run, Progress),
    Analysed(Run, Result<PipelineOutput, String>),
    JobFinished(
        JobId,
        Option<Box<Entry>>,
        PathBuf,
        Result<JobOutput, Failure>,
    ),
    Discarded,
    Recovered(Result<Option<Box<Recovery>>, String>),
    RecoveryEnded,
    ShutDown,
}

pub(super) struct Listening {
    warnings: Vec<String>,
    feed: LiveFeed,
    readable: Readable,
    /// Whether there is a collector.
    listens: bool,
}

/// What each part hands over at the stop. `None` when it failed to.
pub(super) enum Part {
    Movie(Finish),
    Ink(Option<Vec<Stroke>>),
    /// `Some(None)` when there was no collector.
    Input(Option<Option<Heard>>),
}

pub(super) struct Heard {
    collected: Collected,
    /// What it goes without by now, which can be more than at the start.
    warnings: Vec<String>,
}

/// A recording that was stopped and whose parts are coming in.
struct Ending {
    run: Run,
    movie: Option<Finish>,
    /// Whether it arrived, once that is known.
    ink: Option<bool>,
    input: Option<bool>,
    warnings: Vec<String>,
}

/// How the engine is connected to everything else.
pub(super) struct Wiring {
    pub tx: Sender<Msg>,
    pub door: Door,
    pub input: Input,
    pub reel: Reel,
    pub calls: Calls,
}

pub(super) struct Recovery {
    recovered: Recovered,
    /// Still needed when the meeting command has yet to run.
    entry: Option<Entry>,
    unpolished: Option<Entry>,
    finished: Finished,
}

/// What a journal for handing over a finished recording is made from.
#[derive(Clone)]
struct Finished {
    spec: RecordingSpec,
    movie: Movie,
}

struct Active {
    recorder: Lane<Tape>,
    /// The overlay was asked to open and has the clock from then on.
    presented: bool,
    /// What a client did with the pen before that.
    pen: Option<bool>,
    /// The overlay is up, and every lock before that was heard of.
    settled: bool,
    listens: bool,
    readable: Readable,
    /// Fires when the recording is over, for an overlay still opening.
    over: CancellationToken,
    strokes: Vec<Stroke>,
    checkpoint: Instant,
    /// A pause needs one checkpoint at most.
    saved_in_pause: bool,
}

pub(super) struct Engine {
    pub parts: Parts,
    pub sources: Sources,
    pub journals: Journals,
    tx: Sender<Msg>,
    door: Door,
    input: Input,
    reel: Reel,
    calls: Calls,
    screen: Lane<Scene>,
    /// The state the overlay has.
    on_screen: Option<State>,
    /// Until when the overlay waits to hear that the text was copied, before
    /// it says that the recording is done.
    awaits_copy: Option<Instant>,
    pub publish: Box<dyn Fn(&State) + Send>,
    limits: Limits,
    machine: Machine,
    last: Option<State>,
    active: Option<Active>,
    ending: Option<Ending>,
    entry: Option<Entry>,
    /// The recording on show, while it is done.
    finished: Option<Finished>,
    /// Its journal, when only the movie is left to finish.
    unpolished: Option<Entry>,
    /// Journals of starts cancelled before their recorder answered.
    cancelled: Vec<(Run, Entry)>,
    /// Cancelled with the picking, starting or analysing under way.
    interrupt: CancellationToken,
    /// Cancelled when the service goes down, for work no command can cancel.
    closing: CancellationToken,
    early_death: Option<(Run, String)>,
    settings_stamp: Stamp,
    /// Why a locked session would go unnoticed.
    unguarded: Option<String>,
    /// Whether it is known if the session is locked, or that it cannot be.
    guard_answered: bool,
    workers: usize,
}

impl Engine {
    pub fn new(
        parts: Parts,
        sources: Sources,
        journals: Journals,
        wiring: Wiring,
        publish: Box<dyn Fn(&State) + Send>,
        limits: Limits,
    ) -> Self {
        parts
            .overlay
            .watched_by(Watchdog::new(wiring.calls.clone(), limits.part));
        let settings_stamp = sources.stamp();
        let loaded = sources.load();
        for problem in &loaded.problems {
            warn!("{problem}");
        }
        Self {
            screen: Lane::new(
                "capture-screen-parts",
                Scene::new(Arc::clone(&parts.overlay)),
                &wiring.calls,
            ),
            parts,
            sources,
            journals,
            tx: wiring.tx,
            door: wiring.door,
            input: wiring.input,
            reel: wiring.reel,
            calls: wiring.calls,
            on_screen: None,
            awaits_copy: None,
            publish,
            limits,
            machine: Machine::new(loaded.settings),
            last: None,
            active: None,
            ending: None,
            entry: None,
            finished: None,
            unpolished: None,
            cancelled: Vec::new(),
            interrupt: CancellationToken::new(),
            closing: CancellationToken::new(),
            early_death: None,
            settings_stamp,
            unguarded: None,
            guard_answered: false,
            workers: 0,
        }
    }

    /// Fails when something got stuck for good. What it was working on is in
    /// the journal, so ending the process and starting again is the way out.
    pub fn run(mut self, rx: &Receiver<Msg>) -> Result<(), String> {
        self.announce();
        self.recover();
        let mut look = Instant::now();
        loop {
            let msg = match rx.recv_timeout(look.saturating_duration_since(Instant::now())) {
                Ok(Msg::ShutDown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
            };
            if let Some(msg) = msg {
                self.handle(msg);
            }
            // Whether or not anything came: a busy channel must not put this
            // off.
            if Instant::now() >= look {
                if let Some(stuck) = self.calls.overdue() {
                    warn!("{stuck}");
                    self.shut_down(rx, true);
                    return Err(stuck);
                }
                self.look_around();
                look = Instant::now() + self.wait();
            } else {
                look = look.min(Instant::now() + self.wait());
            }
            self.announce();
        }
        self.shut_down(rx, false);
        Ok(())
    }

    /// Sends the state when something changed or another second went by.
    fn announce(&mut self) {
        self.look_at_keys();
        let state = self.machine.state(monotonic_ns());
        if is_news(self.last.as_ref(), &state) {
            (self.publish)(&state);
            self.last = Some(state.clone());
        }
        // The overlay shows an ending once and for all, so it hears of this
        // one when it is known whether the text was copied.
        let waits = state.phase == Phase::Done
            && self.awaits_copy.is_some_and(|until| Instant::now() < until);
        if !waits {
            self.awaits_copy = None;
            if is_news(self.on_screen.as_ref(), &state) {
                self.on_screen = Some(state.clone());
                self.on_the_screen("Updating the overlay", move |scene| {
                    scene.state(&state);
                });
            }
        }
    }

    fn look_at_keys(&mut self) {
        let active = self.active.as_ref();
        let readable = active.is_some_and(|active| active.readable.get());
        self.machine.set_keys_readable(readable);
    }

    fn on_the_screen(&self, what: &'static str, task: impl FnOnce(&mut Scene) + Send + 'static) {
        self.screen.call(what, self.limits.part, task);
    }

    /// For what an overlay that opens later learns from its clock.
    fn if_presented(&self, what: &'static str, task: impl FnOnce(&mut Scene) + Send + 'static) {
        if self.active.as_ref().is_some_and(|active| active.presented) {
            self.on_the_screen(what, task);
        }
    }

    /// Until something has to happen without a message.
    fn wait(&self) -> Duration {
        if let Some(until) = self.awaits_copy {
            return until.saturating_duration_since(Instant::now()).min(REVIEW);
        }
        if self.machine.phase() != Phase::Recording {
            return REVIEW;
        }
        let elapsed = self.machine.state(monotonic_ns()).elapsed_ms;
        Duration::from_millis(1000 - elapsed % 1000)
    }

    fn look_around(&mut self) {
        let stamp = self.sources.stamp();
        if stamp != self.settings_stamp {
            self.settings_stamp = stamp;
            self.machine.configure(self.sources.load().settings);
        }
        match self.machine.phase() {
            Phase::Recording | Phase::Paused => self.checkpoint(),
            Phase::Done | Phase::Idle => self.machine.check_movie(|path| path.is_file()),
            _ => {}
        }
    }

    fn checkpoint(&mut self) {
        let (Some(active), Some(entry)) = (&mut self.active, &mut self.entry) else {
            return;
        };
        let paused = self.machine.phase() == Phase::Paused;
        if entry.journal.after != After::Bundle
            || active.checkpoint.elapsed() < CHECKPOINT
            || (paused && active.saved_in_pause)
        {
            return;
        }
        active.checkpoint = Instant::now();
        entry.journal.strokes.clone_from(&active.strokes);
        entry.journal.pauses = self
            .machine
            .clock()
            .map_or_else(Vec::new, |clock| clock.pauses());
        active.saved_in_pause = entry.save_or_warn() && paused;
        let Some(clock) = self.machine.clock().cloned() else {
            return;
        };
        let (run, tx) = (self.machine.run(), self.tx.clone());
        self.input
            .ears
            .call("Saving the input", self.limits.part, move |ears| {
                if let Some(collector) = ears.collector() {
                    let _ = tx.send(Msg::Heard(run, collector.so_far(&clock)));
                }
            });
    }

    fn handle(&mut self, mut msg: Msg) {
        // Kept until the gate is set for what the request led to.
        let held = match &mut msg {
            Msg::Command(_, _, arrival, _)
            | Msg::Locked(_, arrival)
            | Msg::Asleep(_, arrival)
            | Msg::LockRequested(arrival) => (
                arrival.hold.take(),
                arrival.turn.take(),
                arrival.shut.take(),
            ),
            _ => (None, None, None),
        };
        self.answer(msg);
        self.input.set_wanted(self.reads_input());
        drop(held);
    }

    /// Whether the recording runs in a session that is known to be unlocked,
    /// with everything in place.
    fn reads_input(&self) -> bool {
        self.machine.phase() == Phase::Recording
            && self.guard_answered
            && self.active.as_ref().is_some_and(|active| active.settled)
    }

    fn answer(&mut self, msg: Msg) {
        let effects = match msg {
            Msg::Command(run, command, arrival, answer) => {
                if run.is_some_and(|run| run != self.machine.run()) {
                    answer(Err("That recording is over".to_string()));
                    return;
                }
                if matches!(command, Command::Start(_)) {
                    let loaded = self.sources.load();
                    self.machine.configure(loaded.settings);
                }
                self.look_at_keys();
                let asks_for_copy = command == Command::Copy;
                let came_too_early = matches!(command, Command::ShowKeys { .. })
                    && arrival.shut_for != Some(self.machine.run());
                let now = Now {
                    monotonic_ns: arrival.at_ns,
                    local: Local::now(),
                };
                let effects = match self.machine.command(command, now) {
                    // Whether it worked is known only once it is done.
                    Ok(effects) if asks_for_copy => {
                        for effect in effects {
                            if let Effect::Copy { what, of } = effect {
                                self.copy(what, of, now.monotonic_ns, Some(answer));
                                return;
                            }
                        }
                        return;
                    }
                    Ok(_) if came_too_early => {
                        Err("The keyboard was not being read yet. Try again".to_string())
                    }
                    effects => effects,
                };
                let result = effects.and_then(|effects| self.perform(effects));
                // Clients see what a command did before they see its reply.
                self.announce();
                answer(result);
                return;
            }
            Msg::Drawing(run, pen) if run == self.machine.run() => {
                self.machine.set_drawing(pen);
                Vec::new()
            }
            Msg::Strokes(run, strokes) if run == self.machine.run() => {
                if let Some(active) = &mut self.active {
                    active.strokes = strokes;
                    // A stroke can end just after the pause did.
                    active.saved_in_pause = false;
                }
                Vec::new()
            }
            Msg::Drawing(..) | Msg::Strokes(..) => Vec::new(),
            Msg::Picked(run, picked) => {
                self.workers -= 1;
                self.machine.picked(run, picked)
            }
            Msg::Started(run, started) => {
                self.workers -= 1;
                // A start that was cancelled can end after the next one.
                let is_current = self.machine.awaits_start(run);
                let effects = self.started(run, started);
                if let Err(error) = self.perform(effects) {
                    warn!("{error}");
                }
                // Only now may a request go past the engine to the recorder: a
                // pause from before the first picture has to come first.
                if is_current && let Some(active) = &self.active {
                    self.reel.load(run, active.recorder.clone());
                }
                return;
            }
            Msg::Died(run, at_ns, reason) => {
                if self.machine.awaits_start(run) {
                    self.early_death = Some((run, reason));
                    Vec::new()
                } else {
                    self.machine.died(run, reason, at_ns)
                }
            }
            Msg::Locked(locked, arrival) => self.machine.set_locked(locked, arrival.at_ns),
            Msg::Asleep(asleep, arrival) => self.machine.set_asleep(asleep, arrival.at_ns),
            Msg::LockRequested(arrival) => self.machine.hold(arrival.at_ns),
            Msg::Listening(run, listening) if run == self.machine.run() => {
                self.present(run, listening);
                Vec::new()
            }
            Msg::Shown(run, shown) if run == self.machine.run() => self.shown(shown),
            Msg::Heard(run, collected) if run == self.machine.run() && self.active.is_some() => {
                if let (Some(entry), Some(active)) = (&mut self.entry, &mut self.active) {
                    entry.journal.collected = Some(collected);
                    active.saved_in_pause &= entry.save_or_warn();
                }
                Vec::new()
            }
            Msg::Listening(..) | Msg::Shown(..) | Msg::Heard(..) => Vec::new(),
            Msg::Copied(of, copied, answer) => {
                self.workers -= 1;
                if let Err(error) = &copied {
                    warn!("the clipboard was not set: {error}");
                }
                if self.machine.is_on_show(of) {
                    self.awaits_copy = None;
                }
                self.machine.copied(of, copied.clone());
                if let Some(answer) = answer {
                    self.announce();
                    answer(copied);
                }
                Vec::new()
            }
            Msg::Guarded(guarded) => {
                self.unguarded = guarded.err();
                self.guard_answered = true;
                if self.active.as_ref().is_some_and(|active| active.listens) {
                    self.warn_unguarded();
                }
                Vec::new()
            }
            Msg::Ended(run, part) => {
                self.workers -= 1;
                if self.take_in(run, part) {
                    self.conclude()
                } else {
                    Vec::new()
                }
            }
            Msg::Progress(run, progress) => {
                self.machine.progress(run, progress);
                Vec::new()
            }
            Msg::Analysed(run, analysed) => {
                self.workers -= 1;
                self.machine.analysed(run, analysed)
            }
            Msg::JobFinished(id, entry, recording, finished) => {
                self.workers -= 1;
                self.job_finished(id, entry, recording, finished)
            }
            Msg::Discarded | Msg::RecoveryEnded => {
                self.workers -= 1;
                Vec::new()
            }
            Msg::Recovered(Ok(Some(recovery))) => {
                if self.machine.phase() != Phase::Idle {
                    self.recovered_behind(*recovery);
                    return;
                }
                self.entry = recovery.entry;
                self.finished = Some(recovery.finished);
                self.unpolished = recovery.unpolished;
                self.machine.recovered(recovery.recovered)
            }
            Msg::Recovered(Ok(None)) => Vec::new(),
            Msg::Recovered(Err(error)) => {
                warn!("{error}");
                self.machine.recovery_failed(error);
                Vec::new()
            }
            Msg::ShutDown => Vec::new(),
        };
        if let Err(error) = self.perform(effects) {
            warn!("{error}");
        }
    }

    /// A recovered meeting still goes to its command while something else is
    /// on screen.
    fn recovered_behind(&mut self, recovery: Recovery) {
        // What is on screen owns both.
        let own = std::mem::replace(&mut self.entry, recovery.entry);
        let finished = self.finished.replace(recovery.finished);
        let effects = self.machine.recovered(recovery.recovered);
        if let Err(error) = self.perform(effects) {
            warn!("{error}");
        }
        self.entry = own;
        self.finished = finished;
    }

    /// Returns the first failure, for the command that asked.
    fn perform(&mut self, effects: Vec<Effect>) -> Result<(), String> {
        let mut result = Ok(());
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            match self.carry_out(effect) {
                Ok(more) => queue.extend(more),
                Err(error) => result = result.and(Err(error)),
            }
        }
        result
    }

    fn copy(&mut self, what: Copied, of: OutcomeId, asked_ns: u64, answer: Option<Answer>) {
        let passed = Duration::from_nanos(monotonic_ns().saturating_sub(asked_ns));
        let deadline = Instant::now() + (WHOLE_COPY - COPY_LIMIT).saturating_sub(passed);
        let desktop = Arc::clone(&self.parts.desktop);
        let pipeline = Arc::clone(&self.parts.pipeline);
        self.work(
            "capture-copy",
            move || {
                let clip = match what {
                    Copied::Link(text) => Clip {
                        text,
                        ..Clip::default()
                    },
                    Copied::Bundle(folder) => gathered(pipeline, folder, deadline)?,
                    Copied::Movie(movie) => Clip {
                        text: movie.display().to_string(),
                        files: vec![movie],
                    },
                };
                if Instant::now() > deadline {
                    return Err(TOO_SLOW.to_string());
                }
                desktop.copy(clip)
            },
            move |copied| Msg::Copied(of, copied, answer),
        );
    }

    fn carry_out(&mut self, effect: Effect) -> Result<Vec<Effect>, String> {
        let run = self.machine.run();
        match effect {
            Effect::Pick(request) => {
                self.unpolished = None;
                self.interrupt = CancellationToken::new();
                let (picker, cancel) = (Arc::clone(&self.parts.picker), self.interrupt.clone());
                self.work(
                    "capture-pick",
                    move || picker.pick(&request, &cancel),
                    move |picked| Msg::Picked(run, picked),
                );
            }
            Effect::Interrupt => {
                self.interrupt.cancel();
                if self.machine.phase() == Phase::Idle
                    && let Some(mut entry) = self.entry.take()
                {
                    let marked = entry.mark_discarded();
                    self.cancelled.push((run, entry));
                    marked.map_err(not_deleted)?;
                }
            }
            Effect::Record(picked) => return Ok(self.record(run, picked)),
            Effect::ShowRecording { .. } => self.listen(run),
            Effect::Pause { at_ns } => {
                self.input.set_wanted(false);
                if let Some(active) = &self.active {
                    pause_tape(&active.recorder, at_ns, self.limits.part);
                }
                self.if_presented("Pausing the overlay", move |scene| {
                    scene.overlay.pause(at_ns);
                });
            }
            Effect::Resume { at_ns } => {
                if let Some(active) = &self.active {
                    let limit = self.limits.part;
                    active
                        .recorder
                        .call("Resuming the recorder", limit, move |tape| {
                            if let Some(recording) = tape {
                                recording.resume(at_ns);
                            }
                        });
                }
                self.if_presented("Resuming the overlay", move |scene| {
                    scene.overlay.resume(at_ns);
                });
                if let Some(active) = &mut self.active {
                    active.saved_in_pause = false;
                }
            }
            // The overlay reports what it makes of this, and only then does
            // the collector hear of it.
            Effect::Draw(on) => {
                if let Some(active) = &mut self.active
                    && !active.presented
                {
                    active.pen = Some(on);
                }
                self.if_presented("Changing the pen", move |scene| scene.overlay.draw(on));
            }
            // No key has shown since the request arrived, and none does until
            // it is dealt with. Not on the input's lane, which can be busy for
            // longer than that should take.
            Effect::ShowKeys { keys, at_ns } => {
                let switches = self.input.gate.switches(Some(run));
                switches
                    .ok_or("The keyboard is not being read")?
                    .1
                    .show_keys(keys, at_ns)?;
                self.machine.keys_shown(keys);
                // Saved with the next checkpoint: it only says what was shown.
                if let Some(entry) = &mut self.entry {
                    entry.journal.spec.keys = keys;
                }
            }
            Effect::Finish {
                after,
                at_ns,
                clock,
            } => return Ok(self.finish(run, after, at_ns, clock)),
            Effect::Discard => self.discard()?,
            Effect::Analyse => return Ok(self.analyse(run)),
            Effect::SkipBundle => {
                if let Some(entry) = &mut self.entry {
                    entry.journal.after = After::Keep;
                    entry.save().map_err(|error| {
                        format!("The bundle may still be built after a restart: {error:#}")
                    })?;
                }
            }
            Effect::Settle => self.settle(),
            Effect::Job { id, kind, context } => self.job(id, kind, context),
            Effect::Copy { what, of } => {
                let ending = self.on_screen.as_ref().map(|state| state.phase) != Some(Phase::Done);
                if self.machine.is_on_show(of) && ending {
                    self.awaits_copy = Some(Instant::now() + COPY_PATIENCE);
                }
                self.copy(what, of, monotonic_ns(), None);
            }
            Effect::Rename { from, title } => {
                let renamed = naming::rename_unique(&from, &title)
                    .map_err(|error| format!("The recording could not be renamed: {error}"))?;
                if let Some(finished) = &mut self.finished {
                    finished.spec.movie.clone_from(&renamed);
                }
                if let Some(entry) = self.entry.as_mut().or(self.unpolished.as_mut()) {
                    entry.journal.moved_to(renamed.clone());
                    entry.save_or_warn();
                }
                self.machine.renamed(renamed);
            }
            Effect::Open(path) => {
                if !path.exists() {
                    return Err(format!("{} does not exist", path.display()));
                }
                self.parts.desktop.open(&path)?;
            }
        }
        Ok(Vec::new())
    }

    /// Runs `work` on its own thread. A panic there becomes an ordinary
    /// error, so the recording it was for is not lost with it.
    fn work<T: 'static>(
        &mut self,
        name: &str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        into: impl FnOnce(Result<T, String>) -> Msg + Send + 'static,
    ) {
        self.workers += 1;
        let tx = self.tx.clone();
        let into = Arc::new(std::sync::Mutex::new(Some(into)));
        let answer = {
            let into = Arc::clone(&into);
            move |result| {
                let into = into.lock().unwrap_or_else(|held| held.into_inner()).take();
                if let Some(into) = into {
                    let _ = tx.send(into(result));
                }
            }
        };
        let on_failure = answer.clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                answer(attempt(work));
            });
        if let Err(error) = spawned {
            on_failure(Err(format!("No thread could be started: {error}")));
        }
    }

    fn record(&mut self, run: Run, picked: Picked) -> Vec<Effect> {
        let loaded = self.sources.load();
        for problem in loaded.problems {
            self.machine.warn(problem);
        }
        let prepared = self.prepare(
            picked,
            loaded.settings.directory_path(),
            loaded.settings.fps,
        );
        let spec = match prepared {
            Ok(spec) => spec,
            Err(error) => return self.machine.started(run, Err(error)),
        };
        self.machine.set_title(spec.title.clone());
        let (recorder, cancel) = (Arc::clone(&self.parts.recorder), self.interrupt.clone());
        let door = self.door.clone();
        let (cleared, clear) = channel();
        self.on_the_screen("Clearing the overlay", move |scene| {
            scene.clear();
            let _ = cleared.send(());
        });
        // The recorder gives up by itself well before that.
        let (calls, limit) = (self.calls.clone(), self.limits.part * 4);
        self.work(
            "capture-start",
            move || {
                let _running = calls.begin("Starting the recorder", limit);
                await_clear(&clear, &cancel)?;
                recorder.start(
                    &spec,
                    Box::new(move |reason| {
                        door.died(run, reason);
                    }),
                    &cancel,
                )
            },
            move |started| Msg::Started(run, started),
        );
        Vec::new()
    }

    fn prepare(
        &mut self,
        picked: Picked,
        directory: PathBuf,
        fps: u32,
    ) -> Result<RecordingSpec, String> {
        let info = self.machine.info();
        std::fs::create_dir_all(&directory).map_err(|error| {
            format!(
                "The recordings folder {} cannot be used: {error}",
                directory.display()
            )
        })?;
        let movie = naming::unique_path(&directory, &info.title, "mp4")
            .map_err(|error| error.to_string())?;
        let id = format!(
            "{}-{}",
            info.created_at_ms,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let narrated = info.preset == Preset::Annotate && info.microphone;
        let spec = RecordingSpec {
            narration: narrated.then(|| self.journals.narration_path(&id)),
            id,
            created_at_ms: info.created_at_ms,
            preset: info.preset,
            title: naming::title_of(&movie),
            target: picked.target,
            output: picked.output,
            movie,
            microphone: info.microphone,
            desktop_audio: info.desktop_audio,
            tracks: info.tracks.clone(),
            keys: info.keys,
            ink_hold_ms: self.machine.settings().ink_hold_ms,
            fps,
        };
        let after = After::preset(info.preset);
        let entry = self
            .journals
            .create(spec.clone(), after)
            .map_err(|error| format!("{error:#}"))?;
        self.entry = Some(entry);
        Ok(spec)
    }

    fn started(&mut self, run: Run, started: Result<Box<dyn Recording>, String>) -> Vec<Effect> {
        if !self.machine.awaits_start(run) {
            self.drop_start(run, started);
            return Vec::new();
        }
        let start = started.map(|recording| {
            let start_ns = recording.start_ns();
            self.began(start_ns);
            let recorder = Lane::new("capture-recorder", Some(recording), &self.calls);
            self.active = Some(Active {
                recorder,
                presented: false,
                pen: None,
                settled: false,
                listens: false,
                readable: Readable::default(),
                over: CancellationToken::new(),
                strokes: Vec::new(),
                checkpoint: Instant::now(),
                saved_in_pause: false,
            });
            start_ns
        });
        let mut effects = self.machine.started(run, start);
        if let Some((dead, reason)) = self.early_death.take()
            && dead == run
        {
            effects.extend(self.machine.died(run, reason, monotonic_ns()));
        }
        effects
    }

    fn began(&mut self, start_ns: u64) {
        let ago_ms = monotonic_ns().saturating_sub(start_ns) / 1_000_000;
        let now_ms = u64::try_from(Local::now().timestamp_millis()).unwrap_or_default();
        let began = now_ms.saturating_sub(ago_ms);
        self.machine.set_began(began);
        if let Some(entry) = &mut self.entry {
            entry.journal.spec.created_at_ms = began;
            entry.save_or_warn();
        }
    }

    /// Clears up after a start that was cancelled while it was starting.
    fn drop_start(&mut self, run: Run, started: Result<Box<dyn Recording>, String>) {
        let entry = self
            .cancelled
            .iter()
            .position(|(cancelled, _)| *cancelled == run)
            .map(|index| self.cancelled.swap_remove(index).1);
        match (started, entry) {
            (Ok(recording), Some(mut entry)) => {
                // Marked again, now that there is a movie to name.
                if let Err(error) = entry.mark_discarded() {
                    warn!("{}", not_deleted(error));
                }
                self.discard_recording(
                    &Lane::new("capture-recorder", Some(recording), &self.calls),
                    Some(entry),
                );
            }
            (Ok(recording), None) => self.discard_recording(
                &Lane::new("capture-recorder", Some(recording), &self.calls),
                None,
            ),
            (Err(_), Some(entry)) => entry.remove(),
            (Err(_), None) => {}
        }
    }

    /// Begins the recording and starts the input, which can take seconds. The
    /// overlay follows once [`Msg::Listening`] says how that went.
    fn listen(&mut self, run: Run) {
        let (Some(active), Some(entry)) = (&self.active, &self.entry) else {
            return;
        };
        // Pictures are held in memory until then. A lock during the start has
        // paused it by now.
        active
            .recorder
            .call("Beginning the recording", self.limits.part, |tape| {
                if let Some(recording) = tape {
                    recording.begin();
                }
            });
        let over = active.over.clone();
        let spec = &entry.journal.spec;
        // A meeting shows no keys and has no drawing, so nothing is read.
        let reads = spec.preset != Preset::Meeting;
        let setup = InputSetup {
            target: spec.target.clone(),
            keys: spec.keys,
            draw_key: self.machine.settings().draw_key.clone(),
        };
        let (input, gate) = (Arc::clone(&self.parts.input), Arc::clone(&self.input.gate));
        let tx = self.tx.clone();
        self.input
            .ears
            .call("Starting the input", self.limits.part, move |ears| {
                let mut listening = Listening {
                    warnings: Vec::new(),
                    feed: LiveFeed::default(),
                    readable: Readable::default(),
                    listens: false,
                };
                if reads && !over.is_cancelled() {
                    match attempt(|| input.start(setup)) {
                        Ok(collector) => {
                            listening.feed = collector.feed();
                            listening.warnings = collector.warnings();
                            listening.readable = collector.readable();
                            listening.listens = true;
                            ears.put_on(run, collector, &gate);
                        }
                        Err(error) => listening
                            .warnings
                            .push(format!("Clicks and keys were not recorded: {error}")),
                    }
                }
                let _ = tx.send(Msg::Listening(run, listening));
            });
    }

    /// Opens the overlay with the clock as it is now. From here on it hears of
    /// every pause and resume, in the order the engine makes them.
    fn present(&mut self, run: Run, listening: Listening) {
        for warning in listening.warnings {
            self.machine.warn(warning);
        }
        // Stopped before the input was there.
        let (Some(active), Some(entry)) = (&mut self.active, &self.entry) else {
            return;
        };
        let Some(clock) = self.machine.clock().cloned() else {
            return;
        };
        active.listens = listening.listens;
        active.readable = listening.readable;
        active.presented = true;
        let pen = active.pen.take();
        let over = active.over.clone();
        let spec = &entry.journal.spec;
        let setup = OverlaySetup {
            clock,
            preset: spec.preset,
            target: spec.target.clone(),
            output: spec.output,
            keys: spec.keys,
            can_draw: self.machine.can_draw(),
            ink_hold_ms: spec.ink_hold_ms,
            drawing_keys: self.machine.settings().drawing_keys.clone(),
            draw_key: self.machine.settings().draw_key.clone(),
            feed: listening.feed,
        };
        let service = super::ServiceHandle::for_run(self.door.clone(), run);
        let tx = self.tx.clone();
        self.on_the_screen("Opening the overlay", move |scene| {
            let shown = if over.is_cancelled() {
                Ok(())
            } else {
                attempt(|| scene.show(setup, service))
            };
            let _ = tx.send(Msg::Shown(run, shown));
        });
        if let Some(on) = pen {
            self.on_the_screen("Changing the pen", move |scene| scene.overlay.draw(on));
        }
        // It ignored the states from before it was asked to open.
        self.on_screen = None;
    }

    fn shown(&mut self, shown: Result<(), String>) -> Vec<Effect> {
        // Stopped before it was up.
        let Some(active) = &mut self.active else {
            return Vec::new();
        };
        active.settled = true;
        if active.listens {
            self.warn_unguarded();
        }
        let Err(error) = shown else {
            return Vec::new();
        };
        if self.machine.info().preset == Preset::Annotate {
            return self
                .machine
                .abort(format!("The drawing overlay could not be opened: {error}"));
        }
        self.machine
            .warn(format!("The overlay could not be opened: {error}"));
        Vec::new()
    }

    fn warn_unguarded(&mut self) {
        if let Some(reason) = &self.unguarded {
            self.machine.warn(format!(
                "Locking the screen would not have paused this recording: {reason}"
            ));
        }
    }

    /// Has every part end the recording and hand over what it has. What arrives
    /// is saved at once, whatever becomes of the others.
    fn finish(&mut self, run: Run, after: After, at_ns: u64, clock: CaptureClock) -> Vec<Effect> {
        let (Some(active), Some(entry)) = (self.active.take(), &self.entry) else {
            let nothing = Err("Nothing was recorded".to_string());
            return self.machine.stopped(run, nothing);
        };
        self.input.set_wanted(false);
        self.reel.unload();
        active.over.cancel();
        let end_ms = clock.elapsed_ms(at_ns);
        let pauses = clock.pauses();
        let spec = entry.journal.spec.clone();
        let limit = copy_limit(&spec, self.limits.stop);
        let recorder = Arc::clone(&self.parts.recorder);
        self.ending = Some(Ending {
            run,
            movie: None,
            ink: None,
            input: None,
            warnings: Vec::new(),
        });
        self.workers += 3;
        let tx = self.tx.clone();
        active
            .recorder
            .call("Finishing the recording", limit, move |tape| {
                let finished = match tape.take() {
                    Some(recording) => attempt(|| recording.stop(at_ns)),
                    None => Err("Nothing was recorded".to_string()),
                };
                let movie = attempt(|| {
                    finished
                        .or_else(|error| salvage(recorder.as_ref(), &spec, error))
                        .and_then(|movie| located(&spec, movie))
                });
                let movie = movie.map_err(|error| {
                    if end_ms == 0 && !spec.movie.exists() {
                        NotFinished::Empty
                    } else {
                        NotFinished::Failed(error)
                    }
                });
                let _ = tx.send(Msg::Ended(run, Part::Movie(movie)));
            });
        let tx = self.tx.clone();
        self.on_the_screen("Closing the overlay", move |scene| {
            let ink = attempt(|| Ok(scene.finish(at_ns))).ok().flatten();
            let _ = tx.send(Msg::Ended(run, Part::Ink(ink)));
        });
        let (tx, gate) = (self.tx.clone(), Arc::clone(&self.input.gate));
        self.input
            .ears
            .call("Stopping the input", self.limits.part, move |ears| {
                let input = attempt(|| {
                    Ok(ears.take_off(&gate).map(|collector| Heard {
                        warnings: collector.warnings(),
                        collected: collector.stop(&clock),
                    }))
                });
                let _ = tx.send(Msg::Ended(run, Part::Input(input.ok())));
            });
        // Last, because a busy disk must not hold up any of that.
        if let Some(entry) = &mut self.entry {
            entry.journal.after = after;
            entry.journal.end_ms = Some(end_ms);
            entry.journal.strokes = active.strokes;
            entry.journal.pauses = pauses;
            entry.save_or_warn();
        }
        Vec::new()
    }

    /// Saves one part of a stopped recording. True once all are there.
    fn take_in(&mut self, run: Run, part: Part) -> bool {
        let Some(ending) = self.ending.as_mut().filter(|ending| ending.run == run) else {
            return false;
        };
        let saved = match part {
            Part::Movie(movie) => {
                ending.movie = Some(movie);
                false
            }
            Part::Ink(ink) => {
                ending.ink = Some(ink.is_some());
                match (ink, &mut self.entry) {
                    (Some(strokes), Some(entry)) => {
                        entry.journal.strokes = strokes;
                        true
                    }
                    _ => false,
                }
            }
            Part::Input(input) => {
                ending.input = Some(input.is_some());
                match (input, &mut self.entry) {
                    (Some(heard), Some(entry)) => {
                        let (collected, warnings) = heard
                            .map(|heard| (heard.collected, heard.warnings))
                            .unwrap_or_default();
                        ending.warnings = warnings;
                        entry.journal.collected = Some(collected);
                        true
                    }
                    _ => false,
                }
            }
        };
        let complete = ending.movie.is_some() && ending.ink.is_some() && ending.input.is_some();
        if saved && let Some(entry) = &self.entry {
            entry.save_or_warn();
        }
        complete
    }

    fn conclude(&mut self) -> Vec<Effect> {
        let Some((run, movie)) = self.keep() else {
            return Vec::new();
        };
        match movie {
            Ok(finished) => self.machine.stopped(run, Ok(finished)),
            Err(NotFinished::Failed(error)) => self.machine.stopped(run, Err(error)),
            Err(NotFinished::Empty) => {
                self.machine.nothing_recorded(run);
                Vec::new()
            }
        }
    }

    /// Puts a finished movie on record before anything else is tried. A part
    /// that never came is counted as lost, and what a checkpoint had of it is
    /// used.
    fn keep(&mut self) -> Option<(Run, Finish)> {
        let ending = self.ending.take()?;
        let mut movie = match ending.movie? {
            Ok(movie) => movie,
            Err(error) => {
                self.leave_for_later();
                return Some((ending.run, Err(error)));
            }
        };
        if let Some(entry) = &mut self.entry {
            // Part of the movie's warnings, so that a restart before the bundle
            // is built does not forget them. One that was already given at the
            // start is shown once.
            movie.0.warnings.extend(ending.warnings);
            if ending.ink != Some(true) {
                let lost = "The overlay did not answer, so the last ink may be missing";
                movie.0.warnings.push(lost.to_string());
            }
            if ending.input != Some(true) {
                let lost = "The input did not answer, so clicks and keys may be missing";
                movie.0.warnings.push(lost.to_string());
            }
            entry.journal.reached = Reached::Finished;
            entry.journal.movie = Some(movie.0.clone());
            entry.save_or_warn();
            self.finished = Some(Finished {
                spec: entry.journal.spec.clone(),
                movie: movie.0.clone(),
            });
        }
        Some((ending.run, Ok(movie)))
    }

    /// Keeps the journal of a movie that could not be finished, if there is
    /// anything in it. The disk may have been full.
    fn leave_for_later(&mut self) {
        match self.entry.take() {
            Some(entry) if entry.journal.content() == Content::None => entry.remove(),
            Some(entry) => {
                entry.save_or_warn();
            }
            None => {}
        }
    }

    /// Marks the recording as gone and leaves deleting it to a worker. Fails
    /// when a crash before that could bring it back.
    fn discard(&mut self) -> Result<(), String> {
        self.input.set_wanted(false);
        self.reel.unload();
        if let Some(active) = &self.active {
            active.over.cancel();
        }
        let at_ns = monotonic_ns();
        self.on_the_screen("Closing the overlay", move |scene| {
            scene.finish(at_ns);
        });
        let gate = Arc::clone(&self.input.gate);
        self.input
            .ears
            .call("Stopping the input", self.limits.part, move |ears| {
                drop(ears.take_off(&gate));
            });
        let mut entry = self.entry.take();
        let marked = entry.as_mut().map_or(Ok(()), Entry::mark_discarded);
        if let Some(active) = self.active.take() {
            self.discard_recording(&active.recorder, entry);
        } else if let Some(entry) = entry {
            entry.remove();
        }
        marked.map_err(not_deleted)
    }

    fn discard_recording(&mut self, recorder: &Lane<Tape>, entry: Option<Entry>) {
        self.workers += 1;
        let tx = self.tx.clone();
        recorder.call(
            "Deleting the recording",
            self.limits.part * 4,
            move |tape| {
                let deleted = attempt(|| {
                    if let Some(recording) = tape.take() {
                        recording.discard();
                    }
                    Ok(())
                });
                // A journal that stays has the movie deleted at the next start.
                if let (Ok(()), Some(entry)) = (deleted, entry) {
                    entry.remove();
                }
                let _ = tx.send(Msg::Discarded);
            },
        );
    }

    fn analyse(&mut self, run: Run) -> Vec<Effect> {
        let provider = self.sources.narration();
        let Some(entry) = &mut self.entry else {
            return self
                .machine
                .analysed(run, Err("the recording is gone".to_string()));
        };
        let input = match pipeline_input(entry, self.parts.pipeline.as_ref(), provider) {
            Ok(input) => input,
            Err(error) => return self.machine.analysed(run, Err(error)),
        };
        if let Some(warning) = missing_transcript(&input) {
            self.machine.warn(warning);
        }
        self.interrupt = CancellationToken::new();
        let (pipeline, cancel) = (Arc::clone(&self.parts.pipeline), self.interrupt.clone());
        let tx = self.tx.clone();
        let running = self
            .calls
            .begin("Building the bundle", self.limits.analysis);
        self.work(
            "capture-analyse",
            move || {
                let progress = move |progress| {
                    running.moved();
                    let _ = tx.send(Msg::Progress(run, progress));
                };
                pipeline.run(input, &progress, &cancel)
            },
            move |analysed| Msg::Analysed(run, analysed),
        );
        Vec::new()
    }

    fn job(&mut self, id: JobId, kind: JobKind, context: JobContext) {
        let settings = self.sources.load().settings;
        let mut entry = None;
        if kind == JobKind::Meeting {
            // A crash from here on must not hand it over a second time, so
            // without a record of the hand-off there is none.
            match self.record_hand_off(&context) {
                Ok(recorded) => entry = Some(recorded),
                Err(error) => {
                    self.work(
                        "capture-job",
                        || Ok(()),
                        move |_| Msg::JobFinished(id, None, context.recording, Err(error.into())),
                    );
                    return;
                }
            }
        }
        let recording = context.recording.clone();
        self.work(
            "capture-job",
            move || {
                let finished = match kind {
                    JobKind::Publish => {
                        jobs::publish(&settings.publish_command, &context, jobs::PUBLISH_LIMIT)
                    }
                    // Handing a meeting over twice is worth a wait for the disk.
                    JobKind::Meeting => entry
                        .as_ref()
                        .map_or(Ok(()), Entry::sync)
                        .map_err(|error| not_noted(&error).into())
                        .and_then(|()| {
                            jobs::meeting(&settings.meeting_command, &context, jobs::MEETING_LIMIT)
                        }),
                };
                Ok((entry.map(Box::new), finished))
            },
            move |worked| {
                let (entry, finished) =
                    worked.unwrap_or_else(|error| (None, Err(Failure::uncertain(error))));
                Msg::JobFinished(id, entry, recording, finished)
            },
        );
    }

    /// On an error the journal stays where it was, for another try.
    fn record_hand_off(&mut self, context: &JobContext) -> Result<Entry, String> {
        let mut entry = match self.entry.take().or_else(|| self.unpolished.take()) {
            Some(entry) => entry,
            None => {
                let finished = self
                    .finished
                    .clone()
                    .ok_or_else(|| "There is no finished recording".to_string())?;
                let mut entry = self
                    .journals
                    .create(finished.spec, After::Keep)
                    .map_err(|error| not_noted(&error))?;
                entry.journal.movie = Some(finished.movie);
                entry
            }
        };
        let before = entry.journal.reached;
        entry.journal.moved_to(context.recording.clone());
        entry.journal.reached = Reached::HandingOff;
        if let Err(error) = entry.save() {
            entry.journal.reached = before;
            self.entry = Some(entry);
            return Err(not_noted(&error));
        }
        Ok(entry)
    }

    fn job_finished(
        &mut self,
        id: JobId,
        entry: Option<Box<Entry>>,
        recording: PathBuf,
        finished: Result<JobOutput, Failure>,
    ) -> Vec<Effect> {
        if let Some(mut entry) = entry {
            // A movie that is still to be finished is finished where it is now.
            if let Ok(JobOutput {
                recording: Some(moved),
                ..
            }) = &finished
            {
                entry.journal.moved_to(moved.clone());
            }
            let shown = matches!(&self.finished, Some(finished) if finished.spec.id == entry.journal.spec.id);
            let left = entry.retire();
            if shown {
                self.unpolished = left;
            }
        }
        if let Err(Failure { message, .. }) = &finished {
            warn!(recording = %recording.display(), "a capture job failed: {message}");
        }
        let now_at = finished
            .as_ref()
            .ok()
            .and_then(|output| output.recording.clone())
            .unwrap_or(recording);
        self.machine.job_finished(id, finished, now_at.is_file())
    }

    /// Works through what earlier processes left, beside new recordings.
    fn recover(&mut self) {
        // Before anything can start, so a new recording cannot take the name
        // of one that is about to be deleted.
        let (discarded, unfinished): (Vec<_>, Vec<_>) = self
            .journals
            .unfinished()
            .into_iter()
            .partition(|entry| entry.journal.reached == Reached::Discarded);
        discarded.into_iter().for_each(Entry::finish_discard);
        if unfinished.is_empty() {
            return;
        }
        info!(count = unfinished.len(), "recovering unfinished recordings");
        let parts = self.parts.clone();
        let sources = self.sources.clone();
        let cancel = self.closing.clone();
        let tx = self.tx.clone();
        let (calls, limits) = (self.calls.clone(), self.limits);
        self.work(
            "capture-recover",
            move || {
                for entry in unfinished {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let recovered = recover(&parts, &sources, (&calls, limits), entry, &cancel);
                    let _ = tx.send(Msg::Recovered(recovered.map(|found| found.map(Box::new))));
                }
                Ok(())
            },
            |_| Msg::RecoveryEnded,
        );
    }

    /// Finishes the movie under way and lets jobs end. A bundle that is not
    /// ready stays in the journal for the next start.
    ///
    /// When a part hangs there is no use in waiting for it, so the service ends
    /// once the others are quiet and the movie is finished.
    fn shut_down(mut self, rx: &Receiver<Msg>, hangs: bool) {
        self.closing.cancel();
        let effects = self.machine.shut_down(monotonic_ns());
        if let Err(error) = self.perform(effects) {
            warn!("{error}");
        }
        self.announce();
        let deadline = Instant::now() + self.limits.shut_down;
        while self.workers > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            let finishing = matches!(&self.ending, Some(ending) if ending.movie.is_none());
            let wait = if hangs && !finishing {
                left.min(LAST_CALL)
            } else {
                left
            };
            let Ok(msg) = rx.recv_timeout(wait) else {
                warn!(
                    workers = self.workers,
                    "gave up waiting for capture to finish"
                );
                break;
            };
            match msg {
                Msg::Command(_, _, _, answer) => {
                    answer(Err("The capture service is shutting down".to_string()));
                }
                Msg::Started(run, started) => {
                    self.workers -= 1;
                    self.drop_start(run, started);
                }
                Msg::Ended(run, part) => {
                    self.workers -= 1;
                    if self.take_in(run, part) {
                        self.keep_for_later();
                    }
                }
                Msg::Analysed(_, analysed) => {
                    self.workers -= 1;
                    if analysed.is_ok() {
                        self.settle();
                    }
                }
                Msg::JobFinished(id, entry, recording, finished) => {
                    self.workers -= 1;
                    let effects = self.job_finished(id, entry, recording, finished);
                    if let Err(error) = self.perform(effects) {
                        warn!("{error}");
                    }
                }
                Msg::Copied(_, copied, answer) => {
                    self.workers -= 1;
                    if let Some(answer) = answer {
                        answer(copied);
                    }
                }
                Msg::Picked(..) | Msg::Discarded | Msg::RecoveryEnded => {
                    self.workers -= 1;
                }
                // A recovered meeting that was not handed over keeps its
                // journal, because dropping the entry leaves it on disk.
                Msg::Recovered(_)
                | Msg::Drawing(..)
                | Msg::Strokes(..)
                | Msg::Died(..)
                | Msg::Locked(..)
                | Msg::Asleep(..)
                | Msg::LockRequested(_)
                | Msg::Listening(..)
                | Msg::Shown(..)
                | Msg::Heard(..)
                | Msg::Guarded(_)
                | Msg::Progress(..)
                | Msg::ShutDown => {}
            }
        }
        // Without the parts that hang.
        if matches!(&self.ending, Some(ending) if ending.movie.is_some()) {
            self.keep_for_later();
        }
        if let Some(mut entry) = self.entry.take() {
            let nothing_left = match entry.journal.reached {
                Reached::Recording => entry.journal.content() == Content::None,
                Reached::Finished => entry.journal.after == After::Keep,
                Reached::HandingOff | Reached::Unpolished | Reached::Discarded => false,
            };
            if nothing_left {
                entry.retire();
            } else {
                entry.journal.clean = true;
                entry.save_or_warn();
            }
        }
    }

    /// A recording that ends with the service. What comes after the movie is left
    /// to the next start.
    fn keep_for_later(&mut self) {
        let after = self.machine.pending();
        if let (Some(after), Some(entry)) = (after, &mut self.entry) {
            entry.journal.after = after;
        }
        if matches!(self.keep(), Some((_, Ok(_)))) && after == Some(After::Keep) {
            self.settle();
        }
    }

    fn settle(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.unpolished = entry.retire();
        }
    }
}

/// Waits until the last recording's overlay is off the screen, so it is not in
/// the first picture. One that is stuck does not stop a new recording.
fn await_clear(clear: &Receiver<()>, cancel: &CancellationToken) -> Result<(), String> {
    let deadline = Instant::now() + CLEAR_LIMIT;
    while !cancel.is_cancelled() {
        match clear.recv_timeout(Duration::from_millis(20)) {
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(RecvTimeoutError::Timeout) => {
                warn!("recording without waiting for the last overlay to go");
                return Ok(());
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
    Err("the recording was cancelled".to_string())
}

fn is_news(last: Option<&State>, state: &State) -> bool {
    last.is_none_or(|last| {
        last.elapsed_ms / 1000 != state.elapsed_ms / 1000
            || State {
                elapsed_ms: last.elapsed_ms,
                ..state.clone()
            } != *last
    })
}

/// Taking out what came after a stop that was handled late copies the whole
/// movie, and repairing it if that failed copies it again. Being ended during
/// either is safe: the movie stays, and recovery finishes it.
fn copy_limit(spec: &RecordingSpec, at_least: Duration) -> Duration {
    let bytes = std::fs::metadata(&spec.movie).map_or(0, |file| file.len());
    at_least + Duration::from_secs(2 * bytes / SLOW_DISK_BYTES_PER_SECOND)
}

fn salvage(recorder: &dyn Recorder, spec: &RecordingSpec, error: String) -> Result<Movie, String> {
    if !std::fs::metadata(&spec.movie).is_ok_and(|file| file.len() > 0) {
        return Err(error);
    }
    warn!("repairing a recording that did not finish: {error}");
    recorder.recover(spec).map_err(|_| {
        sentences(&[
            error,
            format!(
                "What was recorded is in {}, and the next start of the service tries to repair it",
                spec.movie.display()
            ),
        ])
    })
}

/// What is on screen, as the thread that waits for it knows it.
struct Scene {
    overlay: Arc<dyn Overlay>,
    shown: bool,
    /// Something of the last recording may be on screen, its ending at least.
    /// The ending is shown even without an overlay before it.
    lit: bool,
}

impl Scene {
    fn new(overlay: Arc<dyn Overlay>) -> Self {
        Self {
            overlay,
            shown: false,
            lit: false,
        }
    }

    fn clear(&mut self) {
        self.shown = false;
        if std::mem::take(&mut self.lit) {
            self.overlay.clear();
        }
    }

    fn state(&mut self, state: &State) {
        self.lit |= matches!(state.phase, Phase::Processing | Phase::Done | Phase::Error);
        self.overlay.state(state);
    }

    fn show(&mut self, setup: OverlaySetup, service: super::ServiceHandle) -> Result<(), String> {
        (self.shown, self.lit) = (true, true);
        self.overlay.show(setup, service)
    }

    /// Closes the overlay as of `at_ns`. `None` when it cannot say what was
    /// drawn. One that never opened still remembers the last recording, so it
    /// is not asked.
    fn finish(&mut self, at_ns: u64) -> Option<Vec<Stroke>> {
        if std::mem::take(&mut self.shown) {
            self.overlay.pause(at_ns);
            self.overlay.finish()
        } else {
            Some(Vec::new())
        }
    }
}

const TOO_SLOW: &str = "its files could not be read in time";

/// A bundle's files, unless the disk they are on does not answer.
fn gathered(
    pipeline: Arc<dyn Pipeline>,
    folder: PathBuf,
    deadline: Instant,
) -> Result<Clip, String> {
    let (tell, told) = channel();
    std::thread::Builder::new()
        .name("capture-gather".into())
        .spawn(move || tell.send(attempt(|| pipeline.clip(&folder))))
        .map_err(|error| format!("No thread could be started: {error}"))?;
    told.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| Err(TOO_SLOW.to_string()))
}

/// Runs a part's code; a panic in it is an error like any other.
fn attempt<T>(step: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(step))
        .unwrap_or_else(|_| Err("An internal error stopped this step".to_string()))
}

fn not_noted(error: &anyhow::Error) -> String {
    format!("The recording was not handed over, because that could not be noted: {error:#}")
}

fn not_deleted(error: anyhow::Error) -> String {
    format!("The recording is being deleted, but would come back after a crash: {error:#}")
}

fn located(spec: &RecordingSpec, movie: Movie) -> Result<(Movie, PathBuf, u64), String> {
    let size = std::fs::metadata(&spec.movie)
        .map_err(|_| "The recording stopped without producing a file".to_string())?
        .len();
    Ok((movie, spec.movie.clone(), size))
}

/// Notes the bundle's folder before anything can be built in it.
fn pipeline_input(
    entry: &mut Entry,
    pipeline: &dyn Pipeline,
    provider: Result<crate::utils::Config, String>,
) -> Result<PipelineInput, String> {
    let bundle = match &entry.journal.bundle {
        Some(bundle) => bundle.clone(),
        None => {
            let bundle = pipeline.allocate(entry.journal.spec.created_at_ms)?;
            entry.journal.bundle = Some(bundle.clone());
            if let Err(error) = entry.save() {
                // After a crash nobody would know of it, and build another.
                entry.journal.bundle = None;
                pipeline.clear_unfinished(&bundle);
                return Err(format!("its folder could not be noted: {error:#}"));
            }
            bundle
        }
    };
    let journal = &entry.journal;
    let spec = &journal.spec;
    let movie = journal.movie.clone();
    let duration_ms = movie.as_ref().map_or(0, |movie| movie.duration_ms);
    let mut strokes = journal.strokes.clone();
    let mut collected = journal.collected.clone().unwrap_or_default();
    cut_off(
        &mut strokes,
        &mut collected,
        journal.end_ms.unwrap_or(duration_ms),
    );
    Ok(PipelineInput {
        bundle,
        session: Session {
            created_at_ms: spec.created_at_ms,
            duration_ms,
            title: spec.title.clone(),
            target: spec.target.clone(),
            output: Some(spec.output),
            strokes,
            events: collected.events,
            cursor: collected.cursor,
            windows: collected.windows,
            pauses: journal.pauses.clone(),
        },
        ink_hold_ms: spec.ink_hold_ms,
        movie: spec.movie.clone(),
        narration: spec
            .narration
            .clone()
            .filter(|_| movie.is_some_and(|movie| movie.narrated)),
        provider,
    })
}

/// Leaves out what is from after the end of the recording. A part that heard of
/// the stop late may have gone on for a while.
fn cut_off(strokes: &mut Vec<Stroke>, collected: &mut Collected, end_ms: u64) {
    strokes.retain_mut(|stroke| {
        stroke.points.retain(|point| point.t <= end_ms);
        stroke.t1 = stroke.t1.min(end_ms);
        stroke.t0 <= end_ms && !stroke.points.is_empty()
    });
    collected.events.retain_mut(|event| {
        if let Event::Drag { t1, .. } | Event::Keys { t1, .. } = event {
            *t1 = (*t1).min(end_ms);
        }
        event.time() <= end_ms
    });
    collected.cursor.retain(|sample| sample.t <= end_ms);
    collected.windows.retain(|snapshot| snapshot.t <= end_ms);
}

fn missing_transcript(input: &PipelineInput) -> Option<String> {
    match (&input.narration, &input.provider) {
        (Some(_), Err(reason)) => Some(format!("There is no transcript: {reason}")),
        _ => None,
    }
}

/// Finishes one recording an earlier process left. `Ok(None)` when there was
/// nothing worth keeping or the service is going down.
fn recover(
    parts: &Parts,
    sources: &Sources,
    (calls, limits): (&Calls, Limits),
    mut entry: Entry,
    cancel: &CancellationToken,
) -> Result<Option<Recovery>, String> {
    let spec = entry.journal.spec.clone();
    if entry.journal.reached == Reached::Unpolished {
        polish(parts, (calls, limits), entry);
        return Ok(None);
    }
    match entry.journal.content() {
        Content::Some => {}
        // A finished hand-off may well have moved it.
        Content::None => {
            entry.remove();
            return Ok(None);
        }
        Content::Unreachable => {
            return Err(format!(
                "The recording {} cannot be reached at {}. It is recovered once the service \
                 starts with that drive there",
                spec.title,
                spec.movie.display()
            ));
        }
    }
    let lost = |entry: Entry, reason: &str| {
        if let Some(folder) = &entry.journal.bundle {
            parts.pipeline.clear_unfinished(folder);
        }
        entry.abandon();
        Err(sentences(&[
            format!("The recording {} could not be recovered", spec.title),
            reason.to_string(),
            format!("What was recorded is in {}", spec.movie.display()),
        ]))
    };
    if entry.journal.attempts >= MAX_RECOVERIES {
        return lost(entry, "Recovering it crashed the capture service");
    }
    let cut_short = entry.journal.reached == Reached::Recording;
    if entry.journal.movie.is_none() {
        match repair(parts.recorder.as_ref(), (calls, limits), &mut entry) {
            Ok(movie) => {
                entry.journal.movie = Some(movie);
                entry.journal.reached = Reached::Finished;
                entry.save_or_warn();
            }
            Err(error) if error.useless => return lost(entry, &error.message),
            Err(error) => return Err(postponed(&spec, error.message)),
        }
    }
    let movie = entry.journal.movie.clone().unwrap_or(Movie {
        duration_ms: 0,
        narrated: false,
        unfinished: false,
        silent: false,
        warnings: Vec::new(),
    });

    let mut warnings = vec![if entry.journal.clean {
        "Finished after the capture service restarted".to_string()
    } else {
        "Recovered after the capture service stopped unexpectedly".to_string()
    }];
    warnings.extend(movie.warnings.clone());
    if movie.unfinished {
        warnings.push(UNFINISHED.to_string());
    }
    if cut_short && entry.journal.after == After::Bundle {
        warnings.push(
            if entry.journal.collected.is_some() {
                "Clicks, keys, the pointer and windows from its last seconds may be missing"
            } else {
                "Clicks, keys, the pointer and windows were lost"
            }
            .to_string(),
        );
    }
    if entry.journal.after != After::Bundle
        && let Some(folder) = &entry.journal.bundle
    {
        parts.pipeline.clear_unfinished(folder);
    }
    let mut bundle = None;
    entry.journal.attempts += 1;
    let counted = entry.save();
    if entry.journal.after == After::Bundle {
        let done = entry
            .journal
            .bundle
            .as_deref()
            .and_then(|folder| parts.pipeline.finished(folder));
        let mut got_stuck = false;
        let built = match done {
            Some(output) => Ok(output),
            None if let Err(error) = &counted => {
                return Err(postponed(&spec, uncounted(error)));
            }
            None => pipeline_input(&mut entry, parts.pipeline.as_ref(), sources.narration())
                .and_then(|input| {
                    warnings.extend(missing_transcript(&input));
                    let running = calls.begin("Building a bundle again", limits.analysis);
                    let built = catch_unwind(AssertUnwindSafe(|| {
                        parts.pipeline.run(input, &|_| running.moved(), cancel)
                    }))
                    .unwrap_or_else(|_| Err("An internal error stopped this step".to_string()));
                    got_stuck = running.got_stuck();
                    built
                }),
        };
        match built {
            Ok(output) => {
                bundle = Some(output.bundle);
                warnings.extend(output.warnings);
            }
            Err(_) if cancel.is_cancelled() => {
                // Interrupted on purpose, which says nothing about whether
                // the next attempt will crash. Unless it is what the service
                // ends for: that would go on at every start.
                if !got_stuck {
                    entry.journal.attempts -= 1;
                    entry.save_or_warn();
                }
                return Ok(None);
            }
            Err(error) => warnings.push(format!("The bundle could not be built: {error}")),
        }
    }
    let tracks = tracks_in(&movie, &spec.tracks);
    let to_hand_off =
        entry.journal.after == After::Meeting && entry.journal.reached == Reached::Finished;
    let meeting = to_hand_off && !tracks.is_empty();
    if to_hand_off && !meeting {
        warnings.push(NO_SOUND.to_string());
    }
    if entry.journal.reached == Reached::HandingOff {
        warnings.push(
            "It may already have been handed to the meeting command, so that was not repeated"
                .to_string(),
        );
    }
    let recovered = Recovered {
        info: Info {
            preset: spec.preset,
            title: spec.title.clone(),
            label: naming::label(&spec.target),
            output: spec.target.output.clone(),
            microphone: spec.microphone,
            desktop_audio: spec.desktop_audio,
            keys: spec.keys,
            created_at_ms: spec.created_at_ms,
            tracks,
        },
        result: CaptureResult {
            recording: spec.movie.clone(),
            bundle,
            size_bytes: std::fs::metadata(&spec.movie).map_or(0, |file| file.len()),
            duration_ms: movie.duration_ms,
            copied: false,
            url: None,
            warning: Some(sentences(&warnings)),
        },
        meeting,
        maybe_handed_off: entry.journal.reached == Reached::HandingOff,
    };
    info!(recording = %spec.movie.display(), "recovered a recording");
    let finished = Finished { spec, movie };
    if meeting {
        // Recovering it worked; only handing it over is left.
        entry.journal.attempts = 0;
        entry.save_or_warn();
        return Ok(Some(Recovery {
            recovered,
            entry: Some(entry),
            unpolished: None,
            finished,
        }));
    }
    let entry = entry.retire();
    Ok(Some(Recovery {
        recovered,
        entry: None,
        unpolished: entry,
        finished,
    }))
}

/// Finishes a movie that had no room before. The recording was shown, bundled
/// and handed over long ago, so nobody is told.
fn polish(parts: &Parts, watch: (&Calls, Limits), mut entry: Entry) {
    let spec = entry.journal.spec.clone();
    match entry.journal.content() {
        Content::Some if entry.journal.attempts < MAX_RECOVERIES => {}
        Content::Unreachable => return,
        // It is gone, or finishing it crashes. It plays as it is.
        _ => return entry.remove(),
    }
    match repair(parts.recorder.as_ref(), watch, &mut entry) {
        // Its journal says so already, and how often this was tried.
        Ok(movie) if movie.unfinished => {
            info!(recording = %spec.movie.display(), "there is still no room to finish a movie");
        }
        Ok(_) => {
            info!(recording = %spec.movie.display(), "finished a movie that had no room");
            entry.remove();
        }
        Err(error) if error.useless => {
            warn!(recording = %spec.movie.display(), "a movie cannot be finished: {}", error.message);
            entry.remove();
        }
        Err(error) => {
            warn!(recording = %spec.movie.display(), "a movie is still unfinished: {}", error.message);
        }
    }
}

fn postponed(spec: &RecordingSpec, reason: String) -> String {
    sentences(&[
        format!("The recording {} could not be recovered yet", spec.title),
        reason,
        format!(
            "It is in {} and is tried again when the service starts",
            spec.movie.display()
        ),
    ])
}

/// Work that may end the service is not begun without a count of the attempts,
/// or it could end every one that starts.
fn uncounted(error: &anyhow::Error) -> String {
    format!("The attempt could not be noted: {error:#}")
}

/// Has the recorder repair the movie. A crash, a panic or a hang in it counts
/// towards [`MAX_RECOVERIES`]; what it reports in time does not.
fn repair(
    recorder: &dyn Recorder,
    (calls, limits): (&Calls, Limits),
    entry: &mut Entry,
) -> Result<Movie, Unrecovered> {
    entry.journal.attempts += 1;
    if let Err(error) = entry.save() {
        entry.journal.attempts -= 1;
        return Err(Unrecovered {
            message: uncounted(&error),
            useless: false,
        });
    }
    let spec = entry.journal.spec.clone();
    let running = calls.begin("Recovering a recording", copy_limit(&spec, limits.stop));
    let Ok(repaired) = catch_unwind(AssertUnwindSafe(|| recorder.recover(&spec))) else {
        return Err(Unrecovered {
            message: "The recorder failed".to_string(),
            useless: false,
        });
    };
    let is_finished = matches!(&repaired, Ok(movie) if !movie.unfinished);
    if is_finished || !running.got_stuck() {
        entry.journal.attempts -= 1;
        entry.save_or_warn();
    }
    repaired
}
