//! Recordings with random pictures, sound, pauses and stops, on a clock that
//! only exists here. The engine, the muxer and the encoders are the real ones.
//!
//! The caller acts up to a second after the moment it means, and the engine
//! comes round at irregular times, sometimes only once in most of a second, and
//! does not always get through its queue. A run is told by its seed.

use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::mpsc::channel;

use ffmpeg_sys_next as ff;

use super::audio::{Chunk, Heard, Source};
use super::decode::VideoReader;
use super::engine::{End, Engine, Inbox, Input, Parts, SharedClock, inbox};
use super::ffi::{Frame, to_pts};
use super::movie::{Movie, SAMPLE_RATE};
use super::narration::Narration;
use super::screen::{Control, Picture};
use super::tests::{await_quiet, painted};
use super::video::VideoFormat;
use super::*;

const SEEDS: u64 = 400;
const MS: u64 = 1_000_000;
const START: u64 = 1_000_000 * MS;
/// How late a pause can come and still take its pictures back.
const HOLD: u64 = 200 * MS;
const SIDE: u32 = 64;
const QUIET: f32 = 0.2;
const LOUD: f32 = 0.9;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % limit.max(1)
    }

    fn within(&mut self, from: u64, to: u64) -> u64 {
        from + self.below(to - from)
    }

    fn one_in(&mut self, times: u64) -> bool {
        self.below(times) == 0
    }

    /// How long something takes to be handled: mostly within the hold.
    fn delay(&mut self) -> u64 {
        match self.below(4) {
            0 => self.below(20 * MS),
            1 | 2 => self.below(HOLD),
            _ => self.below(1_000 * MS),
        }
    }
}

/// Something the caller does, at the time it means and when it does it.
#[derive(Clone, Copy, Debug)]
struct Act {
    kind: ActKind,
    at: u64,
    done: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ActKind {
    Pause,
    Resume,
    Stop,
}

/// What happens in one recording, all decided beforehand.
#[derive(Debug)]
struct Script {
    acts: Vec<Act>,
    /// When each picture is stamped; its number is its place here.
    pictures: Vec<u64>,
    /// When the engine comes round, and whether it gets through its queue.
    wakes: Vec<(u64, bool)>,
}

impl Script {
    fn new(random: &mut Random) -> Self {
        // A fast screen, an ordinary one, or one that hardly changes.
        let steps = [(4, 25), (20, 120), (150, 900)][random.below(3) as usize];
        let first_wake = START + random.within(1, 40 * MS);
        let length = if random.one_in(6) {
            random.within(1, 70 * MS)
        } else {
            random.within(300 * MS, 3_500 * MS)
        };
        let stop = START + length;

        let mut acts: Vec<Act> = Vec::new();
        let mut done = first_wake + 1;
        let mut act = |acts: &mut Vec<Act>, kind, at: u64, delay: u64| {
            // Nothing can be asked for before the recording is known to run,
            // and what is asked for is done in order.
            done = done.max(at + delay);
            acts.push(Act { kind, at, done });
        };
        let mut at = START;
        for _ in 0..random.below(4) {
            at += random.below(length);
            if at >= stop {
                break;
            }
            let delay = random.delay();
            act(&mut acts, ActKind::Pause, at, delay);
            at += random.within(1, 600 * MS);
            if at >= stop {
                break;
            }
            let delay = if random.one_in(3) { 0 } else { random.delay() };
            act(&mut acts, ActKind::Resume, at, delay);
        }
        act(&mut acts, ActKind::Stop, stop, random.delay());
        let stopped = done;

        // The screen is captured from the start to when a pause is done, and
        // again from when a resume is.
        let mut pictures = Vec::new();
        let mut from = START;
        let mut captured = Vec::new();
        for act in &acts {
            match act.kind {
                ActKind::Pause => captured.push((from, act.done)),
                ActKind::Resume => {
                    // The compositor is not always quick to answer.
                    let answer = if random.one_in(4) { 700 * MS } else { 30 * MS };
                    from = act.done + random.below(answer);
                }
                ActKind::Stop if act.done > from => captured.push((from, act.done)),
                ActKind::Stop => {}
            }
        }
        for (from, to) in captured {
            let mut at = from;
            while at < to {
                pictures.push(at);
                at += random.within(steps.0 * MS, steps.1 * MS);
            }
        }
        // Some of what the caller means falls exactly on a picture.
        for index in 0..acts.len() {
            if random.one_in(4) {
                let low = index.checked_sub(1).map_or(START, |index| acts[index].at);
                let high = acts.get(index + 1).map_or(u64::MAX, |act| act.at);
                let act = &mut acts[index];
                let near = pictures
                    .iter()
                    .copied()
                    .filter(|at| *at > low && *at < high && *at <= act.done)
                    .min_by_key(|at| at.abs_diff(act.at));
                if let Some(at) = near {
                    act.at = at;
                }
            }
        }

        let mut wakes = vec![(first_wake, true)];
        let mut now = first_wake;
        while now < stopped {
            now += if random.one_in(12) {
                random.within(100 * MS, 1_000 * MS)
            } else {
                random.within(MS, 60 * MS)
            };
            wakes.push((now, !random.one_in(5)));
        }
        Self {
            acts,
            pictures,
            wakes,
        }
    }

