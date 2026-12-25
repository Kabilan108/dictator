use std::fs::File;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use ffmpeg_sys_next as ff;
use tokio_util::sync::CancellationToken;

use super::audio::{Chunk, Heard, Source};
use super::disk::SmallDisk;
use super::engine::{Engine, Inbox, Input, MOST_QUEUED, Parts, SharedClock, inbox};
use super::ffi::{Frame, Mark, Packet};
use super::movie::{AudioFormat, Movie, SAMPLE_RATE};
use super::narration::Narration;
use super::recover::{cut, cut_without_room, recover_on_a_full_disk, scan};
use super::screen::{Control, Crop, Picture};
use super::video::{Encoder, VideoFormat};
use super::*;
use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::Rect;
use crate::capture::protocol::ExportFormat;

const MS: u64 = 1_000_000;
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const RED: [u8; 3] = [230, 20, 20];
const GREEN: [u8; 3] = [20, 200, 40];
const BLUE: [u8; 3] = [30, 40, 220];
const WHITE: [u8; 3] = [240, 240, 240];

pub(super) fn painted((width, height): (u32, u32), colour: impl Fn(u32, u32) -> [u8; 3]) -> Frame {
    let mut frame = Frame::video(width, height, ff::AVPixelFormat::AV_PIX_FMT_BGR0).unwrap();
    // SAFETY: the frame was just allocated with this size and format.
    unsafe {
        let raw = frame.as_ptr();
        for y in 0..height {
            let row = (*raw).data[0].add(y as usize * (*raw).linesize[0] as usize);
            let row = std::slice::from_raw_parts_mut(row, width as usize * 4);
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let [r, g, b] = colour(x as u32, y);
                pixel.copy_from_slice(&[b, g, r, 0]);
            }
        }
    }
    frame.set_pts(0);
    frame
}

fn solid(colour: [u8; 3]) -> Frame {
    painted((WIDTH, HEIGHT), |_, _| colour)
}

fn format() -> VideoFormat {
    VideoFormat {
        width: WIDTH,
        height: HEIGHT,
        pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        fps: 60,
    }
}

/// Red, green, blue and white from 0, 250, 500 and 750 ms of a 1 s movie.
fn colour_movie(directory: &Path) -> PathBuf {
    let path = directory.join("colours: 1.mp4");
    let mut movie = Movie::create(
        File::create(&path).unwrap(),
        format(),
        &[Encoder::X264],
        None,
        &[],
    )
    .unwrap();
    for (index, colour) in [RED, GREEN, BLUE, WHITE].into_iter().enumerate() {
        movie.show(&solid(colour), index as u64 * 250 * MS).unwrap();
    }
    movie.finish(1000 * MS).unwrap();
    path
}

fn assert_colour(frame: &crate::capture::model::Frame, expected: [u8; 3]) {
    let centre = (frame.height / 2 * frame.width + frame.width / 2) as usize * 4;
    let seen = &frame.rgba[centre..centre + 3];
    let close = seen.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 8);
    assert!(close, "{seen:?} is not {expected:?} at {} ms", frame.t);
}

#[test]
fn each_request_gets_the_picture_on_screen_at_that_moment() {
    let directory = tempfile::tempdir().unwrap();
    let movie = colour_movie(directory.path());
    let expected = [
        (750, WHITE),
        (0, RED),
        (249, RED),
        (250, GREEN),
        (250, GREEN),
        (500, BLUE),
        (749, BLUE),
        (5_000, WHITE),
    ];
    let times: Vec<u64> = expected.iter().map(|(time, _)| *time).collect();
    let frames = frames_at(&movie, &times, 0).unwrap();
    assert_eq!(frames.iter().map(|f| f.t).collect::<Vec<_>>(), times);
    for (frame, (_, colour)) in frames.iter().zip(expected) {
        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
        assert_colour(frame, colour);
    }
}

#[test]
fn frames_every_step_cover_the_movie_and_fit_the_edge() {
    let directory = tempfile::tempdir().unwrap();
    let movie = colour_movie(directory.path());
    let frames = frames_every(&movie, 300, 160).unwrap();
    let times: Vec<u64> = frames.iter().map(|f| f.t).collect();
    assert_eq!(times, [0, 300, 600, 900]);
    for (frame, colour) in frames.iter().zip([RED, GREEN, BLUE, WHITE]) {
        assert_eq!((frame.width, frame.height), (160, 90));
        assert_colour(frame, colour);
    }
}

#[test]
fn a_long_still_movie_keeps_its_length_and_seeks() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("still.mp4");
    let mut movie = Movie::create(
        File::create(&path).unwrap(),
        format(),
        &[Encoder::X264],
        None,
        &[],
    )
    .unwrap();
    for second in 0..60 {
        let colour = if second < 40 { RED } else { BLUE };
        movie.show(&solid(colour), second * 1000 * MS).unwrap();
    }
    movie.finish(63_500 * MS).unwrap();
    let info = probe(&path).unwrap();
    assert_eq!(info.duration_ms, 63_500);
    assert_eq!(info.video_codec, "h264");
    let frames = frames_at(&path, &[39_990, 40_010, 63_000, 100], 0).unwrap();
    for (frame, colour) in frames.iter().zip([RED, BLUE, BLUE, RED]) {
        assert_colour(frame, colour);
    }
}

#[test]
fn audio_tracks_keep_their_length_and_names() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sound.mp4");
    let tracks = [
        AudioFormat {
            channels: 2,
            title: "Desktop",
        },
        AudioFormat {
            channels: 1,
            title: "Microphone",
        },
    ];
    let mut movie = Movie::create(
        File::create(&path).unwrap(),
        format(),
        &[Encoder::X264],
        None,
        &tracks,
    )
    .unwrap();
    movie.show(&solid(RED), 0).unwrap();
    let second = SAMPLE_RATE as usize;
    movie.hear(0, &vec![0.1; second * 2 * 2]).unwrap();
    movie.hear(1, &vec![0.1; second * 2]).unwrap();
    movie.finish(2_000 * MS).unwrap();
    let info = probe(&path).unwrap();
    assert_eq!(info.duration_ms, 2_000);
    let seen: Vec<_> = info
        .audio
        .iter()
        .map(|a| (a.title.as_deref(), a.channels, a.sample_rate))
        .collect();
    assert_eq!(
        seen,
        [
            (Some("Desktop"), 2, SAMPLE_RATE),
            (Some("Microphone"), 1, SAMPLE_RATE)
        ]
    );
    for track in &info.audio {
        assert!(track.duration_ms.abs_diff(2_000) <= 22, "{track:?}");
    }
}

