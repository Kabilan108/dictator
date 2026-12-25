//! Turns a stopped recording into a published bundle.
//!
//! Follows Hex cf8a0e942 `crates/capture/src/pipeline.rs` (MIT; see
//! `LICENSE`). Only a bundle that cannot be written is an error: without a
//! transcript, an analysis or a readable movie the rest is still published,
//! with a warning.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::canvas::Canvas;
use super::marks::numbered;
use super::render::{Badges, MODEL_MAX_EDGE, MarkBadge, contact_sheet, in_corner, stamp_frame};
use super::source::{Analysis, Analyze, Movie, Sampling};
use super::store::{CONTACT_SHEET, SUMMARY, adopt, private_subdir, publish, write_private};
use super::summary::{agent_text, summary_markdown};
use super::transcript::{Narrator, missing};
use crate::capture::model::{
    Annotation, Event, Frame, Keyframe, KeyframeReason, Mark, Session, Shape, Transcript,
};
use crate::capture::protocol::Progress;

pub const VIDEO: &str = "recording.mp4";
pub const AUDIO: &str = "audio.wav";

/// Samples for a long recording are spread out to at most this many.
const MAX_SAMPLES: u64 = 1_800;
/// Samples decoded at once: about 120 MB at 1280 px.
const SAMPLE_BATCH: usize = 32;
/// How long before its keyframe a click still counts as being on it.
const CLICK_LEAD_MS: u64 = 1_500;
/// Full-size frames in memory at once. A 4K frame is 33 MB.
const BATCH: usize = 4;

pub struct Request<'a> {
    pub session: &'a Session,
    /// Copied or linked into the bundle; the original stays.
    pub movie: &'a Path,
    /// 16-bit mono WAV on the movie's clock.
    pub narration: Option<&'a Path>,
    /// From [`super::Library::create`]. The movie may already be inside.
    pub dir: &'a Path,
}

pub struct Tools<'a> {
    pub movie: &'a dyn Movie,
    pub analyze: &'a dyn Analyze,
    /// `None` uses the provider dictation uses.
    pub narrator: Option<&'a Narrator>,
}

/// A published bundle.
#[derive(Clone, Debug)]
pub struct Built {
    pub dir: PathBuf,
    pub annotation: Annotation,
    /// The text to put on the clipboard.
    pub clipboard: String,
    /// What was left out and why, ready to show.
    pub warnings: Vec<String>,
}