    fn stop(&self) -> u64 {
        self.acts.last().unwrap().at
    }

    /// The pauses as from, to and when the engine could know of them.
    fn pauses(&self) -> Vec<(u64, u64, u64)> {
        let mut pauses = Vec::new();
        for act in &self.acts {
            match act.kind {
                ActKind::Pause => pauses.push((act.at, u64::MAX, act.done)),
                ActKind::Resume => pauses.last_mut().unwrap().1 = act.at,
                ActKind::Stop => {}
            }
        }
        pauses
    }

    /// Whether what is from `at` must not be recorded: it is from after the
    /// stop, or from a pause that came in time.
    fn is_forbidden(&self, at: u64) -> bool {
        at >= self.stop()
            || self
                .pauses()
                .iter()
                .any(|&(from, to, done)| done - from <= HOLD && (from..to).contains(&at))
    }
}

/// A picture that tells its number: sixteen squares, each one bit.
fn picture(number: usize) -> Frame {
    painted((SIDE, SIDE), |x, y| {
        let bit = y / 16 * 4 + x / 16;
        [if number >> bit & 1 == 1 { 220 } else { 30 }; 3]
    })
}

fn number_of(frame: &Frame) -> usize {
    let rows: Vec<&[u8]> = frame.rows(SIDE as usize).collect();
    (0..16)
        .filter(|bit| rows[bit / 4 * 16 + 8][bit % 4 * 16 + 8] > 125)
        .map(|bit| 1 << bit)
        .sum()
}

/// Ten milliseconds of sound that ends at `at`, loud where it is forbidden.
fn sound(script: &Script, at: u64) -> Input {
    let count = SAMPLE_RATE as u64 / 100;
    let samples = (0..count)
        .map(|n| at - (count - n) * 1_000_000_000 / u64::from(SAMPLE_RATE))
        .map(|at| if script.is_forbidden(at) { LOUD } else { QUIET })
        .collect();
    Input::Heard(
        Source::Microphone,
        Heard::Chunk(Chunk {
            samples,
            arrived_ns: at,
            stream: 1,
        }),
    )
}

fn engine(directory: &Path) -> (Engine, Inbox, SharedClock) {
    let movie_path = directory.join("movie.mp4");
    let layout = audio_layout(&[Source::Microphone]);
    let formats: Vec<_> = layout.iter().map(AudioTrack::format).collect();
    let format = VideoFormat {
        width: SIDE,
        height: SIDE,
        pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        fps: 60,
    };
    let file = File::create(&movie_path).unwrap();
    let movie = Movie::create(file, format, &[Encoder::X264], None, &formats).unwrap();
    let narration_path = directory.join("audio.wav");
    let narration = Narration::on(File::create(&narration_path).unwrap()).unwrap();
    let (inbox, inputs) = inbox();
    let clock = SharedClock::default();
    let engine = Engine::new(Parts {
        movie,
        movie_path,
        narration: Some((narration, narration_path)),
        size: (SIDE, SIDE),
        layout,
        sources: vec![Source::Microphone],
        clock: clock.clone(),
        control: Control::new().unwrap(),
        listeners: Vec::new(),
        screen: std::thread::spawn(|| {}),
        events: channel().0,
        inputs,
        hold: false,
    });
    (engine, inbox, clock)
}

/// Runs the script through the engine as its threads would.
fn record(script: &Script, random: &mut Random, directory: &Path) -> anyhow::Result<Recording> {
    let (mut engine, inbox, clock) = engine(directory);
    let stopped = script.acts.last().unwrap().done;
    // What gets to the engine, and when. A picture can be stamped a refresh
    // ahead, but comes after the ones before it.
    let mut coming = Vec::new();
    let mut before = 0;
    for (number, &at) in script.pictures.iter().enumerate() {
        let due = if number == 0 {
            at
        } else {
            at - 16 * MS + random.below(40 * MS)
        };
        before = before.max(due);
        coming.push((before, Some(number), at));
    }
    let heard = (START - 100 * MS..=stopped.max(script.stop() + 250 * MS)).step_by(10_000_000);
    coming.extend(heard.map(|at| (at, None, at)));
    coming.sort_by_key(|&(due, ..)| due);
    let mut coming: VecDeque<_> = coming.into();
    let input = |number: Option<usize>, at| match number {
        Some(number) => Input::Picture(Picture {
            frame: picture(number),
            at_ns: at,
        }),
        None => sound(script, at),
    };

    let mut acts: VecDeque<_> = script.acts.iter().copied().collect();
    for &(now, gets_through) in &script.wakes {
        while acts.front().is_some_and(|act| act.done <= now) {
            // The engine may be at work while the caller acts, so what it does
            // next can fall between two acts.
            let act = acts.pop_front().unwrap();
            match act.kind {
                ActKind::Pause => drop(clock.pause(act.at)?),
                ActKind::Resume => drop(clock.resume(act.at)?),
                ActKind::Stop => inbox.send(Input::Stop { at_ns: act.at }),
            }
        }
        let over = acts.is_empty();
        let until = if over { stopped } else { now };
        let mut most = if gets_through || over { usize::MAX } else { 3 };
        while most > 0 && coming.front().is_some_and(|&(due, ..)| due <= until) {
            let (_, number, at) = coming.pop_front().unwrap();
            assert!(engine.take(input(number, at))?.is_none());
            most -= 1;
        }
        if over {
            break;
        }
        engine.advance(now, most > 0)?;
    }
    // The engine waits for the last sound, and pictures on their way arrive.
    for (_, number, at) in coming {
        inbox.send(input(number, at));
    }
    let Some(End::Stop { at_ns }) = engine.take(Input::Stop {
        at_ns: script.stop(),
    })?
    else {
        panic!("the engine did not stop");
    };
    engine.end(at_ns, None)
}

fn check(seed: u64) {
    let mut random = Random(seed);
    let script = Script::new(&mut random);
    if std::env::var_os("RECORDER_SEED").is_some() {
        let ms = |at: u64| at.wrapping_sub(START) as i64 as f64 / 1e6;
        for act in &script.acts {
            eprintln!("{:?} at {} done {}", act.kind, ms(act.at), ms(act.done));
        }
        eprintln!(
            "pictures {:?}",
            script.pictures.iter().map(|at| ms(*at)).collect::<Vec<_>>()
        );
        eprintln!(
            "wakes {:?}",
            script
                .wakes
                .iter()
                .map(|(at, _)| ms(*at))
                .collect::<Vec<_>>()
        );
    }
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let done = record(&script, &mut random, directory.path());

    let mut clock = CaptureClock::new(START);
    for act in &script.acts {
        match act.kind {
            ActKind::Pause => clock.pause(act.at),
            ActKind::Resume => clock.resume(act.at),
            ActKind::Stop => {}
        }
    }
    let end_ns = clock.elapsed_ns(script.stop());
    let done = match done {
        Ok(done) => done,
        // Not even a tick of the movie's clock was recorded.
        Err(_) if to_pts(end_ns) == 0 => return,
        Err(err) => panic!("{err:#}"),
    };
    assert_eq!(done.ended_early, None);
    let info = probe(&done.movie).unwrap();
    assert!(!info.unfinished);

    let mut reader = VideoReader::open(&done.movie).unwrap();
    let mut shown: Vec<(i64, usize)> = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        shown.push((frame.pts(), number_of(&frame)));
    }
    for &(pts, number) in &shown {
        let at = script.pictures[number];
        assert!(
            !script.is_forbidden(at),
            "picture {number} from {} us is shown at {pts}",
            (at - START) / 1_000
        );
    }
    assert_eq!(shown[0].0, 0, "the movie begins with a picture");
    for &(pts, number) in &shown[1..] {
        if let Some(at) = clock.at_ns(script.pictures[number]) {
            assert!(
                pts >= to_pts(at),
                "picture {number} of {at} ns comes early, at {pts}"
            );
        }
    }
    if std::env::var_os("RECORDER_SEED").is_some() {
        eprintln!(
            "shown {:?}",
            shown
                .iter()
                .map(|(pts, n)| (*pts as f64 / 90.0, n))
                .collect::<Vec<_>>()
        );
    }
    for pair in shown.windows(2) {
        assert!(pair[0].0 < pair[1].0, "times go back: {pair:?}");
        assert!(pair[0].1 <= pair[1].1, "pictures go back: {pair:?}");
    }
    assert_eq!(done.pictures, shown.len() as u64, "pictures reported");
    if script.pauses().is_empty() {
        // Then every picture is there, at its own time.
        for (number, &at) in script.pictures.iter().enumerate() {
            let pts = to_pts(at - START);
            if at < script.stop() && pts < to_pts(end_ns) {
                assert!(
                    shown.contains(&(pts, number)),
                    "picture {number} is missing"
                );
            }
        }
    }