#[test]
fn exports_play_for_as_long_as_the_movie() {
    let directory = tempfile::tempdir().unwrap();
    let movie = colour_movie(directory.path());
    for (format, name, codec) in [
        (ExportFormat::Gif, "out.gif", "gif"),
        (ExportFormat::Webm, "out.webm", "vp9"),
    ] {
        let output = directory.path().join(name);
        let mut progress = Vec::new();
        export(&movie, format, &output, &CancellationToken::new(), |done| {
            progress.push(done);
        })
        .unwrap();
        assert!(
            progress.is_sorted() && progress.last() == Some(&1.0),
            "{progress:?}"
        );
        let info = probe(&output).unwrap();
        assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
        assert_eq!(info.video_codec, codec);
        assert!(info.duration_ms.abs_diff(1_000) <= 70, "{info:?}");
        let frames = frames_at(&output, &[100, 400, 600, 900], 0).unwrap();
        for (frame, colour) in frames.iter().zip([RED, GREEN, BLUE, WHITE]) {
            assert_colour(frame, colour);
        }
    }
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 3);
}

#[test]
fn a_failed_export_leaves_nothing_behind() {
    let directory = tempfile::tempdir().unwrap();
    let not_a_movie = directory.path().join("notes.mp4");
    std::fs::write(&not_a_movie, "not a movie").unwrap();
    let output = directory.path().join("out.gif");
    let cancel = CancellationToken::new();
    assert!(export(&not_a_movie, ExportFormat::Gif, &output, &cancel, |_| {}).is_err());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn small_odd_and_full_size_regions_all_record() {
    let output = Rect {
        x: 0.0,
        y: 0.0,
        width: 3440.0,
        height: 1440.0,
    };
    let directory = tempfile::tempdir().unwrap();
    for (asked, expected) in [
        ((64.0, 64.0), (64, 64)),
        ((65.0, 67.0), (64, 66)),
        ((301.0, 203.0), (300, 202)),
        ((3440.0, 1440.0), (3440, 1440)),
    ] {
        let region = Rect {
            width: asked.0,
            height: asked.1,
            ..output
        };
        let crop = Crop::new(region, output, (3440, 1440), 1.0).unwrap();
        let size = (crop.width, crop.height);
        assert_eq!(size, expected, "at most one row and column is lost");

        let path = directory.path().join(format!("{}.mp4", size.0));
        let format = VideoFormat {
            width: size.0,
            height: size.1,
            ..format()
        };
        let encoders = Encoder::order(&Encoder::ALL, size);
        let mut movie =
            Movie::create(File::create(&path).unwrap(), format, &encoders, None, &[]).unwrap();
        if size.0.min(size.1) < 145 {
            assert_eq!(movie.encoder(), Encoder::X264);
        }
        // Each corner has its own colour, so a shifted or padded picture shows.
        let quarters = painted(size, |x, y| match (x < size.0 / 2, y < size.1 / 2) {
            (true, true) => RED,
            (false, true) => GREEN,
            (true, false) => BLUE,
            (false, false) => WHITE,
        });
        movie.show(&quarters, 0).unwrap();
        movie.show(&quarters, 100 * MS).unwrap();
        movie.finish(200 * MS).unwrap();

        let info = probe(&path).unwrap();
        assert_eq!(
            (info.width, info.height, info.duration_ms),
            (size.0, size.1, 200)
        );
        let frame = &frames_at(&path, &[150], 0).unwrap()[0];
        assert_eq!((frame.width, frame.height), size);
        for (x, y, colour) in [
            (2, 2, RED),
            (size.0 - 3, 2, GREEN),
            (2, size.1 - 3, BLUE),
            (size.0 - 3, size.1 - 3, WHITE),
        ] {
            let at = (y * size.0 + x) as usize * 4;
            let seen = &frame.rgba[at..at + 3];
            let close = seen.iter().zip(colour).all(|(a, b)| a.abs_diff(b) <= 12);
            assert!(close, "{seen:?} is not {colour:?} at {x},{y} of {size:?}");
        }
    }
}

#[test]
fn only_small_pictures_prefer_the_cpu() {
    use Encoder::{Nvenc, Vaapi, X264};
    assert_eq!(
        Encoder::order(&Encoder::ALL, (3440, 200)),
        [X264, Nvenc, Vaapi]
    );
    assert_eq!(Encoder::order(&Encoder::ALL, (256, 256)), Encoder::ALL);
    assert_eq!(Encoder::order(&[Nvenc], (64, 64)), [Nvenc]);
}

/// Ten seconds, red then blue from 6 s, as a killed process leaves them.
fn killed_movie(path: &Path) {
    let tracks = [AudioFormat {
        channels: 1,
        title: "Microphone",
    }];
    let file = File::create(path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &tracks).unwrap();
    for tenth in 0..100 {
        let colour = if tenth < 60 { RED } else { BLUE };
        movie.show(&solid(colour), tenth * 100 * MS).unwrap();
        movie
            .hear(0, &vec![0.1; SAMPLE_RATE as usize / 10])
            .unwrap();
        movie.release(tenth * 100 * MS).unwrap();
    }
    // Dropped without `finish`: the file ends wherever writing got to.
}

#[test]
fn a_killed_recording_is_recovered_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("killed.mp4");
    killed_movie(&path);
    let whole = std::fs::read(&path).unwrap();
    // A write can stop anywhere, also inside the last fragment.
    for kept in [whole.len(), whole.len() - 300] {
        std::fs::write(&path, &whole[..kept]).unwrap();
        let info = recover(&path).unwrap();
        assert!(info.duration_ms >= 7_500, "{info:?}");
        assert_eq!(info.audio[0].title.as_deref(), Some("Microphone"));
        assert_eq!(probe(&path).unwrap(), info);
        let frames = frames_at(&path, &[7_000, 5_950, 100, 6_050], 0).unwrap();
        for (frame, colour) in frames.iter().zip([BLUE, RED, RED, BLUE]) {
            assert_colour(frame, colour);
        }

        let recovered = std::fs::read(&path).unwrap();
        assert_eq!(recover(&path).unwrap(), info);
        assert_eq!(std::fs::read(&path).unwrap(), recovered, "kept as it is");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

#[test]
fn recovery_leaves_finished_and_hopeless_files_alone() {
    let directory = tempfile::tempdir().unwrap();
    let finished = colour_movie(directory.path());
    let hopeless = directory.path().join("hopeless.mp4");
    std::fs::write(&hopeless, &std::fs::read(&finished).unwrap()[..60]).unwrap();
    for (path, works) in [(&finished, true), (&hopeless, false)] {
        let before = std::fs::read(path).unwrap();
        assert_eq!(recover(path).is_ok(), works);
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
}

#[test]
fn a_cancelled_export_ends_at_once_and_leaves_nothing_behind() {
    let directory = tempfile::tempdir().unwrap();
    let movie = colour_movie(directory.path());
    for format in [ExportFormat::Gif, ExportFormat::Webm] {
        let output = directory.path().join("out");
        let cancel = CancellationToken::new();
        let mut reports = 0;
        let result = export(&movie, format, &output, &cancel, |_| {
            reports += 1;
            cancel.cancel();
        });
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(reports, 1, "nothing was done after cancelling");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

/// An engine fed by hand instead of by a screen and `parec`.
struct Driven {
    control: Arc<Control>,
    inputs: Inbox,
    clock: SharedClock,
    engine: JoinHandle<anyhow::Result<Option<Recording>>>,
    events: Receiver<Event>,
}

/// An engine for an x264 movie and a narration, on disks with room for so many
/// bytes.
pub(super) fn build_engine(
    directory: &Path,
    format: VideoFormat,
    (movie_room, narration_room): (u64, u64),
    sources: &[Source],
    hold: bool,
) -> (Engine, Inbox, SharedClock, Receiver<Event>) {
    let movie_path = directory.join("movie.mp4");
    let layout = audio_layout(sources);
    let formats: Vec<_> = layout.iter().map(AudioTrack::format).collect();
    let disk = |path: &Path, room| SmallDisk {
        file: File::create(path).unwrap(),
        room,
    };
    let file = disk(&movie_path, movie_room);
    let movie = Movie::create(file, format, &[Encoder::X264], None, &formats).unwrap();
    let narration = sources.contains(&Source::Microphone).then(|| {
        let path = directory.join("audio.wav");
        let narration = Narration::on(disk(&path, narration_room)).unwrap();
        (narration, path)
    });
    let (inputs, engine_inputs) = inbox();
    let (sender, events) = channel();
    let clock = SharedClock::default();
    let engine = Engine::new(Parts {
        movie,
        movie_path,
        narration,
        size: (format.width, format.height),
        layout,
        sources: sources.to_vec(),
        clock: clock.clone(),
        control: Control::new().unwrap(),
        listeners: Vec::new(),
        screen: std::thread::spawn(|| {}),
        events: sender,
        inputs: engine_inputs,
        hold,
    });
    (engine, inputs, clock, events)
}

impl Driven {
    fn new(directory: &Path, sources: &[Source], hold: bool, queued: Vec<Input>) -> Self {
        Self::on_disks(directory, (u64::MAX, u64::MAX), sources, hold, queued)
    }

    /// `queued` is waiting before the engine runs, as after a stall, and the
    /// disks of the movie and the narration take only so many bytes.
    fn on_disks(
        directory: &Path,
        rooms: (u64, u64),
        sources: &[Source],
        hold: bool,
        queued: Vec<Input>,
    ) -> Self {
        let (engine, inputs, clock, events) =
            build_engine(directory, format(), rooms, sources, hold);
        for input in queued {
            inputs.send(input);
        }
        Self {
            control: Arc::clone(&engine.control),
            inputs,
            clock,
            engine: std::thread::spawn(move || engine.run()),
            events,
        }
    }

    /// The handle a caller has.
    fn into_recorder(self) -> Recorder {
        Recorder {
            clock: self.clock,
            control: self.control,
            inputs: self.inputs,
            engine: Some(self.engine),
        }
    }

    fn stop(self, at_ns: u64) -> anyhow::Result<Option<Recording>> {
        self.inputs.send(Input::Stop { at_ns });
        self.engine.join().unwrap()
    }
}

fn picture(colour: [u8; 3], at_ns: u64) -> Input {
    Input::Picture(Picture {
        frame: solid(colour),
        at_ns,
    })
}

/// Ten milliseconds of a steady 0.25 ending at `at_ns`.
fn sound(at_ns: u64) -> Input {
    Input::Heard(
        Source::Microphone,
        Heard::Chunk(Chunk {
            samples: vec![0.25; SAMPLE_RATE as usize / 100],
            arrived_ns: at_ns,
            stream: 1,
        }),
    )
}

#[test]
fn sound_that_waited_out_a_stall_is_not_replaced_by_silence() {
    let directory = tempfile::tempdir().unwrap();
    let now = monotonic_ns();
    let start = now - 10_000 * MS;
    let mut queued = vec![picture(RED, start)];
    queued.extend((1..=1_010).map(|n| sound(start + n * 10 * MS)));
    let driven = Driven::new(directory.path(), &[Source::Microphone], false, queued);
    let done = driven.stop(now).unwrap().unwrap();
    assert!(done.duration_ms.abs_diff(10_000) <= 1);
    let wav = std::fs::read(done.narration.unwrap()).unwrap();
    let samples = wav[44..].as_chunks::<2>().0;
    let quiet = samples
        .iter()
        .filter(|sample| i16::from_le_bytes(**sample) < 4_000)
        .count();
    assert!(quiet < 16_000 / 20, "{} ms of silence", quiet / 16);
}

#[test]
fn only_what_a_source_gave_counts_as_sound() {
    let given = |samples: f32, from: u64| {
        move |start: u64| -> Vec<Input> {
            (from..from + 100)
                .map(|n| {
                    Input::Heard(
                        Source::Microphone,
                        Heard::Chunk(Chunk {
                            samples: vec![samples; SAMPLE_RATE as usize / 100],
                            arrived_ns: start + (n + 1) * 10 * MS,
                            stream: 1,
                        }),
                    )
                })
                .collect()
        }
    };
    let nothing = |_: u64| {
        let error = "it is gone".to_owned();
        vec![Input::Heard(Source::Microphone, Heard::Lost(error))]
    };
    type Given<'a> = &'a dyn Fn(u64) -> Vec<Input>;
    let cases: [(&str, Given, bool); 3] = [
        ("a quiet room", &given(0.0, 0), true),
        ("a source that never works", &nothing, false),
        ("sound from after the end", &given(0.25, 310), false),
    ];
    for (name, given, expected) in cases {
        let directory = tempfile::tempdir().unwrap();
        let start = monotonic_ns() - 10_000 * MS;
        let mut queued = vec![picture(RED, start)];
        queued.extend(given(start));
        let driven = Driven::new(directory.path(), &[Source::Microphone], false, queued);
        let done = driven.stop(start + 3_000 * MS).unwrap().unwrap();
        assert_eq!(done.has_sound, expected, "{name}");
        assert_eq!(done.audio_tracks.len(), 1, "{name}");
    }
}

/// Pictures no encoder can shrink, so that most of the file is one track.
fn noise(seed: u32) -> Frame {
    painted((WIDTH, HEIGHT), |x, y| {
        let mixed = (x + y * WIDTH + seed * 7_919).wrapping_mul(2_654_435_761);
        [(mixed >> 24) as u8, (mixed >> 16) as u8, (mixed >> 8) as u8]
    })
}

#[test]
fn any_torn_end_is_recovered() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("torn.mp4");
    let tracks = [AudioFormat {
        channels: 1,
        title: "Microphone",
    }];
    let file = File::create(&path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &tracks).unwrap();
    for tenth in 0..80 {
        movie
            .show(&noise(tenth), u64::from(tenth) * 100 * MS)
            .unwrap();
        movie
            .hear(0, &vec![0.1; SAMPLE_RATE as usize / 10])
            .unwrap();
        movie.release(u64::from(tenth) * 100 * MS).unwrap();
    }
    drop(movie);
    let whole = std::fs::read(&path).unwrap();
    let mut last = 0;
    for percent in (45..100).step_by(4) {
        std::fs::write(&path, &whole[..whole.len() * percent / 100]).unwrap();
        let info = recover(&path).unwrap_or_else(|err| panic!("cut to {percent}%: {err:#}"));
        assert!(info.duration_ms >= last, "{percent}%: {info:?}");
        last = info.duration_ms;
        assert_eq!(probe(&path).unwrap(), info);
        // What it says it holds can be read to the end.
        let end = &frames_at(&path, &[info.duration_ms - 1], 0).unwrap()[0];
        assert_eq!((end.width, end.height), (WIDTH, HEIGHT));
    }
    assert!(last > 5_000, "only {last} ms of 8 s");
}

#[test]
fn an_export_is_private_and_touches_no_other_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let movie = colour_movie(directory.path());
    let other = directory.path().join(".out.gif.partial");
    std::fs::write(&other, "someone else's").unwrap();
    let output = directory.path().join("out.gif");
    let cancel = CancellationToken::new();
    export(&movie, ExportFormat::Gif, &output, &cancel, |_| {}).unwrap();
    assert_eq!(std::fs::read(&other).unwrap(), b"someone else's");
    let mode = output.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_recording_paused_from_its_start_holds_nothing_from_before_the_resume() {
    let directory = tempfile::tempdir().unwrap();
    let start = monotonic_ns();
    let queued = vec![picture(RED, start), picture(RED, start + 16 * MS)];
    let driven = Driven::new(directory.path(), &[], true, queued);
    let started = driven.events.recv().unwrap();
    assert_eq!(started, Event::Started { start_ns: start });
    // The caller is slow to pause, and resumes before the recorder has even
    // looked at what it held back.
    std::thread::sleep(Duration::from_millis(150));
    let resumed = monotonic_ns();
    driven.clock.pause(start).unwrap();
    driven.clock.resume(resumed).unwrap();
    driven.inputs.send(Input::Begin);
    driven.inputs.send(picture(BLUE, resumed + 5 * MS));
    let done = driven.stop(resumed + 300 * MS).unwrap().unwrap();
    assert_eq!((done.duration_ms, done.pictures), (300, 1));
    for frame in frames_at(&done.movie, &[0, 1, 10, 299], 0).unwrap() {
        assert_colour(&frame, BLUE);
    }
}

#[test]
fn a_recording_that_never_resumed_leaves_no_files() {
    let directory = tempfile::tempdir().unwrap();
    let start = monotonic_ns();
    let queued = vec![picture(RED, start)];
    let driven = Driven::new(directory.path(), &[Source::Microphone], true, queued);
    driven.events.recv().unwrap();
    driven.clock.pause(start).unwrap();
    driven.inputs.send(Input::Begin);
    assert!(driven.stop(monotonic_ns()).is_err());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn what_was_held_back_is_recorded_once_begun() {
    let directory = tempfile::tempdir().unwrap();
    let start = monotonic_ns();
    let queued = vec![picture(RED, start), picture(BLUE, start + 100 * MS)];
    let driven = Driven::new(directory.path(), &[], true, queued);
    driven.events.recv().unwrap();
    driven.inputs.send(Input::Begin);
    let done = driven.stop(start + 200 * MS).unwrap().unwrap();
    let frames = frames_at(&done.movie, &[0, 99, 101], 0).unwrap();
    for (frame, colour) in frames.iter().zip([RED, RED, BLUE]) {
        assert_colour(frame, colour);
    }
}

#[test]
fn sound_nobody_takes_is_bounded_and_does_not_block_commands() {
    let (inbox, outbox) = inbox();
    let chunk = SAMPLE_RATE as usize / 100;
    for n in 0..MOST_QUEUED / chunk + 1_000 {
        inbox.send(sound(n as u64));
    }
    inbox.send(Input::Cancel);
    let mut chunks = 0;
    while let Some(Input::Heard(..)) = outbox.recv() {
        chunks += 1;
    }
    assert_eq!(chunks, MOST_QUEUED / chunk);
    // Taking it out makes room again.
    inbox.send(sound(0));
    assert!(matches!(outbox.recv(), Some(Input::Heard(..))));
}

/// Nothing in the file is cut off.
fn assert_whole(path: &Path) {
    let length = path.metadata().unwrap().len();
    let boxes = scan(path).unwrap();
    assert!(!boxes.unfinished || boxes.complete == length, "a torn end");
}

/// Pictures and sound of `tenths` tenths of a second.
fn recorded(start: u64, tenths: u64) -> Vec<Input> {
    (0..tenths)
        .flat_map(|tenth| {
            let at = start + tenth * 100 * MS;
            let shown = Input::Picture(Picture {
                frame: noise(tenth as u32),
                at_ns: at,
            });
            std::iter::once(shown).chain((1..=10).map(move |n| sound(at + n * 10 * MS)))
        })
        .collect()
}

#[test]
fn a_disk_that_fills_up_leaves_a_whole_movie_and_the_reason() {
    let start = monotonic_ns() - 6_000 * MS;
    let record = |directory: &Path, room| {
        let queued = recorded(start, 55);
        let sources = [Source::Microphone];
        let driven = Driven::on_disks(directory, (room, u64::MAX), &sources, false, queued);
        driven.stop(start + 5_500 * MS).unwrap().unwrap()
    };
    let directory = tempfile::tempdir().unwrap();
    let size = record(directory.path(), u64::MAX).size_bytes;
    // The last does not even have room for the end of the movie.
    for room in [size / 5, size / 2, size * 9 / 10, size - 100] {
        let directory = tempfile::tempdir().unwrap();
        let done = record(directory.path(), room);
        let reason = done.ended_early.unwrap();
        assert!(reason.contains("No space left"), "{reason}");
        assert_whole(&done.movie);
        let info = probe(&done.movie).unwrap();
        assert_eq!(info.duration_ms, done.duration_ms);
        let expected = 5_500 * room / size;
        assert!(
            info.duration_ms + 800 >= expected && info.duration_ms <= 5_500,
            "{room} of {size}: {info:?}"
        );
        frames_every(&done.movie, 100, 64).unwrap();
    }
}

#[test]
fn a_torn_movie_plays_even_without_room_to_finish_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("killed.mp4");
    killed_movie(&path);
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&path, &whole[..whole.len() - 300]).unwrap();
    let cut = recover_on_a_full_disk(&path).unwrap();
    assert!(cut.unfinished && cut.duration_ms > 9_000, "{cut:?}");
    assert_whole(&path);
    // Later there is room.
    let finished = recover(&path).unwrap();
    assert!(!finished.unfinished);
    assert_eq!(finished.duration_ms, cut.duration_ms);
}

#[test]
fn what_the_caller_never_allowed_is_not_kept() {
    for stop in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let start = monotonic_ns();
        let mut queued = vec![picture(RED, start)];
        queued.extend((1..=20).map(|n| sound(start + n * 10 * MS)));
        let driven = Driven::new(directory.path(), &[Source::Microphone], true, queued);
        driven.events.recv().unwrap();
        let recorder = driven.into_recorder();
        if stop {
            let err = recorder.stop(monotonic_ns()).unwrap_err();
            assert!(err.to_string().contains("nothing was recorded"), "{err}");
        } else {
            drop(recorder);
        }
        let left: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "stopped: {stop}, left {left:?}");
    }
}

#[test]
fn a_source_that_never_starts_does_not_keep_the_rest_off_the_disk() {
    // The engine also gets no time to run for a while.
    for stall in [None, Some(400..1_300)] {
        let directory = tempfile::tempdir_in("/dev/shm").unwrap();
        let sources = [Source::Desktop, Source::Microphone];
        let (mut engine, _clock) = simulated(directory.path(), &sources);
        engine.take(picture(RED, START)).unwrap();
        for ms in (0..=1_500).step_by(50) {
            if stall.as_ref().is_none_or(|stall| !stall.contains(&ms)) {
                let now = START + ms * MS;
                engine.advance(now, now, true).unwrap();
            }
        }
        let movie = directory.path().join("movie.mp4");
        await_quiet(&movie);
        let left = directory.path().join("left.mp4");
        std::fs::copy(&movie, &left).unwrap();
        let info = recover(&left).unwrap();
        assert!(info.duration_ms >= 800, "stall {stall:?}: {info:?}");
    }
}

/// Sound of this strength, a second of it ending at `at_ns`.
fn loud(at_ns: u64, strength: f32) -> Vec<Input> {
    (1..=100)
        .map(|n| {
            Input::Heard(
                Source::Microphone,
                Heard::Chunk(Chunk {
                    samples: vec![strength; SAMPLE_RATE as usize / 100],
                    arrived_ns: at_ns - (100 - n) * 10 * MS,
                    stream: 1,
                }),
            )
        })
        .collect()
}

#[test]
fn a_stop_in_the_past_takes_back_what_was_already_written() {
    let directory = tempfile::tempdir().unwrap();
    let start = monotonic_ns() - 5_000 * MS;
    let mut queued = Vec::new();
    for second in 0..4 {
        // The user asks for the stop at 2 s; blue and loud come after it.
        let (colour, strength) = if second < 2 { (RED, 0.1) } else { (BLUE, 0.8) };
        for tenth in 0..10 {
            let at = start + second * 1_000 * MS + tenth * 100 * MS;
            queued.push(picture(colour, at));
        }
        queued.extend(loud(start + (second + 1) * 1_000 * MS, strength));
    }
    let driven = Driven::new(directory.path(), &[Source::Microphone], false, queued);
    // Everything is encoded and in the file by the time the stop comes.
    let movie = directory.path().join("movie.mp4");
    let waiting = std::time::Instant::now();
    while probe(&movie).map_or(0, |info| info.duration_ms) <= 3_500 {
        assert!(waiting.elapsed() < Duration::from_secs(30), "still missing");
        std::thread::sleep(Duration::from_millis(50));
    }
    let done = driven.stop(start + 2_000 * MS).unwrap().unwrap();

    let info = probe(&done.movie).unwrap();
    assert_eq!((done.duration_ms, info.duration_ms), (2_000, 2_000));
    assert!(!info.unfinished);
    let sound = info.audio[0].duration_ms;
    assert!((1_935..=2_000).contains(&sound), "{sound} ms of sound");
    for frame in frames_every(&done.movie, 50, 0).unwrap() {
        assert_colour(&frame, RED);
    }
    // Nor is it in parts of the file that no reader shows.
    let mut input = super::decode::Input::open(&done.movie).unwrap();
    let mut packet = Packet::new().unwrap();
    let mut told = 0;
    while input.read(&mut packet).unwrap() {
        // SAFETY: the packet was just read.
        told += unsafe { (*packet.as_ptr()).size } as u64;
    }
    let untold = done.size_bytes - told;
    assert!(untold < 6_000, "{untold} bytes besides pictures and sound");

    let wav = std::fs::read(done.narration.unwrap()).unwrap();
    assert_eq!(wav.len(), 44 + 2 * 16_000 * 2);
    let loudest = wav[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample))
        .max();
    // The filter leans on half a millisecond from after the stop.
    assert!(
        wav[44..44 + 2 * 31_980]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|sample| i16::from_le_bytes(*sample) < 4_000),
        "{loudest:?}"
    );
}

