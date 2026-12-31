//! What the service needs from the rest of capture. The recorder, input,
//! overlay, picker and bundle parts are adapted to these traits; tests use
//! fakes.
//!
//! Errors are sentences to show the user. Every `at_ns` and `start_ns` is
//! `CLOCK_MONOTONIC`, and all parts get the same values, so their
//! [`CaptureClock`]s agree.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::naming::AudioTrack;
use super::{ServiceHandle, Watchdog};
use crate::capture::analysis::INK_HOLD_MS;
use crate::capture::clock::CaptureClock;
use crate::capture::drawing_keys::DrawingKeys;
use crate::capture::input::{Cutoff, KeyGate, LiveFeed, Readable};
use crate::capture::model::{CursorSample, Event, Rect, Session, Stroke, Target, WindowSnapshot};
use crate::capture::protocol::{KeyDisplay, Preset, Progress, State, TargetKind};
use crate::utils::Config;

/// Everything the service is built from.
#[derive(Clone)]
pub struct Parts {
    pub picker: Arc<dyn Picker>,
    pub recorder: Arc<dyn Recorder>,
    pub input: Arc<dyn Input>,
    pub overlay: Arc<dyn Overlay>,
    pub pipeline: Arc<dyn Pipeline>,
    pub desktop: Arc<dyn Desktop>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickRequest {
    /// Counts up with every start, so that a late request is known for one.
    pub id: u64,
    pub kind: TargetKind,
    /// The output to pick on, or the focused one.
    pub output: Option<String>,
}

/// What was chosen, and the whole output it is on in niri's global logical
/// coordinates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picked {
    pub target: Target,
    pub output: Rect,
}

pub trait Picker: Send + Sync {
    /// Blocks until something is chosen. `Ok(None)` when the user backs out
    /// or `cancel` fires. A monitor needs no picking: answer with the output.
    fn pick(
        &self,
        request: &PickRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<Picked>, String>;
}

/// One recording, fixed before its first frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordingSpec {
    pub id: String,
    pub created_at_ms: u64,
    pub preset: Preset,
    pub title: String,
    pub target: Target,
    /// The whole output the target is on, in global logical coordinates.
    pub output: Rect,
    /// Where the finished movie must be. Write there from the start, in a
    /// form [`Recorder::recover`] can repair.
    pub movie: PathBuf,
    /// Where to write 16 kHz mono narration, when it will be transcribed.
    pub narration: Option<PathBuf>,
    pub microphone: bool,
    pub desktop_audio: bool,
    pub tracks: Vec<AudioTrack>,
    pub keys: KeyDisplay,
    /// How long finished ink stays before it fades.
    #[serde(default = "usual_ink_hold_ms")]
    pub ink_hold_ms: u64,
    pub fps: u32,
}

/// For a recording that an earlier version began.
fn usual_ink_hold_ms() -> u64 {
    INK_HOLD_MS
}

/// A finished recording.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Movie {
    pub duration_ms: u64,
    /// Whether [`RecordingSpec::narration`] was written and has sound.
    pub narrated: bool,
    /// It plays, but there was no room to finish it. [`Recorder::recover`]
    /// does so later.
    #[serde(default)]
    pub unfinished: bool,
    /// It has no sound, asked for or not: no source worked, or it ended before
    /// there was any. A quiet room is sound.
    #[serde(default)]
    pub silent: bool,
    /// What was left out, such as a microphone that went away, and why it
    /// ended before it was asked to.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Called at most once, when a recording ends without being asked to.
pub type OnDeath = Box<dyn FnOnce(String) + Send>;

pub trait Recorder: Send + Sync {
    /// Blocks until the first frame is captured. When `cancel` fires first,
    /// stop, remove the movie and return any error.
    fn start(
        &self,
        spec: &RecordingSpec,
        on_death: OnDeath,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Recording>, String>;

    /// Makes the movie of a recording that a crash cut short playable, in
    /// place.
    fn recover(&self, spec: &RecordingSpec) -> Result<Movie, Unrecovered>;
}

/// Why a movie could not be made playable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unrecovered {
    pub message: String,
    /// There is nothing in it that another try could save.
    pub useless: bool,
}