    let end_ms = end_ns / MS;
    assert!(
        done.duration_ms.abs_diff(end_ms) <= 1,
        "reported {} not {end_ms} ms",
        done.duration_ms
    );
    assert!(
        info.duration_ms.abs_diff(end_ms) <= 1,
        "video {} not {end_ms} ms",
        info.duration_ms
    );
    assert_eq!(
        info.audio.len(),
        done.audio_tracks.len(),
        "sound tracks reported"
    );
    match info.audio.first() {
        Some(audio) => assert!(
            audio.duration_ms <= end_ms + 1 && audio.duration_ms + 44 >= end_ms,
            "sound {} not {end_ms} ms",
            audio.duration_ms
        ),
        None => assert!(end_ms <= 44, "no sound in {end_ms} ms"),
    }

    let wav = std::fs::read(done.narration.unwrap()).unwrap();
    let samples = wav[44..].as_chunks::<2>().0;
    assert_eq!(
        samples.len() as u64,
        end_ns * 16_000 / 1_000_000_000,
        "narration"
    );
    let limit = ((QUIET + LOUD) / 2.0 * f32::from(i16::MAX)) as i16;
    let loud = samples
        .iter()
        .filter(|sample| i16::from_le_bytes(**sample) > limit)
        .count();
    // Pauses are cut to a millisecond.
    let most = 16 * 2 * (script.pauses().len() + 1);
    assert!(
        loud <= most,
        "{loud} samples from where nothing was recorded"
    );
}