#[test]
fn a_cut_without_room_keeps_whole_fragments_from_before_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cut.mp4");
    let file = File::create(&path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &[]).unwrap();
    for tenth in 0..40 {
        let colour = if tenth < 20 { RED } else { BLUE };
        movie.show(&solid(colour), tenth * 100 * MS).unwrap();
    }
    let marks = movie.finish_in_fragments(4_000 * MS).0;
    let info = cut_without_room(&path, &marks, 2_000 * MS).unwrap().info;
    assert!(
        info.unfinished && (1_500..=2_000).contains(&info.duration_ms),
        "{info:?}"
    );
    assert_whole(&path);
    for frame in frames_every(&path, 100, 0).unwrap() {
        assert_colour(&frame, RED);
    }
}

/// When recordings on simulated time start.
const START: u64 = 1_000_000 * MS;

/// An engine on simulated time.
fn simulated(directory: &Path, sources: &[Source]) -> (Engine, SharedClock) {
    let rooms = (u64::MAX, u64::MAX);
    let (engine, _, clock, _) = build_engine(directory, format(), rooms, sources, false);
    (engine, clock)
}

/// A steadily moving screen, `during` these milliseconds.
fn move_for(engine: &mut Engine, colour: [u8; 3], during: std::ops::Range<u64>) {
    for ms in during.step_by(10) {
        let now = START + ms * MS;
        engine.take(picture(colour, now)).unwrap();
        engine.take(sound(now)).unwrap();
        engine.advance(now, now, true).unwrap();
    }
}

