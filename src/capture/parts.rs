//! The recorder, the bundle builder and the exporter as the service's parts.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use super::bundle::{self, Library, Narrator};
use super::model::Frame;
use super::protocol::{ExportFormat, Progress};
use super::recorder::{self, Event, Options, Outputs};
use super::service::ports::{
    Exporter, Movie, OnDeath, Pipeline, PipelineInput, PipelineOutput, Recorder, Recording,
    RecordingSpec,
};
use crate::audio::WhisperClient;

/// The encoder is open by then, so only a stuck compositor takes this long.
const FIRST_PICTURE_LIMIT: Duration = Duration::from_secs(10);
const CANCEL_POLL: Duration = Duration::from_millis(30);

/// An error as one sentence to show.
fn sentence(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// Reads movies for bundles and for the commands agents use.
#[derive(Clone, Copy, Debug, Default)]
pub struct MovieFiles;

impl bundle::Movie for MovieFiles {
    fn frames_at(&self, movie: &Path, times_ms: &[u64], max_edge: u32) -> Result<Vec<Frame>> {
        recorder::frames_at(movie, times_ms, max_edge)
    }

    fn probe(&self, movie: &Path) -> Result<bundle::MovieInfo> {
        let info = recorder::probe(movie)?;
        Ok(bundle::MovieInfo {
            width: info.width,
            height: info.height,
            duration_ms: info.duration_ms,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ScreenRecorder;

struct ScreenRecording {
    recorder: recorder::Recorder,
    start_ns: u64,
    movie: PathBuf,
    narration: Option<PathBuf>,
    warnings: Arc<Mutex<Vec<String>>>,
}

/// Waits for the first picture. `Err` when there will be none.
fn first_picture(
    events: &Receiver<Event>,
    warnings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<u64, String> {
    let deadline = Instant::now() + FIRST_PICTURE_LIMIT;
    loop {
        if cancel.is_cancelled() {
            return Err("the recording was cancelled".into());
        }
        match events.recv_timeout(CANCEL_POLL) {
            Ok(Event::Started { start_ns }) => return Ok(start_ns),
            Ok(Event::Warning(warning)) => warnings.push(warning),
            Ok(Event::Failed(why)) => return Err(why),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(RecvTimeoutError::Timeout) => {
                return Err("the screen gave no picture to record".into());
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("the recorder stopped before it started".into());
            }
        }
    }
}

impl Recorder for ScreenRecorder {
    fn start(
        &self,
        spec: &RecordingSpec,
        on_death: OnDeath,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Recording>, String> {
        let options = Options {
            fps: spec.fps,
            microphone: spec.microphone,
            desktop_audio: spec.desktop_audio,
            ..Options::default()
        };
        let outputs = Outputs {
            movie: spec.movie.clone(),
            narration: spec.narration.clone(),
        };
        let (recorder, events) =
            recorder::Recorder::start(&spec.target, &options, outputs).map_err(sentence)?;
        let mut early = Vec::new();
        let start_ns = match first_picture(&events, &mut early, cancel) {
            Ok(start_ns) => start_ns,
            Err(why) => {
                if let Err(error) = recorder.cancel() {
                    tracing::warn!("a recording that did not start left files: {error:#}");
                }
                return Err(why);
            }
        };
        let warnings = Arc::new(Mutex::new(early));
        std::thread::Builder::new()
            .name("capture-events".into())
            .spawn({
                let warnings = Arc::clone(&warnings);
                move || watch(&events, &warnings, on_death)
            })
            .map_err(|error| format!("the recording could not be watched: {error}"))?;
        Ok(Box::new(ScreenRecording {
            recorder,
            start_ns,
            movie: spec.movie.clone(),
            narration: spec.narration.clone(),
            warnings,
        }))
    }

    fn recover(&self, spec: &RecordingSpec) -> Result<Movie, String> {
        recovered(&spec.movie, spec.narration.as_deref())
    }
}

/// Repairs a movie that was not finished.
fn recovered(movie: &Path, narration: Option<&Path>) -> Result<Movie, String> {
    let info = recorder::recover(movie).map_err(sentence)?;
    let narrated = narration
        .and_then(|path| path.metadata().ok())
        .is_some_and(|file| file.len() > WAV_HEADER);
    Ok(Movie {
        duration_ms: info.duration_ms,
        narrated,
        warning: None,
    })
}

/// A WAV file no longer than its header has no sound in it.
const WAV_HEADER: u64 = 44;

/// Collects warnings and reports an ending nobody asked for, until the
/// recorder is gone.
fn watch(events: &Receiver<Event>, warnings: &Mutex<Vec<String>>, on_death: OnDeath) {
    let mut on_death = Some(on_death);
    for event in events {
        match event {
            Event::Started { .. } => {}
            Event::Warning(warning) => warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(warning),
            Event::Failed(why) => {
                if let Some(on_death) = on_death.take() {
                    on_death(why);
                }
            }
        }
    }
}

impl Recording for ScreenRecording {
    fn start_ns(&self) -> u64 {
        self.start_ns
    }

    fn pause(&mut self, at_ns: u64) {
        if let Err(error) = self.recorder.pause(at_ns) {
            tracing::warn!("the recorder did not pause: {error:#}");
        }
    }

    fn resume(&mut self, at_ns: u64) {
        if let Err(error) = self.recorder.resume(at_ns) {
            tracing::warn!("the recorder did not resume: {error:#}");
        }
    }

    fn stop(self: Box<Self>) -> Result<Movie, String> {
        let warnings = |extra: Option<String>| {
            let mut all = self
                .warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            all.extend(extra);
            (!all.is_empty()).then(|| all.join(" "))
        };
        let done = match self.recorder.stop(crate::capture::clock::monotonic_ns()) {
            Ok(done) => done,
            Err(error) => {
                // What was written before it failed is often still a movie.
                let why = sentence(error);
                let saved =
                    recovered(&self.movie, self.narration.as_deref()).map_err(|_| why.clone())?;
                return Ok(Movie {
                    warning: warnings(Some(format!("The recording was cut short: {why}"))),
                    ..saved
                });
            }
        };
        tracing::info!(
            encoder = ?done.encoder,
            width = done.width,
            height = done.height,
            pictures = done.pictures,
            dropped = done.dropped,
            duration_ms = done.duration_ms,
            "recording finished"
        );
        Ok(Movie {
            duration_ms: done.duration_ms,
            narrated: done.narration.is_some(),
            warning: warnings(None),
        })
    }

    fn discard(self: Box<Self>) {
        if let Err(error) = self.recorder.cancel() {
            tracing::warn!("a discarded recording left files: {error:#}");
        }
    }
}

/// Builds bundles in the user's library.
#[derive(Clone, Debug, Default)]
pub struct Bundles {
    library: Library,
}

impl Bundles {
    pub fn new(library: Library) -> Self {
        Self { library }
    }

    fn build(
        &self,
        input: &PipelineInput,
        progress: &(dyn Fn(Progress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<PipelineOutput> {
        let dir = self.library.create(input.session.created_at_ms)?;
        let unfinished = Unfinished(Some(&dir));
        let narrator = match &input.provider {
            Ok(config) => Some(Narrator::new(
                WhisperClient::new(&config.api)?,
                config.api.active_provider.clone(),
            )),
            Err(_) => None,
        };
        let request = bundle::Request {
            session: &input.session,
            movie: &input.movie,
            narration: input.narration.as_deref(),
            dir: &dir,
        };
        let tools = bundle::Tools {
            movie: &MovieFiles,
            narrator: narrator.as_ref(),
        };
        let built = bundle::build(&request, &tools, cancel, progress)
            .context("the annotation could not be built")?;
        unfinished.keep();
        // The service has already said why nothing could be transcribed.
        let mut warnings = built.warnings;
        if input.provider.is_err()
            && let Some(missing) = &built.annotation.transcript.missing
        {
            warnings.retain(|warning| !warning.contains(missing.as_str()));
        }
        Ok(PipelineOutput {
            bundle: built.dir,
            clipboard: built.clipboard,
            warnings,
        })
    }
}

/// A bundle folder that is removed unless it was finished.
struct Unfinished<'a>(Option<&'a Path>);

impl Unfinished<'_> {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(dir) = self.0
            && let Err(error) = std::fs::remove_dir_all(dir)
        {
            tracing::warn!(dir = %dir.display(), "an unfinished capture was left: {error}");
        }
    }
}

impl Pipeline for Bundles {
    fn run(
        &self,
        input: PipelineInput,
        progress: &(dyn Fn(Progress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<PipelineOutput, String> {
        self.build(&input, progress, cancel).map_err(sentence)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MovieExporter;

impl Exporter for MovieExporter {
    fn export(
        &self,
        movie: &Path,
        output: &Path,
        format: ExportFormat,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        recorder::export(movie, format, output, cancel, |_| {}).map_err(sentence)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    fn warnings_before_the_first_picture_are_kept() {
        let (tx, rx) = channel();
        tx.send(Event::Warning("No microphone.".into())).unwrap();
        tx.send(Event::Started { start_ns: 7 }).unwrap();
        let mut warnings = Vec::new();
        let started = first_picture(&rx, &mut warnings, &CancellationToken::new());
        assert_eq!(started, Ok(7));
        assert_eq!(warnings, ["No microphone."]);
    }

    #[test]
    fn a_cancelled_or_dead_start_ends_without_a_picture() {
        let (tx, rx) = channel();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(first_picture(&rx, &mut Vec::new(), &cancel).is_err());
        drop(tx);
        let error = first_picture(&rx, &mut Vec::new(), &CancellationToken::new());
        assert_eq!(
            error,
            Err("the recorder stopped before it started".to_string())
        );
    }

    #[test]
    fn an_ending_is_reported_once_and_later_warnings_still_count() {
        let (tx, rx) = channel();
        tx.send(Event::Failed("The output is gone.".into()))
            .unwrap();
        tx.send(Event::Failed("Again.".into())).unwrap();
        tx.send(Event::Warning("Late.".into())).unwrap();
        drop(tx);
        let (dead, deaths) = channel();
        let warnings = Mutex::new(Vec::new());
        watch(&rx, &warnings, Box::new(move |why| dead.send(why).unwrap()));
        assert_eq!(deaths.iter().collect::<Vec<_>>(), ["The output is gone."]);
        assert_eq!(*warnings.lock().unwrap(), ["Late."]);
    }

    #[test]
    fn a_failed_build_leaves_no_folder_behind() {
        let root = tempfile::tempdir().unwrap();
        let bundles = Bundles::new(Library::new(root.path().join("captures")));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let input = PipelineInput {
            session: crate::capture::model::Session::default(),
            movie: root.path().join("missing.mp4"),
            narration: None,
            provider: Err("No provider is set up.".into()),
        };
        assert!(bundles.run(input, &|_| {}, &cancel).is_err());
        let left = std::fs::read_dir(root.path().join("captures")).map_or(0, |dir| dir.count());
        assert_eq!(left, 0);
    }
}