pub trait Recording: Send {
    /// When the first frame was captured; capture time counts from it.
    fn start_ns(&self) -> u64;
    /// Starts writing. Until this, pictures are only held in memory, and those
    /// inside a pause that began by now are dropped. Called once, soon.
    fn begin(&mut self);
    fn pause(&mut self, at_ns: u64);
    fn resume(&mut self, at_ns: u64);
    /// Finishes the movie. Also called after [`OnDeath`], to keep what there
    /// is. A recording that was paused all along is an error and leaves no
    /// files.
    /// Nothing from after `at_ns` belongs in it, which may be a while ago.
    fn stop(self: Box<Self>, at_ns: u64) -> Result<Movie, String>;
    /// Stops and deletes the movie and the narration.
    fn discard(self: Box<Self>);
}

#[derive(Clone, Debug)]
pub struct InputSetup {
    pub target: Target,
    pub keys: KeyDisplay,
    pub draw_key: String,
}

/// What the input collector knows. Strokes come from the overlay. It can hold
/// typed text, so it has no `Debug`.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Collected {
    pub events: Vec<Event>,
    pub cursor: Vec<CursorSample>,
    pub windows: Vec<WindowSnapshot>,
}

pub trait Input: Send + Sync {
    /// Starts paused: nothing is kept or shown before the first `resume`.
    fn start(&self, setup: InputSetup) -> Result<Box<dyn Collecting>, String>;
}

/// The collector's calls come from one thread, in order. Only its [`Cutoff`]
/// and its [`Switches`] are used from others.
pub trait Collecting: Send {
    /// What the overlay shows as it happens.
    fn feed(&self) -> LiveFeed;
    /// What this recording goes without at this moment. Asked at the start and
    /// again before the stop.
    fn warnings(&self) -> Vec<String>;
    /// Closes the input at once, from any thread and without waiting. Every
    /// close is followed by [`Collecting::pause_at`] with its time.
    fn cutoff(&self) -> Cutoff;
    /// As of `at_ns`, a moment ago; what came after it is taken back.
    fn pause_at(&self, at_ns: u64);
    /// False when a later close has yet to be followed by its pause, so
    /// nothing is read still.
    fn resume(&self) -> bool;
    /// Used from any thread and without waiting for these calls.
    fn switches(&self) -> Arc<dyn Switches>;
    /// Whether shortcuts could be shown, looked at from any thread.
    fn readable(&self) -> Readable;
    /// Everything so far but the last moments, saved now and then so a crash
    /// does not lose it.
    fn so_far(&self, clock: &CaptureClock) -> Collected;
    fn stop(self: Box<Self>, clock: &CaptureClock) -> Collected;
}

/// What changes about the input while it is read. Each takes effect before it
/// returns, and counts from `at_ns`.
pub trait Switches: Send + Sync {
    fn set_drawing(&self, on: bool, at_ns: u64);
    /// Whether buttons and wheel are the overlay's and not the app's. Keys are
    /// still read.
    fn set_pointer_taken(&self, taken: bool, at_ns: u64);
    /// Shuts the shown keys the moment a change is asked for.
    fn key_gate(&self) -> KeyGate;
    /// Shows other keys. One that is down or still waits to be shown belongs to
    /// neither side. After an error nothing has changed.
    fn show_keys(&self, keys: KeyDisplay, at_ns: u64) -> Result<(), String>;
}