#[test]
fn a_stop_that_comes_a_little_late_needs_no_copy() {
    use std::os::unix::fs::MetadataExt as _;
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let file = directory.path().join("movie.mp4");
    let (mut engine, _clock) = simulated(directory.path(), &[Source::Microphone]);
    move_for(&mut engine, RED, 0..900);
    move_for(&mut engine, BLUE, 900..1_000);
    let before = file.metadata().unwrap().ino();
    let done = engine.end(START + 900 * MS, None).unwrap();
    assert_eq!(
        file.metadata().unwrap().ino(),
        before,
        "the movie was copied"
    );
    assert_eq!(done.duration_ms, 900);
    assert!(probe(&file).unwrap().duration_ms.abs_diff(900) <= 1);
    for frame in frames_every(&file, 20, 0).unwrap() {
        assert_colour(&frame, RED);
    }
}

#[test]
fn a_pause_that_comes_a_little_late_leaves_no_trace_of_it() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut engine, clock) = simulated(directory.path(), &[Source::Microphone]);
    move_for(&mut engine, RED, 0..500);
    move_for(&mut engine, BLUE, 500..600);
    clock.pause(START + 500 * MS).unwrap();
    move_for(&mut engine, BLUE, 600..750);
    clock.resume(START + 750 * MS).unwrap();
    move_for(&mut engine, WHITE, 750..1_150);
    let done = engine.end(START + 1_150 * MS, None).unwrap();
    assert_eq!(done.duration_ms, 900);
    for frame in frames_every(&done.movie, 10, 0).unwrap() {
        assert_colour(&frame, if frame.t < 500 { RED } else { WHITE });
    }
}