/// Builds and publishes a bundle. Blocks for as long as transcription and
/// decoding take, and may be called from any thread. `progress` may be called
/// from another thread.
pub fn build(
    request: &Request,
    tools: &Tools,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<Built> {
    let step = |step: &str, fraction: Option<f32>| {
        progress(Progress {
            step: step.to_owned(),
            fraction,
        });
    };
    let dir = request
        .dir
        .canonicalize()
        .with_context(|| format!("could not open {}", request.dir.display()))?;
    let id = dir
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("the capture's folder has no name")?
        .to_owned();
    let mut warnings = Vec::new();
    let mut session = request.session.clone();

    let video =
        keep(adopt(request.movie, &dir, VIDEO), "video", &mut warnings).map(|()| dir.join(VIDEO));
    let audio = request
        .narration
        .and_then(|wav| keep(adopt(wav, &dir, AUDIO), "narration", &mut warnings))
        .map(|()| dir.join(AUDIO));
    if session.duration_ms == 0
        && let Some(info) = video.as_ref().and_then(|v| tools.movie.probe(v).ok())
    {
        session.duration_ms = info.duration_ms;
    }

    let mut sampler = tools.analyze.start(&session.target);
    let (transcript, sampled) = std::thread::scope(|scope| {
        let speech = audio.as_deref().map(|wav| {
            step("Transcribing", None);
            scope.spawn(|| {
                transcribe(wav, tools.narrator, cancel, &|done| {
                    step("Transcribing", Some(done));
                })
            })
        });
        let sampled = video.as_deref().map(|movie| {
            let sampling = tools.analyze.sampling();
            sample(
                tools.movie,
                movie,
                session.duration_ms,
                sampling,
                cancel,
                |frames, done| {
                    for frame in frames {
                        sampler.push(frame);
                    }
                    if speech.is_none() {
                        step("Reading the recording", Some(done));
                    }
                },
            )
        });
        let transcript = match speech.map(|thread| thread.join()) {
            Some(Ok(transcript)) => transcript,
            Some(Err(_)) => missing("", "transcription crashed".into()),
            None => Transcript::default(),
        };
        (transcript, sampled)
    });
    ensure!(!cancel.is_cancelled(), "cancelled");
    if let Some(reason) = &transcript.missing {
        warnings.push(format!("The narration was not fully transcribed: {reason}"));
    }
    let readable = sampled
        .and_then(|sampled| keep(sampled, "video's frames", &mut warnings))
        .is_some();

    step("Choosing frames", None);
    let analysis = catch_unwind(AssertUnwindSafe(|| sampler.finish(&session, &transcript)))
        .unwrap_or_else(|_| Err(anyhow!("the analysis crashed")))
        .unwrap_or_else(|error| {
            warn!(err = %format!("{error:#}"), "capture analysis failed");
            warnings.push(format!("The recording could not be analysed: {error:#}"));
            first_frame_only(&transcript)
        });
    let Analysis {
        mut marks,
        mut keyframes,
        autocrop,
    } = analysis;
    if !readable {
        keyframes.clear();
    }
    name_frames(&mut keyframes, &mut marks);

    let mut annotation = Annotation {
        id,
        created_at_ms: session.created_at_ms,
        duration_ms: session.duration_ms,
        title: session.title,
        target: session.target,
        transcript,
        strokes: session.strokes,
        marks,
        events: session.events,
        autocrop: autocrop.filter(|_| keyframes.iter().any(|k| k.crop.is_some())),
        keyframes,
        contact_sheet: String::new(),
        video: video.as_ref().map(|_| VIDEO.to_owned()),
        audio: audio.as_ref().map(|_| AUDIO.to_owned()),
        windows: session.windows,
        cursor: session.cursor,
    };

    if let Some(video) = &video {
        let sheet = render(&dir, &annotation, video, tools.movie, cancel, &|done| {
            step("Rendering frames", Some(done));
        });
        ensure!(!cancel.is_cancelled(), "cancelled");
        match keep(sheet, "video's keyframes", &mut warnings) {
            Some(Some(sheet)) => {
                write_private(&dir.join(CONTACT_SHEET), &sheet.png()?)?;
                annotation.contact_sheet = CONTACT_SHEET.to_owned();
            }
            Some(None) => {}
            None => {
                annotation.keyframes.clear();
                annotation.autocrop = None;
                for mark in &mut annotation.marks {
                    mark.frame = None;
                }
            }
        }
    }

    step("Saving", None);
    write_private(
        &dir.join(SUMMARY),
        summary_markdown(&annotation, &dir).as_bytes(),
    )?;
    publish(&dir, &annotation)?;
    Ok(Built {
        clipboard: agent_text(&annotation, &dir),
        annotation,
        dir,
        warnings,
    })
}

fn keep<T>(result: Result<T>, what: &str, warnings: &mut Vec<String>) -> Option<T> {
    result
        .map_err(|error| {
            warn!(err = %format!("{error:#}"), what, "left out of the capture");
            warnings.push(format!("The {what} could not be read: {error:#}"));
        })
        .ok()
}

fn transcribe(
    wav: &Path,
    narrator: Option<&Narrator>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(f32) + Sync),
) -> Transcript {
    let active;
    let narrator = match narrator {
        Some(narrator) => narrator,
        None => match Narrator::active() {
            Ok(narrator) => {
                active = narrator;
                &active
            }
            Err(error) => return missing("", format!("{error:#}")),
        },
    };
    // A runtime of its own: the caller may be on another runtime's thread,
    // where blocking on one is not allowed.
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(narrator.transcribe(wav, cancel, progress)),
        Err(error) => missing("", format!("could not start transcription: {error}")),
    }
}

