//! What the service is doing and what it will accept, with no I/O: commands
//! and events go in, [`Effect`]s for the engine to carry out come out.
//!
//! [`Machine::refusal`] alone decides whether a command is accepted, and
//! `actions` lists what it accepts, so the two cannot disagree.

use std::path::PathBuf;

use chrono::{DateTime, Local};

use super::jobs::Failure;
use super::naming::{self, AudioTrack};
use super::ports::{Movie, PickRequest, Picked, PipelineOutput};
use crate::capture::clock::CaptureClock;
use crate::capture::config::CaptureSettings;
use crate::capture::protocol::{
    Action, AudioDefaults, CaptureResult, Command, Defaults, Job, JobKind, JobPhase, KeyDisplay,
    Phase, Preset, Progress, StartRequest, State,
};

pub const ALL_ACTIONS: [Action; 14] = [
    Action::Start,
    Action::Pause,
    Action::Resume,
    Action::Stop,
    Action::Cancel,
    Action::Dismiss,
    Action::Draw,
    Action::ShowKeys,
    Action::Rename,
    Action::Publish,
    Action::Meeting,
    Action::Copy,
    Action::Open,
    Action::OpenFolder,
];

/// Counts starts, so an answer meant for an abandoned one is recognised.
pub type Run = u64;
pub type JobId = u64;
/// Counts finished recordings, so what comes back about one finds it after it
/// was dismissed. 0 is none.
pub type OutcomeId = u64;

#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub monotonic_ns: u64,
    pub local: DateTime<Local>,
}

/// What was asked for, with every default filled in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub preset: Preset,
    pub title: String,
    pub label: String,
    pub output: String,
    pub microphone: bool,
    pub desktop_audio: bool,
    pub keys: KeyDisplay,
    pub created_at_ms: u64,
    pub tracks: Vec<AudioTrack>,
}

/// What happens once the movie is finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum After {
    Bundle,
    Keep,
    Meeting,
}

impl After {
    pub fn preset(preset: Preset) -> Self {
        match preset {
            Preset::Annotate => Self::Bundle,
            Preset::Record => Self::Keep,
            Preset::Meeting => Self::Meeting,
        }
    }
}

/// What to copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Copied {
    Link(String),
    /// The bundle's files, or its summary where only text can go.
    Bundle(PathBuf),
    /// The file, or its path.
    Movie(PathBuf),
}

/// Everything a job may need, taken when it starts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobContext {
    pub recording: PathBuf,
    pub bundle: Option<PathBuf>,
    pub title: String,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub tracks: Vec<AudioTrack>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Pick(PickRequest),
    /// Abandon the picking, starting or analysing under way.
    Interrupt,
    Record(Picked),
    /// Open the overlay and start collecting input.
    ShowRecording {
        start_ns: u64,
    },
    Pause {
        at_ns: u64,
    },
    Resume {
        at_ns: u64,
    },
    Draw(bool),
    /// Answered with [`Machine::keys_shown`] if it worked.
    ShowKeys {
        keys: KeyDisplay,
        at_ns: u64,
    },
    /// Close the overlay and finish the movie; answered with
    /// [`Machine::stopped`]. Nothing after `at_ns` belongs in it.
    Finish {
        after: After,
        at_ns: u64,
        /// What the events are timed by.
        clock: CaptureClock,
    },
    /// Close the overlay and delete what was recorded.
    Discard,
    Analyse,
    /// Remember across a restart that no bundle is wanted.
    SkipBundle,
    /// The result is safe, so nothing is left to recover.
    Settle,
    Job {
        id: JobId,
        kind: JobKind,
        context: JobContext,
    },
    /// Answered with [`Machine::copied`].
    Copy {
        what: Copied,
        of: OutcomeId,
    },
    Rename {
        from: PathBuf,
        title: String,
    },
    Open(PathBuf),
}

/// What a job left behind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobOutput {
    /// What to show: a path, a link or a job's identifier.
    pub output: Option<String>,
    pub url: Option<String>,
    /// Where the job moved the recording.
    pub recording: Option<PathBuf>,
}

/// A recording that an earlier process left unfinished.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recovered {
    pub info: Info,
    pub result: CaptureResult,
    /// Hand it to the meeting command, which had not been run.
    pub meeting: bool,
    /// The meeting command had been started and nobody knows how it ended.
    pub maybe_handed_off: bool,
}

/// Whether the meeting command has the recording. Kept apart from the last
/// job, which a later one replaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HandOff {
    /// Never tried, or it said that it failed.
    #[default]
    Open,
    /// The recording's name is no longer ours to change.
    Taken,
    /// It was cut off and may have the recording. Trying again could process
    /// one meeting twice.
    Unknown,
}