/// A picture that tells which one it is, `number` times 100 ms into a test.
fn numbered(number: u64, start: u64) -> Input {
    picture([(number * 8) as u8; 3], start + number * 100 * MS)
}

fn number_of(frame: &crate::capture::model::Frame) -> u64 {
    let centre = (frame.height / 2 * frame.width + frame.width / 2) as usize * 4;
    (u64::from(frame.rgba[centre]) + 4) / 8
}

/// Waits until the engine has nothing more to write.
pub(super) fn await_quiet(file: &Path) {
    let mut before = (0, std::time::Instant::now());
    while before.1.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(20));
        let length = file.metadata().unwrap().len();
        if length != before.0 {
            before = (length, std::time::Instant::now());
        }
    }
}

struct Ending {
    name: &'static str,
    /// When the stop is asked for, in microseconds from the start.
    stop_us: u64,
    /// From when to when it was paused.
    pause_us: Option<(u64, u64)>,
    /// How much of what they would take the disks have room for, in percent.
    movie_room: u64,
    narration_room: u64,
}

/// Records 3 s of pictures every 100 ms and steady sound, and goes on until all
/// of it is in the files or a disk is full.
fn record_for_3_s(
    directory: &Path,
    rooms: (u64, u64),
    start: u64,
    pause: Option<(u64, u64)>,
) -> (Engine, CaptureClock, Option<anyhow::Error>) {
    let sources = [Source::Microphone];
    let (mut engine, _, clock, _) = build_engine(directory, format(), rooms, &sources, false);
    let full = rooms != (u64::MAX, u64::MAX);
    let mut failure = None;
    for number in 0u64.. {
        let at = start + number * 100 * MS;
        let mut step = || {
            if number < 30 {
                engine.take(numbered(number, start))?;
            }
            for n in 1..=10 {
                engine.take(sound(at + n * 10 * MS))?;
            }
            engine.advance(at + 100 * MS, at + 100 * MS, true)
        };
        failure = step().err();
        if let Some((from, to)) = pause.filter(|_| number == 0) {
            clock.pause(from).unwrap();
            clock.resume(to).unwrap();
        }
        // Writing takes its own time, and only a later write tells it failed.
        std::thread::sleep(Duration::from_millis(1));
        if failure.is_some() || (!full && number == 40) {
            break;
        }
        assert!(number < 2_000, "the disk was large enough");
    }
    (engine, clock.get().unwrap(), failure)
}

