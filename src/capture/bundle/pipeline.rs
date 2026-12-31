//! Turns a stopped recording into a published bundle.
//!
//! Follows Hex cf8a0e942 `crates/capture/src/pipeline.rs` (MIT; see
//! `LICENSE`). Only a bundle that cannot be written is an error: without a
//! transcript, an analysis or a readable movie the rest is still published,
//! with a warning.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use super::canvas::{Canvas, encode_png, resized};
use super::marks::numbered;
use super::render::{Badges, MarkBadge, Sheet, in_corner, stamp_frame};
use super::share::{pack, shared_movie, write_transcript};
use super::source::Movie;
use super::store::{CONTACT_SHEET, SUMMARY, adopt, private_subdir, publish, write_private};
use super::summary::summary_markdown;
use super::transcript::{Narrator, missing};
use crate::capture::analysis::{
    Analysis, CANDIDATE_EDGE, CANDIDATE_INTERVAL_MS, Candidates, Options, OverlayLook, analyse,
    crop_frame, pixel_rect,
};
use crate::capture::model::{
    Annotation, Event, Frame, Keyframe, KeyframeReason, Mark, Session, Shape, Transcript,
};
use crate::capture::protocol::Progress;

pub const VIDEO: &str = "recording.mp4";
pub const AUDIO: &str = "audio.wav";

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
    /// How long finished ink stayed before it began to fade.
    pub ink_hold_ms: u64,
    /// From [`super::Library::create`]. The movie may already be inside.
    pub dir: &'a Path,
}

pub struct Tools<'a> {
    pub movie: &'a dyn Movie,
    /// Who transcribes, or why nobody can, which the summary repeats.
    pub narrator: Result<&'a Narrator, &'a str>,
}

/// A published bundle.
#[derive(Clone, Debug)]
pub struct Built {
    pub dir: PathBuf,
    pub annotation: Annotation,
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