/// A finished recording, and what has become of it since.
#[derive(Debug, Default)]
struct Outcome {
    id: OutcomeId,
    result: CaptureResult,
    warnings: Vec<String>,
    movie_present: bool,
    hand_off: HandOff,
    job: Option<(JobId, Job)>,
}

impl Outcome {
    fn job_running(&self) -> bool {
        matches!(&self.job, Some((_, job)) if job.phase == JobPhase::Running)
    }

    /// One that runs, or failed and may be tried again.
    fn has_open_job(&self) -> bool {
        matches!(&self.job, Some((_, job)) if job.phase != JobPhase::Done)
    }

    fn hand_off_failed(&self) -> bool {
        let failed = |job: &Job| job.kind == JobKind::Meeting && job.phase == JobPhase::Error;
        matches!(&self.job, Some((_, job)) if failed(job))
    }

    fn runs(&self, id: JobId) -> bool {
        matches!(&self.job, Some((job, _)) if *job == id)
    }

    /// The result as clients see it.
    fn shown(&self) -> CaptureResult {
        CaptureResult {
            warning: (!self.warnings.is_empty()).then(|| sentences(&self.warnings)),
            ..self.result.clone()
        }
    }

    fn copied(&self) -> Copied {
        let CaptureResult {
            url,
            bundle,
            recording,
            ..
        } = &self.result;
        match (url, bundle) {
            (Some(url), _) => Copied::Link(url.clone()),
            (None, Some(bundle)) => Copied::Bundle(bundle.clone()),
            (None, None) => Copied::Movie(recording.clone()),
        }
    }
}

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Idle,
    Selecting,
    /// A target is chosen and the first frame has not arrived.
    Starting,
    Recording {
        clock: CaptureClock,
        drawing: bool,
    },
    Stopping {
        elapsed_ms: u64,
        after: After,
        /// Why it ended, when nobody asked it to.
        died: Option<String>,
    },
    Analysing {
        progress: Progress,
        cancelled: bool,
        result: CaptureResult,
    },
    Done(Box<Outcome>),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct Machine {
    stage: Stage,
    run: Run,
    last_job: JobId,
    last_outcome: OutcomeId,
    info: Info,
    warnings: Vec<String>,
    settings: CaptureSettings,
    /// Input is being read, and it is known what the keys mean.
    keys_readable: bool,
    locked: bool,
    asleep: bool,
    /// Why the last recording left nothing, while idle.
    notice: Option<String>,
    /// The finished recording that was dismissed last, until another one is
    /// finished.
    last: Option<Box<Outcome>>,
    /// The session was locked while a recording was starting.
    hold_at_start: bool,
}

