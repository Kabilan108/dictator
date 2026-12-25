use std::fs::File;
use std::path::{Path, PathBuf};

use ffmpeg_sys_next as ff;
use tokio_util::sync::CancellationToken;

use super::ffi::Frame;
use super::movie::{AudioFormat, Movie, SAMPLE_RATE};
use super::screen::Crop;
use super::video::{Encoder, VideoFormat};
use super::*;
use crate::capture::model::Rect;
use crate::capture::protocol::ExportFormat;

const MS: u64 = 1_000_000;
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const RED: [u8; 3] = [230, 20, 20];
const GREEN: [u8; 3] = [20, 200, 40];
const BLUE: [u8; 3] = [30, 40, 220];
const WHITE: [u8; 3] = [240, 240, 240];

fn painted((width, height): (u32, u32), colour: impl Fn(u32, u32) -> [u8; 3]) -> Frame {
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
        let crop = Crop::new(region, output, (3440, 1440)).unwrap();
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