impl Ending {
    /// Records 3 s of pictures every 100 ms and steady sound, all of which is
    /// in the files by the time of the stop, and checks what is left.
    fn check(&self, (movie_size, narration_size): (u64, u64)) {
        let name = self.name;
        let directory = tempfile::tempdir_in("/dev/shm").unwrap();
        let start = 1_000_000 * MS;
        let room = |percent, size: u64| match percent {
            100 => u64::MAX,
            percent => size * percent / 100,
        };
        let rooms = (
            room(self.movie_room, movie_size),
            room(self.narration_room, narration_size),
        );
        let pause = self
            .pause_us
            .map(|(from, to)| (start + from * 1_000, start + to * 1_000));
        let (engine, clock, failure) = record_for_3_s(directory.path(), rooms, start, pause);
        let stop = start + self.stop_us * 1_000;
        let done = engine.end(stop, failure).unwrap();

        let end_ns = clock.elapsed_ns(stop);
        let shown: Vec<(u64, u64)> = (0..30)
            .filter_map(|number| Some((clock.at_ns(start + number * 100 * MS)?, number)))
            .filter(|(at, _)| *at < end_ns)
            .collect();
        let full = self.movie_room < 100 || self.narration_room < 100;
        assert_eq!(
            done.ended_early.is_some(),
            full,
            "{name}: {:?}",
            done.ended_early
        );

        let info = probe(&done.movie).unwrap();
        let end_ms = end_ns / 1_000_000;
        assert!(
            info.duration_ms.abs_diff(end_ms) <= 1,
            "{name}: {info:?} not {end_ms}"
        );
        assert!(
            done.duration_ms.abs_diff(info.duration_ms) <= 1,
            "{name}: {}",
            done.duration_ms
        );
        assert!(!info.unfinished, "{name}");
        assert_eq!(done.pictures, shown.len() as u64, "{name}: pictures");
        let sound_ms = info.audio[0].duration_ms;
        assert!(
            (end_ms - 50..=end_ms + 1).contains(&sound_ms),
            "{name}: {sound_ms} ms of sound"
        );

        let times: Vec<u64> = (0..end_ms).step_by(20).chain([end_ms - 1]).collect();
        for frame in frames_at(&done.movie, &times, 0).unwrap() {
            // At a change, rounding to milliseconds decides.
            let from = frame.t * 1_000_000;
            let fits = [from, from + 1_000_000].map(|at| {
                let shown = shown.iter().rev().find(|(shown, _)| *shown <= at);
                shown.unwrap().1
            });
            let number = number_of(&frame);
            assert!(fits.contains(&number), "{name}: {number} at {} ms", frame.t);
        }

        let wav = std::fs::read(done.narration.unwrap()).unwrap();
        let samples = (end_ns * 16_000 / 1_000_000_000) as usize;
        assert_eq!(
            (wav.len() - 44) / 2,
            samples,
            "{name}: samples of narration"
        );
        let told = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(
            told,
            samples * 2,
            "{name}: what the narration says it holds"
        );
    }
}