impl Machine {
    pub fn new(settings: CaptureSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    pub fn configure(&mut self, settings: CaptureSettings) {
        self.settings = settings;
    }

    pub fn settings(&self) -> &CaptureSettings {
        &self.settings
    }

    pub fn run(&self) -> Run {
        self.run
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    pub fn phase(&self) -> Phase {
        match &self.stage {
            Stage::Idle => Phase::Idle,
            Stage::Selecting | Stage::Starting => Phase::Selecting,
            Stage::Recording { clock, .. } if clock.is_paused() => Phase::Paused,
            Stage::Recording { .. } => Phase::Recording,
            Stage::Stopping { .. } | Stage::Analysing { .. } => Phase::Processing,
            Stage::Done(_) => Phase::Done,
            Stage::Failed(_) => Phase::Error,
        }
    }

    pub fn clock(&self) -> Option<&CaptureClock> {
        match &self.stage {
            Stage::Recording { clock, .. } => Some(clock),
            _ => None,
        }
    }

    /// When the first picture was taken, rather than when it was asked for:
    /// choosing a target can take a while.
    pub fn set_began(&mut self, created_at_ms: u64) {
        self.info.created_at_ms = created_at_ms;
    }

    pub fn set_keys_readable(&mut self, readable: bool) {
        self.keys_readable = readable;
    }

    pub fn keys_shown(&mut self, keys: KeyDisplay) {
        self.info.keys = keys;
    }

    pub fn can_draw(&self) -> bool {
        self.info.preset != Preset::Meeting
    }

    /// Notes something that was left out of the recording under way.
    pub fn warn(&mut self, warning: String) {
        let warnings = match &mut self.stage {
            Stage::Done(outcome) => &mut outcome.warnings,
            _ => &mut self.warnings,
        };
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }

    /// The title the file got, once a free name was found.
    pub fn set_title(&mut self, title: String) {
        self.info.title = title;
    }

    pub fn actions(&self) -> Vec<Action> {
        ALL_ACTIONS
            .into_iter()
            .filter(|action| self.refusal(*action).is_none())
            .collect()
    }

    /// Why `action` is not accepted now, or `None` when it is.
    fn refusal(&self, action: Action) -> Option<&'static str> {
        let outcome = self.outcome();
        // Never while someone may be typing a password.
        if self.away() && matches!(action, Action::Start | Action::Resume) {
            return Some("The session is locked");
        }
        let (accepted, otherwise) = match action {
            Action::Start => (
                matches!(self.stage, Stage::Idle | Stage::Done(_) | Stage::Failed(_)),
                "A recording is already under way",
            ),
            Action::Pause => (
                self.phase() == Phase::Recording,
                "There is no running recording to pause",
            ),
            Action::Resume => (
                self.phase() == Phase::Paused,
                "There is no paused recording to resume",
            ),
            Action::Stop => (
                matches!(self.stage, Stage::Recording { .. }),
                "Nothing is being recorded",
            ),
            Action::Cancel => (
                match &self.stage {
                    Stage::Selecting | Stage::Starting | Stage::Recording { .. } => true,
                    Stage::Stopping { after, .. } => *after == After::Bundle,
                    Stage::Analysing { cancelled, .. } => !cancelled,
                    Stage::Idle | Stage::Done(_) | Stage::Failed(_) => false,
                },
                "There is nothing to cancel",
            ),
            Action::Dismiss => (
                matches!(self.stage, Stage::Done(_) | Stage::Failed(_)),
                "There is nothing to dismiss",
            ),
            Action::Draw => (
                self.phase() == Phase::Recording && self.can_draw(),
                if self.can_draw() {
                    "Drawing needs a running recording"
                } else {
                    "Meeting recordings have no drawing"
                },
            ),
            Action::ShowKeys => (
                matches!(self.stage, Stage::Recording { .. })
                    && self.can_draw()
                    && self.keys_readable,
                match self.stage {
                    Stage::Recording { .. } if self.can_draw() => {
                        "The keyboard cannot be read, so no keys can be shown"
                    }
                    Stage::Recording { .. } => "Meeting recordings show no keys",
                    _ => "Nothing is being recorded",
                },
            ),
            Action::Rename | Action::Publish | Action::Meeting => match outcome {
                None => (false, "There is no finished recording"),
                Some(outcome) if !outcome.movie_present => {
                    (false, "The recording is no longer where it was saved")
                }
                Some(outcome) if outcome.job_running() => {
                    (false, "Another job is still using the recording")
                }
                Some(outcome) if action == Action::Rename => (
                    outcome.hand_off != HandOff::Taken,
                    "The meeting command has taken the recording",
                ),
                Some(_) if action == Action::Meeting && self.info.tracks.is_empty() => {
                    (false, "The recording has no sound")
                }
                Some(outcome) if action == Action::Meeting => match outcome.hand_off {
                    HandOff::Open => (
                        !self.settings.meeting_command.is_empty(),
                        "No meeting command is set in Settings",
                    ),
                    HandOff::Taken => (false, "The meeting command has taken the recording"),
                    HandOff::Unknown => (
                        false,
                        "The meeting command may already have taken the recording",
                    ),
                },
                Some(_) if action == Action::Publish => (
                    !self.settings.publish_command.is_empty(),
                    "No publish command is set in Settings",
                ),
                Some(_) => (true, ""),
            },
            Action::Copy | Action::Open | Action::OpenFolder => match self.at_hand() {
                None => (false, "There is no finished recording"),
                Some(outcome) => (
                    outcome.movie_present
                        || (action == Action::Copy
                            && !matches!(outcome.copied(), Copied::Movie(_))),
                    "The recording is no longer where it was saved",
                ),
            },
        };
        (!accepted).then_some(otherwise)
    }

    fn action_for(&self, command: &Command) -> Action {
        match command {
            Command::Start(_) => Action::Start,
            Command::Pause => Action::Pause,
            Command::Resume => Action::Resume,
            Command::TogglePause if self.phase() == Phase::Paused => Action::Resume,
            Command::TogglePause => Action::Pause,
            Command::Stop { .. } => Action::Stop,
            Command::Cancel | Command::Discard | Command::SkipBundle => Action::Cancel,
            Command::Dismiss | Command::Expire => Action::Dismiss,
            Command::Draw { .. } => Action::Draw,
            Command::Rename { .. } => Action::Rename,
            Command::ShowKeys { .. } => Action::ShowKeys,
            Command::Publish => Action::Publish,
            Command::Meeting => Action::Meeting,
            Command::Copy => Action::Copy,
            Command::Open => Action::Open,
            Command::OpenFolder => Action::OpenFolder,
        }
    }

    pub fn command(&mut self, command: Command, now: Now) -> Result<Vec<Effect>, String> {
        let action = self.action_for(&command);
        if let Some(refusal) = self.refusal(action) {
            return Err(refusal.to_string());
        }
        let at_ns = now.monotonic_ns;
        Ok(match command {
            Command::Start(request) => self.start(request, now),
            Command::Pause | Command::Resume | Command::TogglePause => self.toggle_pause(at_ns),
            Command::Stop { meeting } => {
                let after = if meeting {
                    After::Meeting
                } else {
                    After::preset(self.info.preset)
                };
                self.finish(after, None, at_ns)
            }
            Command::Discard if !matches!(self.stage, Stage::Recording { .. }) => {
                return Err("The recording was stopped before that, so it is kept".to_string());
            }
            Command::SkipBundle if self.phase() != Phase::Processing => {
                return Err("There is no annotation to skip".to_string());
            }
            Command::Cancel | Command::Discard | Command::SkipBundle => self.cancel(),
            Command::Expire if self.outcome().is_some_and(Outcome::has_open_job) => {
                return Err("A job of the recording is not over".to_string());
            }
            Command::Dismiss | Command::Expire => {
                self.reset();
                vec![Effect::Settle]
            }
            Command::Draw { on } => {
                let on = on.unwrap_or(!self.drawing());
                self.draw(on)
            }
            Command::ShowKeys {
                keys: KeyDisplay::All,
            } => return Err("Typed text can only be chosen when a recording starts".to_string()),
            Command::ShowKeys { keys } if keys == self.info.keys => Vec::new(),
            Command::ShowKeys { keys } => vec![Effect::ShowKeys { keys, at_ns }],
            Command::Rename { title } => {
                let title = naming::safe_title(&title, &self.info.title);
                self.outcome().map_or_else(Vec::new, |outcome| {
                    vec![Effect::Rename {
                        from: outcome.result.recording.clone(),
                        title,
                    }]
                })
            }
            Command::Publish => self.start_job(JobKind::Publish),
            Command::Meeting => self.start_job(JobKind::Meeting),
            Command::Copy => self.at_hand().map_or_else(Vec::new, |outcome| {
                vec![Effect::Copy {
                    what: outcome.copied(),
                    of: outcome.id,
                }]
            }),
            Command::Open => self.at_hand().map_or_else(Vec::new, |outcome| {
                vec![Effect::Open(outcome.result.recording.clone())]
            }),
            Command::OpenFolder => self
                .at_hand()
                .and_then(|outcome| outcome.result.recording.parent())
                .map_or_else(Vec::new, |folder| vec![Effect::Open(folder.to_path_buf())]),
        })
    }

    fn reset(&mut self) {
        if let Stage::Done(outcome) = std::mem::take(&mut self.stage) {
            self.last = Some(outcome);
        }
        self.info = Info::default();
        self.warnings.clear();
        self.notice = None;
    }

    fn start(&mut self, request: StartRequest, now: Now) -> Vec<Effect> {
        // A hand-off that never came about keeps its journal until then.
        let settle = matches!(self.stage, Stage::Done(_)).then_some(Effect::Settle);
        self.reset();
        self.hold_at_start = false;
        self.run += 1;
        let (microphone, desktop_audio) = naming::audio_defaults(request.preset);
        let microphone = request.microphone.unwrap_or(microphone);
        let desktop_audio = request.desktop_audio.unwrap_or(desktop_audio);
        self.info = Info {
            preset: request.preset,
            title: naming::safe_title(
                request.title.as_deref().unwrap_or_default(),
                &naming::default_title(now.local),
            ),
            label: String::new(),
            output: request.output.clone().unwrap_or_default(),
            microphone,
            desktop_audio,
            keys: match request.preset {
                Preset::Meeting => KeyDisplay::Off,
                _ => request.keys.unwrap_or(self.settings.keys),
            },
            created_at_ms: u64::try_from(now.local.timestamp_millis()).unwrap_or_default(),
            tracks: naming::audio_tracks(microphone, desktop_audio),
        };
        self.stage = Stage::Selecting;
        let pick = Effect::Pick(PickRequest {
            id: self.run,
            kind: request.target,
            output: request.output,
        });
        settle.into_iter().chain([pick]).collect()
    }

    fn toggle_pause(&mut self, at_ns: u64) -> Vec<Effect> {
        let Stage::Recording { clock, drawing } = &mut self.stage else {
            return Vec::new();
        };
        if clock.is_paused() {
            clock.resume(at_ns);
            return vec![Effect::Resume { at_ns }];
        }
        clock.pause(at_ns);
        let mut effects = vec![Effect::Pause { at_ns }];
        if std::mem::take(drawing) {
            effects.push(Effect::Draw(false));
        }
        effects
    }

    fn finish(&mut self, after: After, died: Option<String>, at_ns: u64) -> Vec<Effect> {
        let mut clock = self
            .clock()
            .cloned()
            .unwrap_or_else(|| CaptureClock::new(at_ns));
        let elapsed_ms = clock.elapsed_ms(at_ns);
        clock.pause(at_ns);
        self.stage = Stage::Stopping {
            elapsed_ms,
            after,
            died,
        };
        vec![Effect::Finish {
            after,
            at_ns,
            clock,
        }]
    }

    /// Before the movie is finished a cancel deletes it. Afterwards it only
    /// gives up on the bundle, because the recording is already worth more
    /// than the time saved.
    fn cancel(&mut self) -> Vec<Effect> {
        match &mut self.stage {
            Stage::Selecting | Stage::Starting => {
                self.reset();
                vec![Effect::Interrupt]
            }
            Stage::Recording { .. } => {
                self.reset();
                vec![Effect::Discard]
            }
            Stage::Stopping { after, .. } => {
                *after = After::Keep;
                self.warn(BUNDLE_CANCELLED.to_string());
                vec![Effect::SkipBundle]
            }
            Stage::Analysing { cancelled, .. } => {
                *cancelled = true;
                vec![Effect::SkipBundle, Effect::Interrupt]
            }
            Stage::Idle | Stage::Done(_) | Stage::Failed(_) => Vec::new(),
        }
    }

    /// Whether the toolbar, the progress or the finished card is on screen. A
    /// meeting only shows what someone has to know.
    fn toolbar(&self) -> bool {
        let is_meeting = self.info.preset == Preset::Meeting;
        match &self.stage {
            Stage::Idle | Stage::Selecting | Stage::Starting => false,
            Stage::Recording { .. } | Stage::Stopping { .. } | Stage::Analysing { .. } => {
                !is_meeting
            }
            Stage::Done(outcome) => {
                !is_meeting || outcome.hand_off_failed() || !outcome.warnings.is_empty()
            }
            Stage::Failed(_) => true,
        }
    }

    fn drawing(&self) -> bool {
        matches!(self.stage, Stage::Recording { drawing: true, .. })
    }

    fn draw(&mut self, on: bool) -> Vec<Effect> {
        self.set_drawing(on);
        vec![Effect::Draw(on)]
    }

    /// The overlay turned the pen on or off itself. That changes what clients
    /// see and is never sent back to the overlay.
    pub fn set_drawing(&mut self, on: bool) {
        if on && self.refusal(Action::Draw).is_some() {
            return;
        }
        if let Stage::Recording { drawing, .. } = &mut self.stage {
            *drawing = on;
        }
    }

    fn outcome(&self) -> Option<&Outcome> {
        match &self.stage {
            Stage::Done(outcome) => Some(outcome),
            _ => None,
        }
    }

    /// The finished recording on show, or while idle the last one.
    fn at_hand(&self) -> Option<&Outcome> {
        match &self.stage {
            Stage::Done(outcome) => Some(outcome),
            Stage::Idle => self.last.as_deref(),
            _ => None,
        }
    }

    fn at_hand_mut(&mut self) -> Option<&mut Outcome> {
        match &mut self.stage {
            Stage::Done(outcome) => Some(outcome),
            Stage::Idle => self.last.as_deref_mut(),
            _ => None,
        }
    }

    pub fn picked(&mut self, run: Run, picked: Result<Option<Picked>, String>) -> Vec<Effect> {
        if run != self.run || !matches!(self.stage, Stage::Selecting) {
            return Vec::new();
        }
        match picked {
            Ok(Some(picked)) => {
                self.info.label = naming::label(&picked.target);
                self.info.output = picked.target.output.clone();
                self.stage = Stage::Starting;
                vec![Effect::Record(picked)]
            }
            Ok(None) => {
                self.reset();
                Vec::new()
            }
            Err(error) => {
                self.stage = Stage::Failed(error);
                Vec::new()
            }
        }
    }

    /// Whether a recorder that started for `run` is still wanted.
    pub fn awaits_start(&self, run: Run) -> bool {
        run == self.run && matches!(self.stage, Stage::Starting)
    }

    /// The first frame's time, or why there is none.
    pub fn started(&mut self, run: Run, started: Result<u64, String>) -> Vec<Effect> {
        if !self.awaits_start(run) {
            return Vec::new();
        }
        match started {
            Ok(start_ns) => {
                self.stage = Stage::Recording {
                    clock: CaptureClock::new(start_ns),
                    drawing: false,
                };
                let mut effects = Vec::new();
                if self.away() || self.hold_at_start {
                    effects = self.hold(start_ns);
                }
                // After the pause, so nothing is collected before it.
                effects.push(Effect::ShowRecording { start_ns });
                effects
            }
            Err(error) => {
                self.stage = Stage::Failed(error);
                vec![Effect::Settle]
            }
        }
    }

    fn away(&self) -> bool {
        self.locked || self.asleep
    }

    /// Whether the screen is locked. A recording pauses, and only the user
    /// resumes it, after unlocking.
    pub fn set_locked(&mut self, locked: bool, at_ns: u64) -> Vec<Effect> {
        self.locked = locked;
        if locked { self.hold(at_ns) } else { Vec::new() }
    }

    pub fn set_asleep(&mut self, asleep: bool, at_ns: u64) -> Vec<Effect> {
        self.asleep = asleep;
        if asleep { self.hold(at_ns) } else { Vec::new() }
    }

    /// Pauses for the user, who is about to leave or has left.
    pub fn hold(&mut self, at_ns: u64) -> Vec<Effect> {
        match &self.stage {
            Stage::Selecting | Stage::Starting => {
                self.hold_at_start = true;
                Vec::new()
            }
            Stage::Recording { clock, .. } if !clock.is_paused() => {
                self.warn(HELD.to_string());
                self.toggle_pause(at_ns)
            }
            _ => Vec::new(),
        }
    }

    /// The recording cannot go on, although its recorder still runs.
    pub fn abort(&mut self, reason: String) -> Vec<Effect> {
        if !matches!(self.stage, Stage::Recording { .. }) {
            return Vec::new();
        }
        self.stage = Stage::Failed(reason);
        vec![Effect::Discard]
    }

    /// The recorder ended by itself. What it captured is finished as if the
    /// user had stopped.
    pub fn died(&mut self, run: Run, reason: String, at_ns: u64) -> Vec<Effect> {
        if run != self.run || !matches!(self.stage, Stage::Recording { .. }) {
            return Vec::new();
        }
        self.finish(After::preset(self.info.preset), Some(reason), at_ns)
    }

    /// The service is going down. What was recorded is finished; analysing it
    /// is left to the next start.
    pub fn shut_down(&mut self, at_ns: u64) -> Vec<Effect> {
        match self.stage {
            Stage::Selecting | Stage::Starting => self.cancel(),
            Stage::Analysing { .. } => vec![Effect::Interrupt],
            Stage::Recording { .. } => self.finish(After::preset(self.info.preset), None, at_ns),
            Stage::Idle | Stage::Stopping { .. } | Stage::Done(_) | Stage::Failed(_) => Vec::new(),
        }
    }

    /// A recording that was paused all along ends as if it had been
    /// cancelled.
    pub fn nothing_recorded(&mut self, run: Run) {
        if run != self.run || !matches!(self.stage, Stage::Stopping { .. }) {
            return;
        }
        self.reset();
        self.notice = Some(
            "Nothing was kept, because the recording was paused from beginning to end".to_string(),
        );
    }

    /// What was to happen after the movie being finished now.
    pub fn pending(&self) -> Option<After> {
        match &self.stage {
            Stage::Stopping { after, .. } => Some(*after),
            _ => None,
        }
    }

    /// Whether the finished recording is still where the result says.
    pub fn check_movie(&mut self, exists: impl FnOnce(&std::path::Path) -> bool) {
        if let Some(outcome) = self.at_hand_mut()
            && !outcome.job_running()
        {
            outcome.movie_present = exists(&outcome.result.recording);
        }
    }

    pub fn stopped(
        &mut self,
        run: Run,
        stopped: Result<(Movie, PathBuf, u64), String>,
    ) -> Vec<Effect> {
        if run != self.run {
            return Vec::new();
        }
        let Stage::Stopping { after, died, .. } = &self.stage else {
            return Vec::new();
        };
        let after = *after;
        let died = died.clone();
        let (movie, recording, size_bytes) = match stopped {
            Ok(stopped) => stopped,
            Err(error) => {
                self.stage = Stage::Failed(match died {
                    Some(reason) if reason != error => sentences(&[reason, error]),
                    _ => error,
                });
                return vec![Effect::Settle];
            }
        };
        if let Some(reason) = died {
            self.warn(ended_early_because(&reason));
        }
        for warning in movie.warnings.clone() {
            self.warn(warning);
        }
        if movie.unfinished {
            self.warn(UNFINISHED.to_string());
        }
        self.info.tracks = tracks_in(&movie, &self.info.tracks);
        let result = CaptureResult {
            recording,
            size_bytes,
            duration_ms: movie.duration_ms,
            ..CaptureResult::default()
        };
        match after {
            After::Bundle => {
                self.stage = Stage::Analysing {
                    progress: Progress {
                        step: "Reading the recording".to_string(),
                        fraction: None,
                    },
                    cancelled: false,
                    result,
                };
                vec![Effect::Analyse]
            }
            After::Keep => {
                self.done(result);
                vec![Effect::Settle]
            }
            After::Meeting if self.info.tracks.is_empty() => {
                self.warn(NO_SOUND.to_string());
                self.done(result);
                vec![Effect::Settle]
            }
            After::Meeting => {
                self.done(result);
                self.start_job(JobKind::Meeting)
            }
        }
    }

    pub fn progress(&mut self, run: Run, new: Progress) {
        if run != self.run {
            return;
        }
        if let Stage::Analysing {
            progress,
            cancelled: false,
            ..
        } = &mut self.stage
        {
            *progress = new;
        }
    }

    pub fn analysed(&mut self, run: Run, analysed: Result<PipelineOutput, String>) -> Vec<Effect> {
        if run != self.run {
            return Vec::new();
        }
        let Stage::Analysing {
            cancelled, result, ..
        } = &self.stage
        else {
            return Vec::new();
        };
        let (cancelled, mut result) = (*cancelled, result.clone());
        // A bundle that was finished before the cancel arrived is kept: it
        // cost nothing more and is already on disk.
        match analysed {
            Ok(output) => {
                result.bundle = Some(output.bundle.clone());
                for warning in output.warnings {
                    self.warn(warning);
                }
                self.done(result);
                vec![
                    Effect::Settle,
                    Effect::Copy {
                        what: Copied::Bundle(output.bundle),
                        of: self.last_outcome,
                    },
                ]
            }
            Err(error) => {
                self.warn(if cancelled {
                    BUNDLE_CANCELLED.to_string()
                } else {
                    format!("The bundle could not be built: {error}")
                });
                self.done(result);
                vec![Effect::Settle]
            }
        }
    }

    fn done(&mut self, result: CaptureResult) {
        self.last = None;
        self.last_outcome += 1;
        self.stage = Stage::Done(Box::new(Outcome {
            id: self.last_outcome,
            result,
            warnings: std::mem::take(&mut self.warnings),
            movie_present: true,
            hand_off: HandOff::Open,
            job: None,
        }));
    }

    fn start_job(&mut self, kind: JobKind) -> Vec<Effect> {
        let info = self.info.clone();
        let Stage::Done(outcome) = &mut self.stage else {
            return Vec::new();
        };
        self.last_job += 1;
        let id = self.last_job;
        outcome.job = Some((
            id,
            Job {
                kind,
                phase: JobPhase::Running,
                output: None,
                error: None,
            },
        ));
        vec![Effect::Job {
            id,
            kind,
            context: job_context(&info, &outcome.result),
        }]
    }

    /// `movie_present` is whether the recording is still at its (possibly
    /// new) path.
    pub fn job_finished(
        &mut self,
        id: JobId,
        finished: Result<JobOutput, Failure>,
        movie_present: bool,
    ) -> Vec<Effect> {
        // A dismissed one is still told where its recording went.
        let outcome = self.find(|outcome| outcome.runs(id));
        let of = outcome.as_ref().map_or(0, |outcome| outcome.id);
        let url = finished.as_ref().ok().and_then(|output| output.url.clone());
        if let Some(outcome) = outcome {
            outcome.movie_present = movie_present;
            if let Some((_, job)) = &mut outcome.job {
                match finished {
                    Ok(output) => {
                        job.phase = JobPhase::Done;
                        job.output = output.output;
                        if job.kind == JobKind::Meeting {
                            outcome.hand_off = HandOff::Taken;
                        }
                        if let Some(recording) = output.recording {
                            outcome.result.recording = recording;
                        }
                        if output.url.is_some() {
                            outcome.result.url = output.url;
                            outcome.result.copied = false;
                        }
                    }
                    Err(Failure { message, uncertain }) => {
                        job.phase = JobPhase::Error;
                        job.error = Some(if uncertain && job.kind == JobKind::Meeting {
                            outcome.hand_off = HandOff::Unknown;
                            sentences(&[&*message, "It may have taken the recording already"])
                        } else {
                            message
                        });
                    }
                }
            }
        }
        url.map_or_else(Vec::new, |url| {
            vec![Effect::Copy {
                what: Copied::Link(url),
                of,
            }]
        })
    }

    /// A finished recording, on show or dismissed last.
    fn find(&mut self, wanted: impl Fn(&Outcome) -> bool) -> Option<&mut Outcome> {
        let on_show = match &mut self.stage {
            Stage::Done(outcome) => Some(outcome),
            _ => None,
        };
        let known = on_show.into_iter().chain(&mut self.last);
        known
            .map(|outcome| &mut **outcome)
            .find(|outcome| wanted(outcome))
    }

    pub fn is_on_show(&self, id: OutcomeId) -> bool {
        self.outcome().is_some_and(|outcome| outcome.id == id)
    }

    pub fn copied(&mut self, of: OutcomeId, copied: Result<(), String>) {
        let Some(outcome) = self.find(|outcome| outcome.id == of) else {
            return;
        };
        outcome.result.copied = copied.is_ok();
        outcome
            .warnings
            .retain(|warning| !warning.starts_with(CLIPBOARD_FAILED));
        if let Err(error) = copied {
            let warning = format!("{CLIPBOARD_FAILED}: {error}");
            outcome.warnings.push(warning);
        }
    }

    pub fn renamed(&mut self, recording: PathBuf) {
        self.info.title = naming::title_of(&recording);
        if let Stage::Done(outcome) = &mut self.stage {
            outcome.result.recording = recording;
        }
    }

    /// A recording that could not be recovered; shown if nothing else is.
    pub fn recovery_failed(&mut self, error: String) {
        if matches!(self.stage, Stage::Idle) {
            self.run += 1;
            self.stage = Stage::Failed(error);
        }
    }

    /// Shows a recovered recording if nothing else is going on. Its text is
    /// not copied by itself: nobody just asked for it.
    pub fn recovered(&mut self, recovered: Recovered) -> Vec<Effect> {
        if matches!(self.stage, Stage::Idle) {
            self.reset();
            self.run += 1;
            self.info = recovered.info;
            self.warnings.extend(recovered.result.warning.clone());
            self.done(recovered.result);
            if let Stage::Done(outcome) = &mut self.stage
                && recovered.maybe_handed_off
            {
                outcome.hand_off = HandOff::Unknown;
            }
            if recovered.meeting {
                return self.start_job(JobKind::Meeting);
            }
            return Vec::new();
        }
        if !recovered.meeting {
            return Vec::new();
        }
        self.last_job += 1;
        vec![Effect::Job {
            id: self.last_job,
            kind: JobKind::Meeting,
            context: job_context(&recovered.info, &recovered.result),
        }]
    }

    fn defaults(&self) -> Defaults {
        let audio = |preset| {
            let (microphone, desktop_audio) = naming::audio_defaults(preset);
            AudioDefaults {
                microphone,
                desktop_audio,
            }
        };
        Defaults {
            annotate: audio(Preset::Annotate),
            record: audio(Preset::Record),
            meeting: audio(Preset::Meeting),
            keys: self.settings.keys,
        }
    }

    pub fn state(&self, now_ns: u64) -> State {
        let mut state = State {
            phase: self.phase(),
            preset: self.info.preset,
            title: self.info.title.clone(),
            label: self.info.label.clone(),
            output: self.info.output.clone(),
            microphone: self.info.microphone,
            desktop_audio: self.info.desktop_audio,
            keys: self.info.keys,
            drawing: self.drawing(),
            toolbar: self.toolbar(),
            run: self.run,
            actions: self.actions(),
            defaults: self.defaults(),
            ..State::default()
        };
        match &self.stage {
            Stage::Idle => {
                state.error = self.notice.clone();
                state.last = self.last.as_deref().map(Outcome::shown);
            }
            Stage::Selecting | Stage::Starting => {}
            Stage::Recording { clock, .. } => state.elapsed_ms = clock.elapsed_ms(now_ns),
            Stage::Stopping { elapsed_ms, .. } => {
                state.elapsed_ms = *elapsed_ms;
                state.progress = Some(Progress {
                    step: "Saving the recording".to_string(),
                    fraction: None,
                });
            }
            Stage::Analysing {
                progress, result, ..
            } => {
                state.elapsed_ms = result.duration_ms;
                state.progress = Some(progress.clone());
            }
            Stage::Done(outcome) => {
                state.elapsed_ms = outcome.result.duration_ms;
                state.result = Some(outcome.shown());
                state.job = outcome.job.as_ref().map(|(_, job)| job.clone());
            }
            Stage::Failed(error) => state.error = Some(error.clone()),
        }
        state
    }
}

/// The recorder reports an early end twice, as it happens and with the movie.
/// Saying it the same way both times shows it once.
pub fn ended_early_because(reason: &str) -> String {
    format!("The recording ended early: {reason}")
}

pub const UNFINISHED: &str = "The movie plays, but there was no room to finish it. \
                              That is done at a later start of the service";
pub const NO_SOUND: &str =
    "The recording has no sound, so it was not handed to the meeting command";
const HELD: &str = "It was paused when the session locked or went to sleep";
const CLIPBOARD_FAILED: &str = "The clipboard was not set";
const BUNDLE_CANCELLED: &str = "The bundle was not built because it was cancelled";

/// The sound a movie really has, of what it was to have.
pub fn tracks_in(movie: &Movie, wanted: &[AudioTrack]) -> Vec<AudioTrack> {
    if movie.silent {
        return Vec::new();
    }
    wanted.to_vec()
}

fn job_context(info: &Info, result: &CaptureResult) -> JobContext {
    JobContext {
        recording: result.recording.clone(),
        bundle: result.bundle.clone(),
        title: info.title.clone(),
        started_at_ms: info.created_at_ms,
        duration_ms: result.duration_ms,
        tracks: info.tracks.clone(),
    }
}

/// Joins messages into one line that reads as sentences.
pub fn sentences<S: AsRef<str>>(parts: &[S]) -> String {
    let mut line = String::new();
    for part in parts {
        let part = part.as_ref().trim();
        if part.is_empty() {
            continue;
        }
        if !line.is_empty() {
            if !line.ends_with(['.', '!', '?']) {
                line.push('.');
            }
            line.push(' ');
        }
        line.push_str(part);
    }
    line
}

#[cfg(test)]
#[path = "machine_tests.rs"]
mod tests;
