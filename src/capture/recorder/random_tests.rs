//! Recordings with random pictures, sound, pauses and stops, on a clock that
//! only exists here. The engine, the muxer and the encoders are the real ones.
//!
//! The caller acts up to a second after the moment it means, and the engine
//! can stall for most of a second at any point: between batches of its queue or
//! on a single picture. A run is told by its seed.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;

use ffmpeg_sys_next as ff;

use super::audio::{Chunk, Heard, Source};
use super::decode::VideoReader;
use super::engine::{End, Engine, Inbox, Input, SharedClock};
use super::ffi::{Frame, to_pts};
use super::movie::SAMPLE_RATE;
use super::screen::Picture;
use super::tests::{await_quiet, build_engine, painted};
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
    /// When recording may begin, if that is held back.
    begin: Option<u64>,
    /// One in so many inputs stalls the engine.
    stalls: u64,
}

impl Script {
    fn new(random: &mut Random) -> Self {
        // A fast screen, an ordinary one, or one that hardly changes.
        let steps = [(4, 25), (20, 120), (150, 900)][random.below(3) as usize];
        let length = if random.one_in(6) {
            random.within(1, 70 * MS)
        } else {
            random.within(300 * MS, 3_500 * MS)
        };
        let stop = START + length;

        let mut acts: Vec<Act> = Vec::new();
        let mut done = START + MS;
        let mut act = |acts: &mut Vec<Act>, kind, at: u64, delay: u64| {
            // Nothing can be asked for before the recording is known to run,
            // and what is asked for is done in order.
            done = done.max(at + delay);
            acts.push(Act { kind, at, done });
        };
        let mut at = START;
        let starts_paused = random.one_in(5);
        for index in 0..random.below(4) + u64::from(starts_paused) {
            let delay = if index == 0 && starts_paused {
                random.below(50 * MS)
            } else {
                // Sometimes soon after the last, when little is in the movie.
                let most = if random.one_in(3) { 250 * MS } else { length };
                at += random.below(most);
                random.delay()
            };
            if at >= stop {
                break;
            }
            act(&mut acts, ActKind::Pause, at, delay);
            at += random.within(1, 600 * MS);
            if at >= stop {
                break;
            }
            let delay = if random.one_in(3) { 0 } else { random.delay() };
            act(&mut acts, ActKind::Resume, at, delay);
        }
        act(&mut acts, ActKind::Stop, stop, random.delay());

        // The screen is captured from the start to when a pause is done, and
        // again from when a resume is.
        let mut pictures = Vec::new();
        let mut from = START;
        let mut captured = Vec::new();
        for act in &acts {
            match act.kind {
                ActKind::Pause => {
                    captured.push((from, act.done));
                    from = u64::MAX;
                }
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
        for index in usize::from(starts_paused)..acts.len() {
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

        // Who starts paused has to be heard before anything is recorded.
        let begin = (starts_paused || random.one_in(4)).then(|| {
            let paused = if starts_paused { acts[0].done } else { START };
            paused + random.below(100 * MS)
        });
        Self {
            acts,
            pictures,
            begin,
            stalls: [15, 60, 400][random.below(3) as usize],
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

impl Script {
    /// Whether the picture from `at` has to be in the movie. Of those between a
    /// pause and word of it, some from after its end can be missing.
    fn is_expected(&self, at: u64) -> bool {
        self.begin
            .is_none_or(|begin| begin <= self.acts.last().unwrap().done)
            && at < self.stop()
            && self.pauses().iter().all(|&(from, to, done)| {
                done - from <= HOLD && !(from..to).contains(&at) && !(from..=done).contains(&at)
            })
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

fn engine(directory: &Path, hold: bool) -> (Engine, Inbox, SharedClock) {
    let format = VideoFormat {
        width: SIDE,
        height: SIDE,
        pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        fps: 60,
    };
    let rooms = (u64::MAX, u64::MAX);
    let (engine, inbox, clock, _) =
        build_engine(directory, format, rooms, &[Source::Microphone], hold);
    (engine, inbox, clock)
}

/// Runs the script through the engine as its threads would.
fn record(script: &Script, random: &mut Random, directory: &Path) -> anyhow::Result<Recording> {
    let (mut engine, inbox, clock) = engine(directory, script.begin.is_some());
    let stopped = script.acts.last().unwrap().done;
    // What gets to the engine, and when. A picture can be stamped a refresh
    // ahead, but comes after the ones before it.
    enum Coming {
        Picture(usize, u64),
        Sound(u64),
        Begin,
        Stop,
    }
    let mut coming = Vec::new();
    let mut before = 0;
    for (number, &at) in script.pictures.iter().enumerate() {
        let due = if number == 0 {
            at
        } else {
            at - 16 * MS + random.below(40 * MS)
        };
        // The screen is only captured again once the clock runs.
        let resumed = script
            .acts
            .iter()
            .filter(|act| act.kind == ActKind::Resume && act.done <= at)
            .map(|act| act.done)
            .max();
        before = before.max(due).max(resumed.unwrap_or(0));
        coming.push((before, Coming::Picture(number, at)));
    }
    let heard = (START - 100 * MS..=stopped.max(script.stop() + 250 * MS)).step_by(10_000_000);
    coming.extend(heard.map(|at| (at, Coming::Sound(at))));
    coming.extend(script.begin.map(|at| (at, Coming::Begin)));
    coming.sort_by_key(|&(due, _)| due);
    let last = coming.partition_point(|&(due, _)| due <= stopped);
    coming.insert(last, (stopped, Coming::Stop));
    let coming = RefCell::new(VecDeque::from(coming));
    let input = |coming| match coming {
        Coming::Picture(number, at) => Input::Picture(Picture {
            frame: picture(number),
            at_ns: at,
        }),
        Coming::Sound(at) => sound(script, at),
        Coming::Begin => Input::Begin,
        Coming::Stop => Input::Stop {
            at_ns: script.stop(),
        },
    };

    let mut acts: VecDeque<_> = script.acts.iter().copied().collect();
    let now = Cell::new(START - 100 * MS);
    // The callers act while the engine is at work, but it only notices when it
    // looks at its clock again.
    let mut act = || {
        while acts.front().is_some_and(|act| act.done <= now.get()) {
            let act = acts.pop_front().unwrap();
            match act.kind {
                ActKind::Pause => drop(clock.pause(act.at).unwrap()),
                ActKind::Resume => drop(clock.resume(act.at).unwrap()),
                ActKind::Stop => inbox.send(Input::Stop { at_ns: act.at }),
            }
        }
    };
    let mut begun = false;
    let end = loop {
        if begun && random.one_in(30) {
            now.set(now.get() + random.below(900 * MS));
        }
        act();
        let mut takes = 0;
        let end = engine.batch(
            || now.get(),
            |_, is_first| {
                // What the last input cost.
                now.set(now.get() + takes);
                act();
                let mut coming = coming.borrow_mut();
                let due = coming.front().unwrap().0;
                if due > now.get() {
                    let waited = if is_first { 50 * MS } else { 0 };
                    if due > now.get() + waited {
                        now.set(now.get() + waited);
                        act();
                        return Err(RecvTimeoutError::Timeout);
                    }
                    now.set(due);
                    act();
                }
                let (_, next) = coming.pop_front().unwrap();
                begun |= matches!(next, Coming::Picture(..));
                takes = if begun && random.one_in(script.stalls) {
                    random.below(900 * MS)
                } else {
                    random.below(MS)
                };
                Ok(input(next))
            },
        )?;
        if let Some(end) = end {
            break end;
        }
    };
    // The engine waits for the last sound, and pictures on their way arrive.
    for (_, next) in coming.into_inner() {
        inbox.send(input(next));
    }
    let End::Stop { at_ns } = end else {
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
        // Not even a tick of the movie's clock was recorded, or no picture came.
        Err(_) if to_pts(end_ns) == 0 => return,
        Err(_) if !script.pictures.iter().any(|&at| script.is_expected(at)) => return,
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
    // The first begins the movie, whenever it came.
    let later = shown.iter().filter(|(_, number)| *number != shown[0].1);
    for &(pts, number) in later {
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
    let in_time = script
        .pauses()
        .iter()
        .all(|(from, _, done)| done - from <= HOLD);
    for (number, &at) in script.pictures.iter().enumerate() {
        if !in_time || !script.is_expected(at) {
            continue;
        }
        // Then it is there, at its own time.
        let pts = to_pts(clock.at_ns(at).unwrap());
        let pts = if number == shown[0].1 { 0 } else { pts };
        // The end takes what rounds to it, and so does a pause.
        let is_edge = [end_ns]
            .into_iter()
            .chain(
                script
                    .pauses()
                    .iter()
                    .map(|&(from, ..)| clock.elapsed_ns(from)),
            )
            .any(|edge| pts == to_pts(edge));
        assert!(
            is_edge || shown.contains(&(pts, number)),
            "picture {number} is missing at {pts}"
        );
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
        let (mut engine, _inbox, clock) = engine(directory.path(), false);
        let quiet = Script {
            acts: vec![Act {
                kind: ActKind::Stop,
                at: u64::MAX,
                done: u64::MAX,
            }],
            pictures: vec![START],
            begin: None,
            stalls: 1,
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
            engine.advance(now, now, true).unwrap();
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

/// Runs one batch at `now`, which takes until `after`.
fn batch(engine: &mut Engine, now: u64, after: u64, inputs: Vec<Input>) {
    let mut inputs = VecDeque::from(inputs);
    let mut times = [now, after].into_iter();
    let end = engine.batch(
        || times.next().unwrap(),
        |_, _| inputs.pop_front().ok_or(RecvTimeoutError::Timeout),
    );
    assert!(end.unwrap().is_none());
}

fn at(number: usize, at: u64) -> Input {
    Input::Picture(Picture {
        frame: picture(number),
        at_ns: at,
    })
}

#[test]
fn a_picture_that_begins_the_movie_is_taken_back_by_its_own_time() {
    enum Then {
        Pause,
        Stop,
        /// When the picture is in the file already.
        LateStop,
    }
    for then in [Then::Pause, Then::Stop, Then::LateStop] {
        let directory = tempfile::tempdir_in("/dev/shm").unwrap();
        let (mut engine, _inbox, clock) = engine(directory.path(), true);
        batch(&mut engine, START, START, vec![at(0, START)]);
        clock.pause(START).unwrap();
        batch(&mut engine, START + MS, START + MS, vec![Input::Begin]);
        let resumed = START + 1_000 * MS;
        clock.resume(resumed).unwrap();
        // The compositor takes 120 ms to give a picture, which then begins the
        // movie. Word of a pause 20 ms before it comes after that.
        let now = resumed + 130 * MS;
        batch(&mut engine, now, now, vec![at(1, resumed + 120 * MS)]);
        if matches!(then, Then::LateStop) {
            for late in 1..=20 {
                let now = now + late * 50 * MS;
                batch(&mut engine, now, now, Vec::new());
            }
            assert!(engine.movie.is_past(0));
        }
        if !matches!(then, Then::Pause) {
            assert!(engine.end(resumed + 100 * MS, None).is_err());
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
            continue;
        }
        clock.pause(resumed + 100 * MS).unwrap();
        let again = resumed + 2_000 * MS;
        batch(&mut engine, again, again, Vec::new());
        clock.resume(again).unwrap();
        let now = again + 40 * MS;
        batch(&mut engine, now, now, vec![at(2, again + 30 * MS)]);
        let done = engine.end(again + 200 * MS, None).unwrap();
        assert_eq!((done.duration_ms, done.pictures), (300, 1));
        let mut reader = VideoReader::open(&done.movie).unwrap();
        assert_eq!(number_of(&reader.next_frame().unwrap().unwrap()), 2);
    }
}

#[test]
fn a_pause_during_a_stall_costs_nothing_from_before_it() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut engine, _inbox, clock) = engine(directory.path(), false);
    let quiet = Script {
        acts: vec![Act {
            kind: ActKind::Stop,
            at: u64::MAX,
            done: u64::MAX,
        }],
        pictures: vec![START],
        begin: None,
        stalls: 1,
    };
    let mut times = [START - 10 * MS, START + 460 * MS].into_iter();
    let mut inputs = VecDeque::from(vec![at(0, START)]);
    inputs.extend((0..46).map(|n| sound(&quiet, START + n * 10 * MS)));
    let mut taken = 0;
    // The first picture takes 450 ms, and the user pauses meanwhile.
    let end = engine.batch(
        || times.next().unwrap(),
        |_, _| {
            taken += 1;
            if taken == 2 {
                clock.pause(START + 150 * MS).unwrap();
            }
            inputs.pop_front().ok_or(RecvTimeoutError::Timeout)
        },
    );
    assert!(end.unwrap().is_none());
    let now = START + 1_200 * MS;
    batch(&mut engine, now, now, Vec::new());
    let done = engine.end(now, None).unwrap();
    assert_eq!((done.duration_ms, done.pictures), (150, 1));
}

#[test]
fn a_repeat_gives_way_to_a_picture_that_took_long_to_come() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut engine, _inbox, _clock) = engine(directory.path(), false);
    batch(&mut engine, START, START, vec![at(0, START)]);
    let now = START + 400 * MS;
    // Nothing waits, so the last picture is repeated for 300 ms.
    batch(&mut engine, now, now, Vec::new());
    batch(
        &mut engine,
        now,
        now,
        vec![at(1, START + 200 * MS), at(2, START + 390 * MS)],
    );
    let done = engine.end(START + 500 * MS, None).unwrap();
    let mut reader = VideoReader::open(&done.movie).unwrap();
    let mut shown = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        shown.push((reader.time_ms(&frame), number_of(&frame)));
    }
    assert_eq!(shown, [(0, 0), (200, 1), (390, 2)]);
}

#[test]
fn the_user_hears_once_that_many_pictures_are_missing() {
    let directory = tempfile::tempdir_in("/dev/shm").unwrap();
    let format = VideoFormat {
        width: SIDE,
        height: SIDE,
        pixels: ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        fps: 60,
    };
    let rooms = (u64::MAX, u64::MAX);
    let (mut engine, _inbox, _clock, events) =
        build_engine(directory.path(), format, rooms, &[], false);
    batch(&mut engine, START, START, vec![at(0, START)]);
    let mut warnings = Vec::new();
    for (step, dropped) in [59, 60, 200].into_iter().enumerate() {
        engine.control.dropped.store(dropped, Ordering::Relaxed);
        let now = START + (step as u64 + 1) * 50 * MS;
        batch(&mut engine, now, now, Vec::new());
        let told = events.try_iter();
        warnings.push(
            told.filter(|event| matches!(event, Event::Warning(_)))
                .count(),
        );
    }
    assert_eq!(warnings, [0, 1, 0]);
    let done = engine.end(START + 200 * MS, None).unwrap();
    assert_eq!(done.dropped, 200);
}