#[test]
fn random_recordings_hold_what_was_recorded_and_nothing_else() {
    // One of them, with its script.
    if let Ok(seed) = std::env::var("RECORDER_SEED") {
        return check(seed.parse().unwrap());
    }
    // Or more of them than every run needs.
    let seeds = std::env::var("RECORDER_SEEDS").map_or(SEEDS, |count| count.parse().unwrap());
    let workers = 8;
    let failed: Vec<u64> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|worker| {
                scope.spawn(move || {
                    let mut failed = Vec::new();
                    for seed in (worker..seeds).step_by(workers as usize) {
                        if std::panic::catch_unwind(|| check(seed)).is_err() {
                            eprintln!("^ that was seed {seed}");
                            failed.push(seed);
                        }
                    }
                    failed
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    assert!(
        failed.is_empty(),
        "{} of {seeds} seeds failed: {failed:?}",
        failed.len()
    );
}

#[test]
fn a_kill_costs_little_of_a_recording() {
    for (lasted_ms, paused) in [(700, false), (1_500, false), (2_500, false), (1_500, true)] {
        let directory = tempfile::tempdir_in("/dev/shm").unwrap();
        let (mut engine, _inbox, clock) = engine(directory.path());
        let quiet = Script {
            acts: vec![Act {
                kind: ActKind::Stop,
                at: u64::MAX,
                done: u64::MAX,
            }],
            pictures: vec![START],
            wakes: Vec::new(),
        };
        let killed = START + lasted_ms * MS;
        // A still screen, so all but the first picture are the engine's own.
        engine
            .take(Input::Picture(Picture {
                frame: picture(0),
                at_ns: START,
            }))
            .unwrap();
        let mut now = START;
        // During a pause the engine has time to write everything.
        while now < killed + if paused { 600 * MS } else { 0 } {
            now += 10 * MS;
            engine.take(sound(&quiet, now)).unwrap();
            engine.advance(now, true).unwrap();
            if paused && now == killed {
                clock.pause(killed).unwrap();
            }
        }
        // What the file holds at this moment is what a kill would leave.
        let movie = directory.path().join("movie.mp4");
        await_quiet(&movie);
        let left = directory.path().join("left.mp4");
        std::fs::copy(&movie, &left).unwrap();
        let info = recover(&left).unwrap_or_else(|err| panic!("{lasted_ms} ms: {err:#}"));
        // The sound encoder keeps up to two packets to itself.
        let most = if paused { 60 } else { 700 };
        for (track, kept) in [
            ("picture", info.duration_ms),
            ("sound", info.audio[0].duration_ms),
        ] {
            let lost = lasted_ms.saturating_sub(kept);
            assert!(
                lost <= most,
                "{lasted_ms} ms, paused {paused}: lost {lost} ms of {track}"
            );
        }
        engine.end(now, None).unwrap();
    }
}