/// Decodes the frames the analysis looks at, a batch at a time. `take` gets
/// each batch and the fraction done.
fn sample(
    movie: &dyn Movie,
    path: &Path,
    duration_ms: u64,
    sampling: Sampling,
    cancel: &CancellationToken,
    mut take: impl FnMut(&[Frame], f32),
) -> Result<()> {
    let step = sampling.step_ms.max(duration_ms / MAX_SAMPLES).max(1);
    let times: Vec<u64> = (0..duration_ms.max(1)).step_by(step as usize).collect();
    let mut done = 0;
    for batch in times.chunks(SAMPLE_BATCH) {
        if cancel.is_cancelled() {
            break;
        }
        let frames = movie.frames_at(path, batch, sampling.max_edge)?;
        done += batch.len();
        take(&frames, done as f32 / times.len() as f32);
    }
    Ok(())
}

fn first_frame_only(transcript: &Transcript) -> Analysis {
    Analysis {
        keyframes: vec![Keyframe {
            index: 1,
            t: 0,
            reason: KeyframeReason::Initial,
            file: String::new(),
            event: "the start of the recording".into(),
            said: Some(transcript.text.clone()).filter(|said| !said.is_empty()),
            mark_id: None,
            crop: None,
        }],
        ..Analysis::default()
    }
}

/// Numbers the keyframes in time order, gives them their file names, and
/// points the marks at those.
fn name_frames(keyframes: &mut [Keyframe], marks: &mut [Mark]) {
    keyframes.sort_by_key(|keyframe| keyframe.t);
    let mut renamed: HashMap<String, String> = HashMap::new();
    for (index, keyframe) in keyframes.iter_mut().enumerate() {
        keyframe.index = index + 1;
        let file = format!("frames/frame-{:02}.png", index + 1);
        let old = std::mem::replace(&mut keyframe.file, file.clone());
        if !old.is_empty() {
            renamed.entry(old).or_insert(file);
        }
        keyframe.crop = keyframe.crop.and_then(usable_crop);
    }
    for mark in marks {
        mark.frame = mark
            .frame
            .as_ref()
            .and_then(|old| renamed.get(old).cloned())
            .or_else(|| {
                keyframes
                    .iter()
                    .find(|keyframe| keyframe.mark_id.as_ref() == Some(&mark.id))
                    .map(|keyframe| keyframe.file.clone())
            });
    }
}

fn usable_crop(crop: [f32; 4]) -> Option<[f32; 4]> {
    let crop = crop.map(|edge| edge.clamp(0.0, 1.0));
    let [x0, y0, x1, y1] = crop;
    let sized = x1 - x0 > 0.01 && y1 - y0 > 0.01;
    let whole = x0 <= 0.0 && y0 <= 0.0 && x1 >= 1.0 && y1 >= 1.0;
    (sized && !whole).then_some(crop)
}

/// The numbers to draw on a keyframe, in fractions of its crop.
fn badges(keyframe: &Keyframe, annotation: &Annotation) -> Badges {
    let [x0, y0, x1, y1] = keyframe.crop.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let view = |[x, y]: [f32; 2]| [(x - x0) / (x1 - x0), (y - y0) / (y1 - y0)];
    let shown = numbered(keyframe, &annotation.marks);
    let corner = |mark: &Mark| view([mark.box_norm[0], mark.box_norm[1]]);
    let clicked = annotation.events.iter().any(|event| match event {
        Event::Click { t, x, y, .. } => {
            *t <= keyframe.t && keyframe.t - t <= CLICK_LEAD_MS && in_corner(view([*x, *y]))
        }
        _ => false,
    });
    Badges {
        index: keyframe.index,
        corner_busy: clicked || shown.iter().any(|(mark, _)| in_corner(corner(mark))),
        marks: shown
            .iter()
            .filter_map(|&(mark, number)| {
                let [left, top, right, bottom] = mark.box_norm;
                let ([x0, y0], [x1, y1]) = (view([left, top]), view([right, bottom]));
                let encloses = !matches!(mark.shape, Shape::Arrow | Shape::Line);
                Some(MarkBadge {
                    number: number?,
                    places: badge_places(mark)
                        .into_iter()
                        .map(|(anchor, toward)| (view(anchor), view(toward)))
                        .collect(),
                    encloses: encloses.then_some([x0, y0, x1, y1]),
                    color: mark.color,
                })
            })
            .collect(),
    }
}

