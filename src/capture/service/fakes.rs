//! Stand-ins for the other capture parts. The recorder writes a small text
//! file as its movie, so tests see on disk what happened to it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::ServiceHandle;
use super::ports::*;
use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::input::LiveFeed;
use crate::capture::model::{Event, Rect, Session, Stroke, StrokePoint, Target, TargetMode};
use crate::capture::protocol::{ExportFormat, Phase, Progress, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Act {
    #[default]
    Succeed,
    Fail,
    /// Go on until cancelled.
    Hang,
    Panic,
    /// Never return, whatever is cancelled.
    Stall,
}

#[derive(Default)]
pub struct Script {
    pub pick: Act,
    pub pick_takes: Duration,
    pub pick_nothing: bool,
    pub start: Act,
    pub start_takes: Duration,
    pub dies_at_once: bool,
    pub stop: Act,
    pub recover: Act,
    /// The movie plays but cannot be finished.
    pub no_room: bool,
    /// A failed repair is worth another try.
    pub recovers_later: bool,
    pub discard: Act,
    /// How long everything that may block does.
    pub blocks: Duration,
    /// Ink the overlay hands over from after the stop.
    pub late_ink: bool,
    pub overlay_shows: Act,
    pub input_stop: Act,
    /// Whether the text was copied when the overlay was told of the ending.
    pub ending_copied: Option<bool>,
    /// How long the engine itself is held up by a resume.
    pub resume_takes: Duration,
    /// The time the recorder was told to stop at.
    pub stopped_at: Option<u64>,
    pub overlay: Act,
    /// How long the overlay takes to open.
    pub overlay_opens_in: Duration,
    /// Whether the collector can say what it has so far. The real one cannot
    /// yet.
    pub saves_input: bool,
    pub input: Act,
    pub pipeline: Act,
    /// Whether an earlier process had published the bundle.
    pub bundle_finished: bool,
    pub export: Act,
    pub copy: Act,
    pub copy_takes: Duration,
    /// What was asked of the parts, in order.
    pub calls: Vec<String>,
    pub session: Option<Session>,
    pub had_provider: bool,
    pub clipboard: String,
    pub on_death: Option<OnDeath>,
    pub overlay_handle: Option<ServiceHandle>,
    pub phases: Vec<Phase>,
}

#[derive(Clone, Default)]
pub struct Fakes(Arc<Mutex<Script>>);

impl Fakes {
    pub fn script(&self) -> MutexGuard<'_, Script> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn block(&self) {
        let blocks = self.script().blocks;
        std::thread::sleep(blocks);
    }

    fn call(&self, what: impl Into<String>) {
        self.script().calls.push(what.into());
    }

    pub fn called(&self, what: &str) -> bool {
        self.script().calls.iter().any(|call| call == what)
    }

    pub fn parts(&self) -> Parts {
        let part = Arc::new(self.clone());
        Parts {
            picker: part.clone(),
            recorder: part.clone(),
            input: part.clone(),
            overlay: part.clone(),
            pipeline: part.clone(),
            exporter: part.clone(),
            desktop: part,
        }
    }
}