    let mut candidates = Candidates::new(&session.target);
    let heard = Mutex::new(None);
    let (transcript, sampled) = std::thread::scope(|scope| {
        let speech = audio.as_deref().map(|wav| {
            step("Transcribing", None);
            scope.spawn(|| {
                transcribe(wav, tools.narrator, cancel, &|done| {
                    *heard.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
                    step("Transcribing", Some(done));
                })
            })
        });
        let sampled = video.as_deref().map(|movie| {
            sample(
                tools.movie,
                movie,
                session.duration_ms,
                cancel,
                |frames, done| {
                    candidates.extend(&frames);
                    // Whoever waits hears of every batch, or a long recording
                    // would look stuck. What it says is what takes longest.
                    if speech.as_ref().is_some_and(|speech| !speech.is_finished()) {
                        let heard = *heard.lock().unwrap_or_else(PoisonError::into_inner);
                        step("Transcribing", heard);
                    } else {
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
    let options = Options {
        overlay: OverlayLook {
            ink_hold_ms: request.ink_hold_ms,
            ..OverlayLook::default()
        },
        ..Options::default()
    };
    let analysis = catch_unwind(AssertUnwindSafe(|| {
        analyse(&session, &transcript, &candidates, &options)
    }))
    .unwrap_or_else(|_| {
        error!("capture analysis crashed");
        warnings.push("The recording could not be analysed, so its marks are not listed.".into());
        first_frame_only(&transcript)
    });
    drop(candidates);

    let annotation = Annotation {
        id,
        created_at_ms: session.created_at_ms,
        duration_ms: session.duration_ms,
        title: session.title,
        target: session.target,
        transcript,
        strokes: session.strokes,
        marks: analysis.marks,
        events: session.events,
        autocrop: analysis.autocrop,
        keyframes: if readable {
            analysis.keyframes
        } else {
            Vec::new()
        },
        contact_sheet: String::new(),
        video: video.as_ref().map(|_| VIDEO.to_owned()),
        audio: audio.as_ref().map(|_| AUDIO.to_owned()),
        windows: session.windows,
        cursor: session.cursor,
    };

    save(annotation, dir, tools.movie, cancel, &step, warnings)
}

/// Renders the frames an annotation names and publishes it.
pub(super) fn save(
    mut annotation: Annotation,
    dir: PathBuf,
    movie: &dyn Movie,
    cancel: &CancellationToken,
    step: &dyn Fn(&str, Option<f32>),
    mut warnings: Vec<String>,
) -> Result<Built> {
    if let Some(video) = &annotation.video {
        let video = dir.join(video);
        let sheet = render(&dir, &annotation, &video, movie, cancel, &|done| {
            step("Rendering frames", Some(done));
        });
        ensure!(!cancel.is_cancelled(), "cancelled");
        match keep(sheet, "video's keyframes", &mut warnings) {
            Some(Some(sheet)) => {
                write_private(&dir.join(CONTACT_SHEET), &encode_png(&sheet)?)?;
                annotation.contact_sheet = CONTACT_SHEET.to_owned();
            }
            Some(None) => {}
            None => {
                annotation.keyframes.clear();
            }
        }
    }

    if annotation.keyframes.is_empty() {
        annotation.autocrop = None;
        for mark in &mut annotation.marks {
            mark.frame = None;
        }
    }

    step("Saving", None);
    write_private(
        &dir.join(SUMMARY),
        summary_markdown(&annotation, shared_movie(&dir, &annotation)).as_bytes(),
    )?;
    // Whoever hands the files over tries again, and says why there is none.
    if let Err(error) = write_transcript(&dir, &annotation).and_then(|_| pack(&dir, &annotation)) {
        warn!(err = %format!("{error:#}"), "the capture's files were not packed");
    }
    ensure!(!cancel.is_cancelled(), "cancelled");
    publish(&dir, &annotation)?;
    Ok(Built {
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
    narrator: Result<&Narrator, &str>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(f32) + Sync),
) -> Transcript {
    let narrator = match narrator {
        Ok(narrator) => narrator,
        Err(reason) => return missing("", reason.to_string()),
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
    cancel: &CancellationToken,
    mut take: impl FnMut(Vec<Frame>, f32),
) -> Result<()> {
    let times: Vec<u64> = (0..duration_ms.max(1))
        .step_by(CANDIDATE_INTERVAL_MS as usize)
        .collect();
    let mut done = 0;
    for batch in times.chunks(SAMPLE_BATCH) {
        if cancel.is_cancelled() {
            break;
        }
        let frames = movie.frames_at(path, batch, CANDIDATE_EDGE)?;
        done += batch.len();
        take(frames, done as f32 / times.len() as f32);
    }
    Ok(())
}

fn first_frame_only(transcript: &Transcript) -> Analysis {
    Analysis {
        keyframes: vec![Keyframe {
            index: 1,
            t: 0,
            reason: KeyframeReason::Initial,
            file: "frames/frame-01.png".into(),
            event: "the start of the recording".into(),
            action_t: None,
            said: Some(transcript.text.clone()).filter(|said| !said.is_empty()),
            mark_id: None,
            crop: None,
        }],
        ..Analysis::default()
    }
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
) -> Result<Option<Frame>> {
    let keyframes = &annotation.keyframes;
    if keyframes.is_empty() {
        return Ok(None);
    }
    private_subdir(&dir.join("frames"))?;
    if keyframes.iter().any(|keyframe| keyframe.crop.is_some()) {
        private_subdir(&dir.join("frames-full"))?;
    }
    let mut sheet: Option<Sheet> = None;
    for (batch_index, batch) in keyframes.chunks(BATCH).enumerate() {
        let done = batch_index * BATCH;
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        progress(done as f32 / keyframes.len() as f32);
        let times: Vec<u64> = batch.iter().map(|keyframe| keyframe.t).collect();
        let frames = movie.frames_at(video, &times, 0)?;
        ensure!(
            frames.len() == batch.len(),
            "only {} of {} frames could be decoded",
            frames.len(),
            batch.len()
        );
        // Every frame of a movie is the same size, so the first ones give the
        // whole sheet's layout and each tile can go straight onto it.
        let sheet = sheet.get_or_insert_with(|| {
            let (width, height) = (frames[0].width, frames[0].height);
            let sizes = keyframes.iter().map(|keyframe| {
                keyframe.crop.map_or((width, height), |crop| {
                    let [_, _, width, height] = pixel_rect(crop, width, height);
                    (width, height)
                })
            });
            Sheet::new(&sizes.collect::<Vec<_>>())
        });
        let saved: Vec<Result<(Frame, Badges)>> = std::thread::scope(|scope| {
            let threads: Vec<_> = batch
                .iter()
                .zip(frames)
                .enumerate()
                .map(|(index, (keyframe, frame))| {
                    let cell = sheet.cell(done + index);
                    scope.spawn(move || save_keyframe(dir, annotation, keyframe, frame, cell))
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
        for (index, saved) in saved.into_iter().enumerate() {
            let (tile, badges) = saved?;
            sheet.add(done + index, &tile, &badges);
        }
    }
    progress(1.0);
    Ok(sheet.map(Sheet::finish))
}

/// Writes one keyframe's files and gives its tile, `cell` in size, for the
/// contact sheet.
fn save_keyframe(
    dir: &Path,
    annotation: &Annotation,
    keyframe: &Keyframe,
    frame: Frame,
    cell: (u32, u32),
) -> Result<(Frame, Badges)> {
    let mut image = frame;
    if let Some(crop) = keyframe.crop {
        let full = keyframe.file.replacen("frames/", "frames-full/", 1);
        write_private(&dir.join(full), &encode_png(&image)?)?;
        image = crop_frame(&image, crop);
    }
    let badges = badges(keyframe, annotation);
    let tile = resized(&image, cell.0, cell.1);
    let mut image = Canvas::from(image);
    stamp_frame(&mut image, &badges);
    write_private(
        &dir.join(&keyframe.file),
        &encode_png(&image.into_frame(keyframe.t))?,
    )?;
    Ok((tile, badges))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::super::fixture::{self, Screen};
    use super::super::mock::{Provider, Reply};
    use super::super::render::MODEL_MAX_EDGE;
    use super::super::speech::tests::wav;
    use super::super::summary::agent_text;
    use super::super::{Bundle, Focus, Library, MovieInfo, ZoomOptions, zoom};
    use super::*;

    /// Set to a folder to keep the synthetic capture for looking at.
    const KEEP: &str = "DICTATOR_CAPTURE_FIXTURE";

    fn files(dir: &Path) -> Vec<String> {
        let mut files = Vec::new();
        let mut folders = vec![dir.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
                if path.is_dir() {
                    assert_eq!(mode, 0o700, "{path:?}");
                    folders.push(path);
                } else {
                    assert_eq!(mode, 0o600, "{path:?}");
                    files.push(path.strip_prefix(dir).unwrap().display().to_string());
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn a_recording_becomes_a_bundle_an_agent_can_read() {
        let kept = std::env::var_os(KEEP).map(PathBuf::from);
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(kept.unwrap_or_else(|| root.path().join("captures")));
        let built = fixture::build_in(&library);
        assert_eq!(built.warnings, Vec::<String>::new());

        let bundle = Bundle::open(&built.dir).unwrap();
        let annotation = &bundle.annotation;
        let text = agent_text(annotation, &bundle.dir);
        assert_eq!(*annotation, built.annotation);
        assert_eq!(annotation.transcript.source, "mock");
        assert!(built.dir.ends_with(format!("{}.capture", annotation.id)));
        assert_eq!(annotation.marks.len(), 3);
        for mark in &annotation.marks {
            assert!(bundle.file(mark.frame.as_ref().unwrap()).is_ok());
            assert!(
                text.contains(&mark.description),
                "{}\n{text}",
                mark.description
            );
        }
        let mut expected: Vec<String> = [
            "annotation.json",
            "audio.wav",
            "contact-sheet.png",
            "details.zip",
            "recording.mp4",
            "summary.md",
            "transcript.md",
        ]
        .map(String::from)
        .to_vec();
        for keyframe in &annotation.keyframes {
            expected.push(keyframe.file.clone());
            if keyframe.crop.is_some() {
                expected.push(keyframe.file.replacen("frames/", "frames-full/", 1));
            }
        }
        expected.sort();
        assert_eq!(files(&built.dir), expected);
        let sheet = bundle.image("contact-sheet.png").unwrap();
        assert!(sheet.width.max(sheet.height) <= MODEL_MAX_EDGE);
        assert!(text.contains("“The save button is tiny,"));
        for zoomed in ["0:03", "0:07.8", "wrong total"] {
            let sheet = zoom(&bundle, &Screen, Focus::At(zoomed), ZoomOptions::default());
            assert!(sheet.unwrap().path.is_file());
        }
    }

    #[test]
    fn cropped_keyframes_are_kept_whole_beside_the_crop() {
        let (_root, bundle) = fixture::on_disk();
        let (width, height) = fixture::size();
        let cropped = bundle.image("frames/frame-04.png").unwrap();
        assert_eq!(
            [cropped.width, cropped.height],
            pixel_rect(bundle.annotation.keyframes[3].crop.unwrap(), width, height)[2..]
        );
        let full = bundle.image("frames-full/frame-04.png").unwrap();
        assert_eq!((full.width, full.height), (width, height));
        assert!(files(&bundle.dir).contains(&"frames-full/frame-04.png".to_owned()));
        assert!(!files(&bundle.dir).contains(&"frames-full/frame-01.png".to_owned()));
    }

    #[test]
    fn a_keyframe_keeps_only_the_pixels_its_place_on_the_sheet_needs() {
        let (_root, bundle) = fixture::on_disk();
        let annotation = &bundle.annotation;
        let frame = Canvas::solid(3_840, 2_160, [9, 9, 9, 255]).into_frame(0);
        for keyframe in [&annotation.keyframes[0], &annotation.keyframes[3]] {
            let saved = save_keyframe(&bundle.dir, annotation, keyframe, frame.clone(), (500, 280));
            let (tile, _) = saved.unwrap();
            assert_eq!((tile.width, tile.height), (500, 280));
            assert_eq!(tile.rgba.len(), 500 * 280 * 4);
        }
        assert_eq!(bundle.image("frames/frame-01.png").unwrap().width, 3_840);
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

    #[test]
    fn whatever_fails_the_rest_is_still_published() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let movie = root.path().join("movie.mp4");
        let voice = root.path().join("voice.wav");
        std::fs::write(&movie, b"synthetic").unwrap();
        std::fs::write(&voice, wav(2_000, &[(0, 2_000)])).unwrap();
        let steps = Mutex::new(Vec::new());
        let run = |movie_tool: &dyn Movie, reply: Reply| {
            let provider = Provider::start(vec![reply]);
            build(
                &Request {
                    ink_hold_ms: 650,
                    session: &fixture::session(),
                    movie: &movie,
                    narration: Some(&voice),
                    dir: &library.create(7).unwrap(),
                },
                &Tools {
                    movie: movie_tool,
                    narrator: Ok(&provider.narrator()),
                },
                &CancellationToken::new(),
                &|progress| steps.lock().unwrap().push(progress.step),
            )
            .unwrap()
        };

        let no_words = run(
            &Screen,
            Reply::status(
                401,
                r#"{"detail":"Incorrect API key provided: sk-live-4242"}"#,
            ),
        );
        for name in ["annotation.json", "summary.md"] {
            let text = std::fs::read_to_string(no_words.dir.join(name)).unwrap();
            assert!(!text.contains("sk-live"), "{name}");
        }
        assert!(!format!("{no_words:?}").contains("sk-live"));
        assert_eq!(no_words.warnings.len(), 1, "{:?}", no_words.warnings);
        assert!(!no_words.annotation.keyframes.is_empty());
        let text = |built: &Built| agent_text(&built.annotation, &built.dir);
        assert!(text(&no_words).contains("No transcript: the provider refused the API key"));

        let no_video = run(&Broken, Reply::ok(r#"{"text":"look here"}"#));
        assert_eq!(no_video.warnings.len(), 1, "{:?}", no_video.warnings);
        assert!(no_video.annotation.keyframes.is_empty());
        assert_eq!(no_video.annotation.marks.len(), 3);
        assert!(no_video.annotation.marks.iter().all(|m| m.frame.is_none()));
        let text = text(&no_video);
        assert!(text.contains("look"), "{text}");
        assert!(text.contains("clicked in Firefox"));

        assert_eq!(library.captures().count(), 2);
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

    /// Notes how many steps were reported when each batch was asked for, and
    /// cancels at the last one.
    struct Counting<'a> {
        steps: &'a Mutex<Vec<String>>,
        batches: Mutex<Vec<usize>>,
        cancel: CancellationToken,
    }

    impl Movie for Counting<'_> {
        fn frames_at(&self, path: &Path, times: &[u64], edge: u32) -> Result<Vec<Frame>> {
            let mut batches = self.batches.lock().unwrap();
            batches.push(self.steps.lock().unwrap().len());
            if batches.len() == 5 {
                self.cancel.cancel();
            }
            Screen.frames_at(path, times, edge)
        }
        fn probe(&self, path: &Path) -> Result<MovieInfo> {
            Screen.probe(path)
        }
    }

    #[test]
    fn every_batch_of_frames_is_progress_whatever_the_narration_does() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let movie = root.path().join("movie.mp4");
        let voice = root.path().join("voice.wav");
        std::fs::write(&movie, b"synthetic").unwrap();
        std::fs::write(&voice, wav(2_000, &[(0, 2_000)])).unwrap();
        let session = Session {
            duration_ms: 5 * SAMPLE_BATCH as u64 * CANDIDATE_INTERVAL_MS,
            ..fixture::session()
        };
        let mute = Provider::mute();
        for narrator in [Err("No provider is set up."), Ok(&mute.narrator())] {
            let steps = Mutex::new(Vec::new());
            let cancel = CancellationToken::new();
            let tool = Counting {
                steps: &steps,
                batches: Mutex::default(),
                cancel: cancel.clone(),
            };
            let built = build(
                &Request {
                    ink_hold_ms: 650,
                    session: &session,
                    movie: &movie,
                    narration: Some(&voice),
                    dir: &library.create(7).unwrap(),
                },
                &Tools {
                    movie: &tool,
                    narrator,
                },
                &cancel,
                &|progress| steps.lock().unwrap().push(progress.step),
            );
            assert_eq!(built.unwrap_err().to_string(), "cancelled");
            let batches = tool.batches.into_inner().unwrap();
            assert_eq!(batches.len(), 5);
            assert!(batches.is_sorted_by(|a, b| a < b), "{batches:?}");
        }
    }

    #[test]
    fn cancelling_while_saving_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let movie = root.path().join("movie.mp4");
        std::fs::write(&movie, b"synthetic").unwrap();
        for movie_tool in [&Screen as &dyn Movie, &Broken] {
            let cancel = CancellationToken::new();
            let result = build(
                &Request {
                    ink_hold_ms: 650,
                    session: &fixture::session(),
                    movie: &movie,
                    narration: None,
                    dir: &library.create(7).unwrap(),
                },
                &Tools {
                    movie: movie_tool,
                    narrator: Err("nobody transcribes"),
                },
                &cancel,
                &|progress| {
                    if progress.step == "Saving" {
                        cancel.cancel();
                    }
                },
            );
            assert!(result.is_err());
            assert_eq!(library.captures().count(), 0);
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
                ink_hold_ms: 650,
                session: &fixture::session(),
                movie: &movie,
                narration: None,
                dir: &library.create(7).unwrap(),
            },
            &Tools {
                movie: &Screen,
                narrator: Err("nobody transcribes"),
            },
            &cancel,
            &|_| {},
        );
        assert!(result.is_err());
        assert_eq!(library.captures().count(), 0);
        assert!(movie.exists());
    }
}