/// Where a mark's number may go, best first: points on its ink, each with a
/// point to back away from. A corner of an arrow's box can be far from the
/// arrow and on top of another mark.
fn badge_places(mark: &Mark) -> Vec<([f32; 2], [f32; 2])> {
    if let (Shape::Arrow | Shape::Line, Some(from), Some(to)) = (mark.shape, mark.from, mark.to) {
        let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
        let beside = [0.25, 0.5, 0.75].into_iter().flat_map(|k| {
            let on = [from[0] + dx * k, from[1] + dy * k];
            [1.0, -1.0].map(|side| (on, [on[0] - dy * side, on[1] + dx * side]))
        });
        return std::iter::once((from, to)).chain(beside).collect();
    }
    let [x0, y0, x1, y1] = mark.box_norm;
    let center = [(x0 + x1) / 2.0, (y0 + y1) / 2.0];
    // A circle doesn't reach the corners of its box.
    let corner = if mark.shape == Shape::Circle {
        std::f32::consts::FRAC_1_SQRT_2
    } else {
        1.0
    };
    [
        [-corner, -corner],
        [corner, -corner],
        [-corner, corner],
        [corner, corner],
        [-1.0, 0.0],
        [1.0, 0.0],
        [0.0, -1.0],
        [0.0, 1.0],
    ]
    .map(|[across, down]| {
        let on = [
            center[0] + (x1 - x0) / 2.0 * across,
            center[1] + (y1 - y0) / 2.0 * down,
        ];
        (on, center)
    })
    .to_vec()
}

/// Writes every keyframe and gives the contact sheet, if there are any.
fn render(
    dir: &Path,
    annotation: &Annotation,
    video: &Path,
    movie: &dyn Movie,
    cancel: &CancellationToken,
    progress: &dyn Fn(f32),
) -> Result<Option<Canvas>> {
    let keyframes = &annotation.keyframes;
    if keyframes.is_empty() {
        return Ok(None);
    }
    private_subdir(&dir.join("frames"))?;
    if keyframes.iter().any(|keyframe| keyframe.crop.is_some()) {
        private_subdir(&dir.join("frames-full"))?;
    }
    let mut tiles = Vec::with_capacity(keyframes.len());
    for batch in keyframes.chunks(BATCH) {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        progress(tiles.len() as f32 / keyframes.len() as f32);
        let times: Vec<u64> = batch.iter().map(|keyframe| keyframe.t).collect();
        let frames = movie.frames_at(video, &times, 0)?;
        ensure!(
            frames.len() == batch.len(),
            "only {} of {} frames could be decoded",
            frames.len(),
            batch.len()
        );
        let saved: Vec<Result<(Canvas, Badges)>> = std::thread::scope(|scope| {
            let threads: Vec<_> = batch
                .iter()
                .zip(frames)
                .map(|(keyframe, frame)| {
                    scope.spawn(move || save_keyframe(dir, annotation, keyframe, frame))
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|_| Err(anyhow!("rendering a keyframe crashed")))
                })
                .collect()
        });
        for tile in saved {
            tiles.push(tile?);
        }
    }
    progress(1.0);
    Ok(contact_sheet(&tiles))
}