#[derive(Clone)]
pub struct OverlaySetup {
    pub clock: CaptureClock,
    pub preset: Preset,
    pub target: Target,
    /// The whole output the target is on, in global logical coordinates.
    pub output: Rect,
    pub keys: KeyDisplay,
    /// Whether the pen is offered.
    pub can_draw: bool,
    pub ink_hold_ms: u64,
    pub drawing_keys: DrawingKeys,
    /// The draw key's name in the settings.
    pub draw_key: String,
    /// Pointer, buttons, draw key and shown keys. Silent for a meeting.
    pub feed: LiveFeed,
}

/// The on-screen parts during a recording. All calls come from one thread, in
/// order, which nothing else waits for. None may wait on the user.
pub trait Overlay: Send + Sync {
    /// Given once, before anything else. A part that gives up on an answer has
    /// to keep it watched until it comes, because a UI that never answers can
    /// only be started again.
    fn watched_by(&self, _watchdog: Watchdog) {}
    /// Takes what the last recording left on screen away, such as "Saved",
    /// and waits until it is gone. Called before the next one's first picture.
    fn clear(&self);
    /// Opens the overlay and waits until it is on screen. After an error it
    /// must not appear later. Report finished strokes through
    /// [`ServiceHandle::strokes`] and the capsule's buttons through
    /// [`ServiceHandle::send`].
    fn show(&self, setup: OverlaySetup, service: ServiceHandle) -> Result<(), String>;
    /// The same state every client gets, for the capsule. An ending is shown
    /// even if the overlay never opened.
    fn state(&self, state: &State);
    /// Turns the pen on or off because a client asked, or because a pause
    /// puts it down. Never repeats what the overlay reported itself: `true`
    /// after a held draw key was let go would leave the pen on.
    fn draw(&self, on: bool);
    /// This and `resume` come before the state that follows from them. A
    /// recording that begins in a locked session is paused before `show`.
    fn pause(&self, at_ns: u64);
    fn resume(&self, at_ns: u64);
    /// Closes the overlay and returns every stroke; `None` if it is gone.
    fn finish(&self) -> Option<Vec<Stroke>>;
}

pub struct PipelineInput {
    pub session: Session,
    pub ink_hold_ms: u64,
    /// The folder from [`Pipeline::allocate`]. It may be gone, or hold what an
    /// interrupted attempt left.
    pub bundle: PathBuf,
    /// Link or copy it into the bundle; it stays where it is.
    pub movie: PathBuf,
    /// Copy it into the bundle; the service deletes the original.
    pub narration: Option<PathBuf>,
    /// The provider to transcribe with, or why there is none. The service
    /// already warns about the latter.
    pub provider: Result<Config, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PipelineOutput {
    pub bundle: PathBuf,
    pub warnings: Vec<String>,
}

pub trait Pipeline: Send + Sync {
    /// Makes the folder for a new bundle. The service notes it before it
    /// builds anything, so that a recovery cannot publish a second one.
    fn allocate(&self, created_at_ms: u64) -> Result<PathBuf, String>;

    /// Deletes `folder` unless the bundle in it was finished.
    fn clear_unfinished(&self, folder: &Path);

    /// The bundle in `folder`, if it was finished.
    fn finished(&self, folder: &Path) -> Option<PipelineOutput>;

    /// What to copy for the finished bundle in `folder`.
    fn clip(&self, folder: &Path) -> Result<Clip, String>;

    /// Builds the bundle. When `cancel` fires, remove what was written and
    /// return any error.
    fn run(
        &self,
        input: PipelineInput,
        progress: &(dyn Fn(Progress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<PipelineOutput, String>;
}

/// One offer on the clipboard. It can hold shown keys, so it has no `Debug`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Clip {
    pub text: String,
    /// What a program that takes files gets instead of the text.
    pub files: Vec<PathBuf>,
}

/// The clipboard and the default apps.
pub trait Desktop: Send + Sync {
    /// Returns once it is on the clipboard, which it is not after an error.
    /// Takes no longer than [`super::desktop::COPY_LIMIT`].
    fn copy(&self, clip: Clip) -> Result<(), String>;
    fn open(&self, path: &Path) -> Result<(), String>;
}