#[test]
fn every_file_ends_where_the_recording_was_stopped() {
    let ending = |name, stop_us| Ending {
        name,
        stop_us,
        pause_us: None,
        movie_room: 100,
        narration_room: 100,
    };
    let paused = |name, stop_us| Ending {
        pause_us: Some((1_500_750, 2_000_000)),
        ..ending(name, stop_us)
    };
    let endings = [
        ending("on a picture", 1_000_000),
        ending("just after a picture", 1_010_000),
        ending("just before a picture", 990_000),
        ending("within a millisecond", 1_000_750),
        ending("at the end of a fragment", 1_200_000),
        ending("after the last picture, before the last sound", 2_950_000),
        ending("with the last sound", 3_000_000),
        paused("inside a pause", 1_700_000),
        paused("after a pause", 2_450_000),
        Ending {
            movie_room: 85,
            ..ending("before the movie's disk was full", 1_010_000)
        },
        Ending {
            narration_room: 85,
            ..ending("before the narration's disk was full", 1_010_000)
        },
        Ending {
            movie_room: 55,
            ..paused("inside a pause before the disk was full", 1_700_000)
        },
    ];
    let sizes = {
        let directory = tempfile::tempdir_in("/dev/shm").unwrap();
        let room = (u64::MAX, u64::MAX);
        let (engine, ..) = record_for_3_s(directory.path(), room, 1_000_000 * MS, None);
        let done = engine.end(1_003_000 * MS, None).unwrap();
        let narration = done.narration.unwrap().metadata().unwrap().len();
        (done.size_bytes, narration)
    };
    std::thread::scope(|scope| {
        for ending in &endings {
            scope.spawn(move || ending.check(sizes));
        }
    });
}

/// Pictures every 100 ms for `tenths` tenths of a second, in fragments.
fn fragments(path: &Path, tenths: u64) -> Vec<Mark> {
    let file = File::create(path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &[]).unwrap();
    for tenth in 0..tenths {
        let shade = (tenth * 8) as u8;
        movie.show(&solid([shade; 3]), tenth * 100 * MS).unwrap();
    }
    let (marks, written) = movie.finish_in_fragments(tenths * 100 * MS);
    written.unwrap();
    marks
}

#[test]
fn a_fragment_that_ends_with_the_stop_is_kept_without_room_for_a_copy() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("movie.mp4");
    let marks = fragments(&path, 10);
    let first = marks[0];
    assert_eq!(first.picture_end, 18_000);
    let cut = cut_without_room(&path, &marks, 200 * MS).unwrap();
    assert_eq!((cut.info.duration_ms, cut.pictures), (200, 2));
    assert!(cut.info.unfinished);
    assert_whole(&path);
}