fn act(act: Act, what: &str, cancel: Option<&CancellationToken>) -> Result<(), String> {
    match act {
        Act::Succeed => Ok(()),
        Act::Fail => Err(format!("The {what} failed")),
        Act::Panic => panic!("the {what} panicked on purpose"),
        Act::Stall => loop {
            std::thread::park();
        },
        Act::Hang => {
            while cancel.is_some_and(|cancel| !cancel.is_cancelled()) {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(format!("The {what} was cancelled"))
        }
    }
}

pub fn stroke() -> Stroke {
    stroke_until(1)
}

fn stroke_until(t1: u64) -> Stroke {
    let point = |t| StrokePoint { t, x: 0.5, y: 0.5 };
    Stroke {
        t0: 0,
        t1,
        tool: Default::default(),
        color: Default::default(),
        pin: None,
        points: vec![point(0), point(t1)],
    }
}

fn collected() -> Collected {
    Collected {
        events: vec![Event::Keys {
            t: 0,
            t1: 1,
            text: "Ctrl+K".into(),
        }],
        ..Collected::default()
    }
}

impl Picker for Fakes {
    fn pick(
        &self,
        _request: &PickRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<Picked>, String> {
        let (how, nothing, takes) = {
            let script = self.script();
            (script.pick, script.pick_nothing, script.pick_takes)
        };
        std::thread::sleep(takes);
        act(how, "picker", Some(cancel))?;
        let frame = Rect {
            width: 1280.0,
            height: 720.0,
            ..Rect::default()
        };
        Ok((!nothing).then(|| Picked {
            target: Target {
                mode: TargetMode::Region,
                output: "DP-1".into(),
                frame,
                scale: 1.0,
                ..Target::default()
            },
            output: frame,
        }))
    }
}

struct FakeRecording {
    fakes: Fakes,
    spec: RecordingSpec,
    start_ns: u64,
    /// Paused since the first picture.
    empty: bool,
}

impl Recorder for Fakes {
    fn start(
        &self,
        spec: &RecordingSpec,
        on_death: OnDeath,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Recording>, String> {
        let (how, takes) = {
            let script = self.script();
            (script.start, script.start_takes)
        };
        self.call("starting");
        std::thread::sleep(takes);
        act(how, "recorder", Some(cancel))?;
        std::fs::write(&spec.movie, "frames").map_err(|error| error.to_string())?;
        if self.script().dies_at_once {
            on_death("The window was closed".into());
        } else {
            self.script().on_death = Some(on_death);
        }
        self.call("start");
        Ok(Box::new(FakeRecording {
            fakes: self.clone(),
            spec: spec.clone(),
            start_ns: monotonic_ns(),
            empty: false,
        }))
    }

    fn recover(&self, spec: &RecordingSpec) -> Result<Movie, Unrecovered> {
        let (how, useless) = {
            let script = self.script();
            (script.recover, !script.recovers_later)
        };
        self.call("recovering");
        act(how, "repair", None)
            .and_then(|()| append(&spec.movie, " repaired"))
            .map_err(|message| Unrecovered { message, useless })?;
        self.call("recover");
        Ok(Movie {
            duration_ms: 3000,
            narrated: spec.narration.is_some(),
            unfinished: self.script().no_room,
            warnings: Vec::new(),
        })
    }
}

fn append(path: &Path, text: &str) -> Result<(), String> {
    let mut content = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    content.push_str(text);
    std::fs::write(path, content).map_err(|error| error.to_string())
}

impl Recording for FakeRecording {
    fn start_ns(&self) -> u64 {
        self.start_ns
    }

    fn begin(&mut self) {
        self.fakes.call("begin");
    }

    fn pause(&mut self, at_ns: u64) {
        self.empty |= at_ns <= self.start_ns;
        self.fakes.call("pause");
    }

    fn resume(&mut self, _at_ns: u64) {
        self.empty = false;
        self.fakes.call("resume");
        let takes = self.fakes.script().resume_takes;
        std::thread::sleep(takes);
    }

    fn stop(self: Box<Self>, at_ns: u64) -> Result<Movie, String> {
        self.fakes.call("stop");
        self.fakes.script().stopped_at = Some(at_ns);
        self.fakes.block();
        if self.empty {
            std::fs::remove_file(&self.spec.movie).map_err(|error| error.to_string())?;
            return Err("nothing was recorded: there was no picture to keep".into());
        }
        let how = self.fakes.script().stop;
        act(how, "encoder", None)?;
        append(&self.spec.movie, " finished")?;
        Ok(Movie {
            duration_ms: 3000,
            narrated: self.spec.narration.is_some(),
            unfinished: self.fakes.script().no_room,
            warnings: Vec::new(),
        })
    }

    fn discard(self: Box<Self>) {
        self.fakes.call("discard");
        let how = self.fakes.script().discard;
        let _ = act(how, "discard", None);
        let _ = std::fs::remove_file(&self.spec.movie);
    }
}

impl Input for Fakes {
    fn start(&self, _setup: InputSetup) -> Result<Box<dyn Collecting>, String> {
        self.block();
        let how = self.script().input;
        act(how, "input", None)?;
        self.call("input");
        Ok(Box::new(self.clone()))
    }
}

impl Collecting for Fakes {
    fn feed(&self) -> LiveFeed {
        LiveFeed::default()
    }

    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }

    fn pause(&self) {
        self.call("input pause");
    }

    fn resume(&self) {
        self.call("input resume");
    }

    fn set_drawing(&self, on: bool) {
        self.call(format!("input drawing {on}"));
    }

    fn so_far(&self, _clock: &CaptureClock) -> Option<Collected> {
        self.script().saves_input.then(collected)
    }

    fn stop(self: Box<Self>, _clock: &CaptureClock) -> Collected {
        self.block();
        let how = self.script().input_stop;
        act(how, "input", None).expect("the input stops");
        collected()
    }
}

impl Overlay for Fakes {
    fn clear(&self) {
        self.block();
        self.call("clear screen");
    }

    fn show(&self, _setup: OverlaySetup, service: ServiceHandle) -> Result<(), String> {
        let how = self.script().overlay;
        act(how, "overlay", None)?;
        self.call("opening");
        let how = self.script().overlay_shows;
        act(how, "overlay", None)?;
        self.block();
        let opens_in = self.script().overlay_opens_in;
        std::thread::sleep(opens_in);
        self.script().overlay_handle = Some(service);
        self.call("show");
        Ok(())
    }

    fn state(&self, state: &State) {
        let mut script = self.script();
        script.phases.push(state.phase);
        if script.ending_copied.is_none()
            && let Some(result) = &state.result
        {
            script.ending_copied = Some(result.copied);
        }
    }

    fn draw(&self, on: bool) {
        self.call(format!("draw {on}"));
    }

    fn pause(&self, _at_ns: u64) {
        let shown = self.script().phases.last().copied();
        self.call(format!("overlay pause, showing {shown:?}"));
    }

    fn resume(&self, _at_ns: u64) {
        let shown = self.script().phases.last().copied();
        self.call(format!("overlay resume, showing {shown:?}"));
    }

    fn finish(&self) -> Option<Vec<Stroke>> {
        self.call("finish");
        self.block();
        let mut strokes = vec![stroke()];
        if self.script().late_ink {
            // One that went on after the stop, and one from after it.
            let hour = 60 * 60 * 1000;
            strokes.push(stroke_until(hour));
            let mut late = stroke();
            (late.t0, late.t1) = (hour, hour);
            late.points.iter_mut().for_each(|point| point.t = hour);
            strokes.push(late);
        }
        Some(strokes)
    }
}

impl Pipeline for Fakes {
    fn allocate(&self, created_at_ms: u64) -> Result<PathBuf, String> {
        self.call("allocate");
        Ok(format!("/captures/{created_at_ms}.capture").into())
    }

    fn clear_unfinished(&self, _folder: &Path) {
        self.call("clear");
    }

    fn finished(&self, folder: &Path) -> Option<PipelineOutput> {
        self.script().bundle_finished.then(|| PipelineOutput {
            bundle: folder.to_path_buf(),
            clipboard: "finished before".into(),
            warnings: Vec::new(),
        })
    }

    fn run(
        &self,
        input: PipelineInput,
        progress: &(dyn Fn(Progress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<PipelineOutput, String> {
        progress(Progress {
            step: "Transcribing".into(),
            fraction: Some(0.5),
        });
        let how = {
            let mut script = self.script();
            script.session = Some(input.session);
            script.had_provider = input.provider.is_ok();
            script.pipeline
        };
        act(how, "bundle", Some(cancel))?;
        self.call("pipeline");
        Ok(PipelineOutput {
            bundle: input.bundle,
            clipboard: "summary".into(),
            warnings: Vec::new(),
        })
    }
}

impl Exporter for Fakes {
    fn export(
        &self,
        _movie: &Path,
        output: &Path,
        _format: ExportFormat,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let how = self.script().export;
        act(how, "export", Some(cancel))?;
        std::fs::write(output, "gif").map_err(|error| error.to_string())
    }
}

impl Desktop for Fakes {
    fn copy(&self, text: &str) -> Result<(), String> {
        self.block();
        let (how, takes) = {
            let script = self.script();
            (script.copy, script.copy_takes)
        };
        std::thread::sleep(takes);
        act(how, "copy", None)?;
        self.script().clipboard = text.to_string();
        Ok(())
    }

    fn open(&self, path: &Path) -> Result<(), String> {
        self.call(format!("open {}", path.display()));
        Ok(())
    }
}

/// A folder in memory where there is one. Hand-offs wait for the disk, which
/// takes longer than any test waits when the machine is building.
pub fn quick_dir() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempfile::tempdir())
        .unwrap()
}