/// Writes one keyframe's files and gives its tile for the contact sheet.
fn save_keyframe(
    dir: &Path,
    annotation: &Annotation,
    keyframe: &Keyframe,
    frame: Frame,
) -> Result<(Canvas, Badges)> {
    let mut image = Canvas::from(frame);
    if let Some(crop) = keyframe.crop {
        let full = keyframe.file.replacen("frames/", "frames-full/", 1);
        write_private(&dir.join(full), &image.png()?)?;
        image = image.cropped(crop);
    }
    let badges = badges(keyframe, annotation);
    let tile = image.fitted(MODEL_MAX_EDGE);
    stamp_frame(&mut image, &badges);
    write_private(&dir.join(&keyframe.file), &image.png()?)?;
    Ok((tile, badges))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    use super::super::fixture::{self, Screen, StubAnalysis};
    use super::super::mock::{Provider, Reply};
    use super::super::speech::tests::wav;
    use super::super::{Bundle, Library, MovieInfo, Sampler};
    use super::*;
    use crate::capture::model::Target;

    /// Set to a folder to keep the synthetic capture for looking at.
    const KEEP: &str = "DICTATOR_CAPTURE_FIXTURE";

    #[test]
    fn a_recording_becomes_a_bundle_an_agent_can_read() {
        let kept = std::env::var_os(KEEP).map(PathBuf::from);
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(kept.unwrap_or_else(|| root.path().join("captures")));
        let built = fixture::build_in(&library);
        assert_eq!(built.warnings, Vec::<String>::new());

        let bundle = Bundle::open(&built.dir).unwrap();
        assert_eq!(bundle.annotation, built.annotation);
        assert_eq!(bundle.annotation.transcript.source, "mock");
        assert!(
            built
                .dir
                .ends_with(format!("{}.capture", bundle.annotation.id))
        );

        let mut files = Vec::new();
        let mut folders = vec![built.dir.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
                if entry.path().is_dir() {
                    assert_eq!(mode, 0o700, "{:?}", entry.path());
                    folders.push(entry.path());
                } else {
                    assert_eq!(mode, 0o600, "{:?}", entry.path());
                    let path = entry.path();
                    files.push(path.strip_prefix(&built.dir).unwrap().display().to_string());
                }
            }
        }
        files.sort();
        assert_eq!(
            files,
            [
                "annotation.json",
                "audio.wav",
                "contact-sheet.png",
                "frames-full/frame-04.png",
                "frames/frame-01.png",
                "frames/frame-02.png",
                "frames/frame-03.png",
                "frames/frame-04.png",
                "frames/frame-05.png",
                "recording.mp4",
                "summary.md",
            ]
        );
        let cropped = bundle.image("frames/frame-04.png").unwrap();
        assert_eq!((cropped.width, cropped.height), (1_248, 540));
        let full = bundle.image("frames-full/frame-04.png").unwrap();
        assert_eq!((full.width, full.height), fixture::SIZE);
        let sheet = bundle.image("contact-sheet.png").unwrap();
        assert!(sheet.width.max(sheet.height) <= MODEL_MAX_EDGE);
    }

    #[test]
    fn a_crop_moves_its_marks_numbers() {
        let mut annotation = fixture::annotation();
        annotation.keyframes[0].crop = Some([0.5, 0.0, 1.0, 1.0]);
        let badges = badges(&annotation.keyframes[0], &annotation);
        assert_eq!(badges.marks.len(), 2);
        let arrow = &badges.marks[1];
        assert_eq!(arrow.number, 2);
        let (start, _) = arrow.places[0];
        assert!((start[0] - 0.6).abs() < 1e-4, "{badges:?}");
        assert!((start[1] - 0.8).abs() < 1e-4, "the arrow's start");
        assert_eq!(usable_crop([0.0, 0.0, 1.0, 1.0]), None);
        assert_eq!(usable_crop([0.4, 0.4, 0.4, 0.9]), None);
        assert_eq!(usable_crop([f32::NAN, 0.0, 0.5, 0.5]), None);
    }

    struct Broken;

    impl Movie for Broken {
        fn frames_at(&self, _: &Path, _: &[u64], _: u32) -> Result<Vec<Frame>> {
            bail!("no decoder")
        }
        fn probe(&self, _: &Path) -> Result<MovieInfo> {
            bail!("no decoder")
        }
    }

    impl Analyze for Broken {
        fn sampling(&self) -> Sampling {
            StubAnalysis.sampling()
        }
        fn start(&self, _: &Target) -> Box<dyn Sampler> {
            Box::new(Self)
        }
    }

    impl Sampler for Broken {
        fn push(&mut self, _: &Frame) {}
        fn finish(self: Box<Self>, _: &Session, _: &Transcript) -> Result<Analysis> {
            panic!("nothing to see")
        }
    }

    #[test]
    fn whatever_fails_the_rest_is_still_published() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let movie = root.path().join("movie.mp4");
        let voice = root.path().join("voice.wav");
        std::fs::write(&movie, b"synthetic").unwrap();
        std::fs::write(&voice, wav(2_000, &[(0, 2_000)])).unwrap();
        let steps = Mutex::new(Vec::new());
        let run = |movie_tool: &dyn Movie, analyze: &dyn Analyze, reply: Reply| {
            let provider = Provider::start(vec![reply]);
            build(
                &Request {
                    session: &fixture::session(),
                    movie: &movie,
                    narration: Some(&voice),
                    dir: &library.create(7).unwrap(),
                },
                &Tools {
                    movie: movie_tool,
                    analyze,
                    narrator: Some(&provider.narrator()),
                },
                &CancellationToken::new(),
                &|progress| steps.lock().unwrap().push(progress.step),
            )
            .unwrap()
        };

        let no_words = run(
            &Screen,
            &StubAnalysis,
            Reply::status(401, "{\"detail\":\"no\"}"),
        );
        assert_eq!(no_words.warnings.len(), 1, "{:?}", no_words.warnings);
        assert_eq!(no_words.annotation.keyframes.len(), 5);
        assert!(
            no_words
                .clipboard
                .contains("No transcript: API request failed")
        );

        let no_analysis = run(&Screen, &Broken, Reply::ok(r#"{"text":"look here"}"#));
        assert!(no_analysis.warnings[0].contains("the analysis crashed"));
        assert_eq!(no_analysis.annotation.keyframes.len(), 1);
        assert_eq!(no_analysis.annotation.strokes.len(), 3);
        assert!(no_analysis.clipboard.contains("look"));

        let no_video = run(&Broken, &Broken, Reply::ok(r#"{"text":"look here"}"#));
        assert_eq!(no_video.warnings.len(), 2, "{:?}", no_video.warnings);
        assert!(no_video.annotation.keyframes.is_empty());
        assert!(
            no_video.clipboard.contains("look"),
            "{}",
            no_video.clipboard
        );
        assert!(no_video.clipboard.contains("clicked in Firefox"));

        assert_eq!(library.captures().count(), 3);
        let steps = steps.into_inner().unwrap();
        for step in [
            "Transcribing",
            "Choosing frames",
            "Rendering frames",
            "Saving",
        ] {
            assert!(steps.iter().any(|s| s == step), "{step}");
        }
    }

    #[test]
    fn a_cancelled_build_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let movie = root.path().join("movie.mp4");
        std::fs::write(&movie, b"synthetic").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = build(
            &Request {
                session: &fixture::session(),
                movie: &movie,
                narration: None,
                dir: &library.create(7).unwrap(),
            },
            &Tools {
                movie: &Screen,
                analyze: &StubAnalysis,
                narrator: None,
            },
            &cancel,
            &|_| {},
        );
        assert!(result.is_err());
        assert_eq!(library.captures().count(), 0);
        assert!(movie.exists());
    }
}