#[test]
fn a_copy_that_came_out_short_does_not_replace_the_movie() {
    use std::os::unix::fs::MetadataExt as _;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("movie.mp4");
    let marks = fragments(&path, 28);
    // Damage in the middle reads like the end of the file.
    let mut bytes = std::fs::read(&path).unwrap();
    let damaged = marks[4].length as usize;
    bytes[damaged..damaged + 4].fill(0xff);
    std::fs::write(&path, &bytes).unwrap();
    let before = path.metadata().unwrap().ino();
    for stop_ms in [2_500, 1_300] {
        let left = cut(&path, &marks, stop_ms * MS).unwrap();
        let after = path.metadata().unwrap();
        assert_eq!(after.ino(), before, "a short copy replaced the movie");
        // What is reported is what a reader gets to see, and that it is less.
        assert!(left.failure.is_some());
        let mut reader = super::decode::VideoReader::open(&path).unwrap();
        let mut seen = 0;
        while reader.next_frame().unwrap().is_some() {
            seen += 1;
        }
        assert_eq!((left.pictures, left.info.duration_ms), (seen, seen * 100));
    }
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn a_picture_stamped_with_the_stop_is_not_kept() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut engine, _clock) = simulated(directory.path(), &[]);
    // The last one belongs to the very moment of the stop, and none follow.
    for number in 0..=10 {
        engine.take(numbered(number, START)).unwrap();
    }
    let stop = START + 1_000 * MS;
    // Time to encode it, but not to put it in the file.
    engine
        .advance(stop + 60 * MS, stop + 60 * MS, true)
        .unwrap();
    let done = engine.end(stop, None).unwrap();
    assert_eq!((done.duration_ms, done.pictures), (1_000, 10));
    let frames = frames_at(&done.movie, &[5_000], 0).unwrap();
    assert_eq!(number_of(&frames[0]), 9);
}

#[test]
fn the_last_picture_lasts_to_the_end_of_a_cut() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("movie.mp4");
    let tracks = [AudioFormat {
        channels: 1,
        title: "Microphone",
    }];
    let file = File::create(&path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &tracks).unwrap();
    movie.show(&solid(RED), 0).unwrap();
    movie.show(&solid(BLUE), 100 * MS).unwrap();
    // Only the sound has gone past the stop.
    movie.hear(0, &vec![0.1; SAMPLE_RATE as usize]).unwrap();
    let marks = movie.finish_in_fragments(500 * MS).0;
    let info = cut(&path, &marks, 500 * MS).unwrap().info;
    assert_eq!(info.duration_ms, 500);
    assert!(info.audio[0].duration_ms <= 500, "{info:?}");
}

#[test]
fn a_narration_is_cut_even_when_its_disk_is_full() {
    let second = vec![0.1; SAMPLE_RATE as usize];
    // Room for all that was written but nothing more, for the first second and
    // a part of the next, and for no sound at all.
    for (room, kept_ms) in [(44 + 2 * 31_985, 1_000), (44 + 2 * 20_000, 999), (44, 0)] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audio.wav");
        let file = File::create(&path).unwrap();
        let mut narration = Narration::on(SmallDisk { file, room }).unwrap();
        let _ = narration.push(&second);
        let _ = narration.push(&second);
        let _ = narration.finish_at(1_000 * MS);
        let wav = std::fs::read(&path).unwrap();
        let told = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(told + 44, wav.len(), "room for {room}");
        assert_eq!(told / 32, kept_ms, "room for {room}");
    }
}

#[test]
fn a_picture_at_the_stop_is_cut_even_if_it_was_shown_for_a_moment() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("movie.mp4");
    let file = File::create(&path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &[]).unwrap();
    movie.show(&solid(RED), 0).unwrap();
    movie.show(&solid(BLUE), 1_000 * MS).unwrap();
    // A pause one tick of the movie's clock later wrote it.
    movie.flush(1_000 * MS + 11_200, None).unwrap();
    assert!(movie.is_past(1_000 * MS));
    let (marks, _) = movie.finish_in_fragments(1_000 * MS);
    let left = cut(&path, &marks, 1_000 * MS).unwrap();
    assert_eq!((left.info.duration_ms, left.pictures), (1_000, 1));
    assert_colour(&frames_at(&path, &[5_000], 0).unwrap()[0], RED);
}

#[test]
fn a_failed_encoder_does_not_cost_the_pictures_it_made() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("movie.mp4");
    let file = File::create(&path).unwrap();
    let mut movie = Movie::create(file, format(), &[Encoder::X264], None, &[]).unwrap();
    movie.show(&solid(RED), 0).unwrap();
    movie.show(&solid(BLUE), 50 * MS).unwrap();
    // It refuses to be finished a second time.
    movie.finish_encoder();
    let (marks, written) = movie.finish_in_fragments(100 * MS);
    assert!(written.is_err());
    let left = cut(&path, &marks, 100 * MS).unwrap();
    assert_eq!((left.info.duration_ms, left.pictures), (100, 2));
}

#[test]
fn the_last_picture_before_a_pause_lasts_until_the_next() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut engine, clock) = simulated(directory.path(), &[Source::Microphone]);
    for number in 0..=1 {
        engine.take(numbered(number, START)).unwrap();
    }
    // Late, so that picture 1 is taken back and 0 written as ending there.
    clock.pause(START + 90 * MS).unwrap();
    for ms in (100..=900).step_by(50) {
        if ms == 800 {
            clock.resume(START + ms * MS).unwrap();
        }
        // The compositor gives no picture before the stop.
        engine
            .advance(START + ms * MS, START + ms * MS, true)
            .unwrap();
    }
    let done = engine.end(START + 860 * MS, None).unwrap();
    assert_eq!((done.duration_ms, done.pictures), (150, 2));
    assert!(probe(&done.movie).unwrap().duration_ms.abs_diff(150) <= 1);
    for frame in frames_at(&done.movie, &[0, 89, 91, 149], 0).unwrap() {
        assert_eq!(number_of(&frame), 0, "at {} ms", frame.t);
    }
}
