//! Microphone and desktop audio, each from its own `parec`, laid out on
//! capture time.
//!
//! Samples carry no timestamps. A chunk's arrival tells when its last sample
//! was taken plus a delay that varies with load. Counting back from a later
//! chunk gives a chunk's time with that chunk's delay instead, or later still
//! if samples were lost in between, but never too early. So each chunk waits a
//! moment and takes the earliest time the ones after it imply: a burst after a
//! stall keeps its place, and a loss shows at once. The sound card's own clock
//! runs a little fast or slow; the difference is stretched away before anyone
//! can hear or see it.

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};

use super::movie::SAMPLE_RATE;
use crate::audio::devices::resolve_microphone;
use crate::capture::clock::{CaptureClock, monotonic_ns};

const RETRY_EVERY: Duration = Duration::from_secs(2);
/// How long a chunk waits for the ones after it. A burst after a stall comes
/// within moments, however long the stall was.
pub(super) const SETTLE_NS: u64 = 300_000_000;
/// The most that waits to be placed, in samples per channel. More only comes
/// while a recording is held back; the rest is dropped.
const MOST_WAITING: u64 = 60 * SAMPLE_RATE as u64;
/// Pauses are cut to this precision: one millisecond.
const BLOCK: usize = SAMPLE_RATE as usize / 1000;
/// Beyond this, samples are missing or repeated rather than drifting.
const JUMP: i64 = SAMPLE_RATE as i64 * 20 / 1000;
/// Closer than this is in sync.
const IN_SYNC: i64 = SAMPLE_RATE as i64 * 2 / 1000;
/// The strongest stretch, one sample in this many: too little to hear.
const STRETCH: usize = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Desktop,
    Microphone,
}

impl Source {
    pub fn channels(self) -> usize {
        match self {
            Self::Desktop => 2,
            Self::Microphone => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Desktop => "desktop audio",
            Self::Microphone => "microphone",
        }
    }

    fn command(self) -> Result<Command> {
        let mut command = Command::new("parec");
        command.args([
            "--record",
            "--raw",
            "--format=float32le",
            "--client-name=dictator",
            "--stream-name=Screen recording",
            "--latency-msec=50",
            "--process-time-msec=10",
        ]);
        command.arg(format!("--rate={SAMPLE_RATE}"));
        command.arg(format!("--channels={}", self.channels()));
        match self {
            // The alias keeps following the default output when it changes.
            Self::Desktop => command.arg("--device=@DEFAULT_MONITOR@"),
            // As for dictation: end with the device rather than move to
            // another one.
            Self::Microphone => {
                let microphone = resolve_microphone()?.microphone;
                info!(microphone = microphone.name, "recording the microphone");
                command
                    .arg("--property=node.dont-reconnect=true")
                    .arg(format!("--device={}", microphone.source_name))
            }
        };
        Ok(command)
    }
}

pub(super) struct Chunk {
    /// Interleaved.
    pub samples: Vec<f32>,
    pub arrived_ns: u64,
    /// Counts the times the source was opened.
    pub stream: u32,
}

pub(super) enum Heard {
    Chunk(Chunk),
    Lost(String),
}

/// Reads one source on a thread of its own and reopens it when it ends.
pub(super) struct Listener {
    shared: Arc<ListenerState>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct ListenerState {
    running: Mutex<Running>,
    changed: Condvar,
}

#[derive(Default)]
struct Running {
    stopped: bool,
    child: Option<Child>,
}

impl Listener {
    pub fn start(source: Source, hear: impl Fn(Heard) + Send + 'static) -> Result<Self> {
        Self::with_command(source, move || source.command(), hear)
    }

    pub fn with_command(
        source: Source,
        command: impl Fn() -> Result<Command> + Send + 'static,
        hear: impl Fn(Heard) + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(ListenerState::default());
        let state = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name(format!("capture-{source:?}").to_lowercase())
            .spawn(move || {
                let mut stream = 0;
                loop {
                    stream += 1;
                    let ended = state.listen(&command, source.channels(), stream, &hear);
                    let running = state.running.lock().unwrap_or_else(PoisonError::into_inner);
                    if running.stopped {
                        return;
                    }
                    let error = match ended {
                        Ok(()) => "it stopped".to_owned(),
                        Err(err) => format!("{err:#}"),
                    };
                    warn!(source = source.name(), err = error, "audio source ended");
                    hear(Heard::Lost(error));
                    let (running, _) = state
                        .changed
                        .wait_timeout_while(running, RETRY_EVERY, |running| !running.stopped)
                        .unwrap_or_else(PoisonError::into_inner);
                    if running.stopped {
                        return;
                    }
                }
            })
            .context("could not start an audio thread")?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        {
            let mut running = self
                .shared
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            running.stopped = true;
            if let Some(child) = &mut running.child {
                let _ = child.kill();
            }
        }
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("an audio thread panicked");
        }
    }
}

impl ListenerState {
    fn listen(
        &self,
        command: &impl Fn() -> Result<Command>,
        channels: usize,
        stream: u32,
        hear: &impl Fn(Heard),
    ) -> Result<()> {
        let mut command = command()?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not run parec")?;
        let stdout = child.stdout.take().context("parec has no output")?;
        let stderr = child.stderr.take().context("parec has no error output")?;
        {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if running.stopped {
                let _ = child.kill();
            }
            running.child = Some(child);
        }
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.take(4096).read_to_string(&mut text);
            text
        });
        read_chunks(stdout, channels, stream, hear);
        let child = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .child
            .take();
        let status = child
            .map(|mut child| {
                let _ = child.kill();
                child.wait()
            })
            .transpose()?;
        let errors = errors.join().unwrap_or_default();
        let detail = errors.trim();
        Err(match (detail, status) {
            ("", Some(status)) => anyhow!("parec ended with {status}"),
            ("", None) => anyhow!("parec ended"),
            (detail, _) => anyhow!("{detail}"),
        })
    }
}

fn read_chunks(mut stdout: impl Read, channels: usize, stream: u32, hear: &impl Fn(Heard)) {
    let frame = channels * size_of::<f32>();
    let mut bytes = vec![0; 1 << 16];
    let mut held = 0;
    loop {
        match stdout.read(&mut bytes[held..]) {
            Ok(0) => return,
            Ok(read) => held += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                warn!(err = %err, "could not read audio");
                return;
            }
        }
        let arrived_ns = monotonic_ns();
        let whole = held / frame * frame;
        if whole == 0 {
            continue;
        }
        let samples = bytes[..whole]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| f32::from_le_bytes(*sample))
            .collect();
        bytes.copy_within(whole..held, 0);
        held -= whole;
        hear(Heard::Chunk(Chunk {
            samples,
            arrived_ns,
            stream,
        }));
    }
}

/// One source's samples placed on capture time, without holes.
pub(super) struct Aligned {
    channels: usize,
    /// Samples per channel received from the newest stream.
    received: u64,
    waiting: VecDeque<Waiting>,
    /// Samples per channel in `waiting`, whatever stream they are from.
    waiting_samples: u64,
    /// The stream the last placed chunk came from, and when it began. The first
    /// chunk of a stream is placed exactly rather than nudged.
    placed: Option<(u32, i64)>,
    /// Sound was left out since the last that was placed. What follows is placed
    /// exactly: the gap is no drift, however small.
    cut: bool,
    ready: VecDeque<f32>,
    /// Samples per channel taken out so far.
    taken: u64,
    /// Where the first sample lies that the source gave, not the silence put in
    /// for it.
    own_from: Option<u64>,
}

struct Waiting {
    chunk: Chunk,
    /// Samples per channel its stream gave before it.
    first: u64,
    /// When its stream would have begun, had this chunk arrived without delay
    /// and nothing been lost before it.
    began: i64,
}

impl Aligned {
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            received: 0,
            waiting: VecDeque::new(),
            waiting_samples: 0,
            placed: None,
            cut: false,
            ready: VecDeque::new(),
            taken: 0,
            own_from: None,
        }
    }

    /// Whether the source gave anything before `end`, however quiet.
    pub fn has_own_before(&self, end: u64) -> bool {
        self.own_from.is_some_and(|from| from < end)
    }

    /// Where the samples end, in samples of capture time.
    pub fn end(&self) -> u64 {
        self.taken + (self.ready.len() / self.channels) as u64
    }

    pub fn push(&mut self, chunk: Chunk) {
        if self
            .waiting
            .back()
            .map(|last| last.chunk.stream)
            .or(self.placed.map(|(stream, _)| stream))
            != Some(chunk.stream)
        {
            self.received = 0;
        }
        let count = (chunk.samples.len() / self.channels) as u64;
        if self.waiting_samples + count > MOST_WAITING {
            return;
        }
        self.waiting_samples += count;
        let first = self.received;
        self.received += count;
        self.waiting.push_back(Waiting {
            first,
            began: chunk.arrived_ns as i64 - samples_to_ns(self.received),
            chunk,
        });
    }

    /// Drops chunks that arrived before `at_ns` and were not placed yet.
    pub fn forget_before(&mut self, at_ns: u64) {
        while self
            .waiting
            .front()
            .is_some_and(|oldest| oldest.chunk.arrived_ns < at_ns)
        {
            self.next_waiting();
        }
    }

    fn next_waiting(&mut self) -> Option<Waiting> {
        let next = self.waiting.pop_front()?;
        self.waiting_samples -= (next.chunk.samples.len() / self.channels) as u64;
        Some(next)
    }

    /// Places the chunks that have waited long enough at `now_ns`.
    pub fn settle(&mut self, now_ns: u64, clock: &CaptureClock) {
        while self
            .waiting
            .front()
            .is_some_and(|next| next.chunk.arrived_ns + SETTLE_NS <= now_ns)
        {
            self.place_next(clock, None);
        }
    }

    /// Places every chunk without waiting for more. Few follow the last ones, so
    /// what looks like a small delay is one, and those keep the time their
    /// stream had. More than that means samples were lost.
    pub fn settle_all(&mut self, clock: &CaptureClock) {
        while !self.waiting.is_empty() {
            self.place_next(clock, self.placed);
        }
    }

    fn place_next(&mut self, clock: &CaptureClock, known: Option<(u32, i64)>) {
        let Some(next) = self.next_waiting() else {
            return;
        };
        let stream = next.chunk.stream;
        let began = self
            .waiting
            .iter()
            .take_while(|later| later.chunk.stream == stream)
            .map(|later| later.began)
            .fold(next.began, i64::min);
        let began = known
            .filter(|&(known, before)| {
                known == stream && began - before <= samples_to_ns(JUMP as u64)
            })
            .map_or(began, |(_, before)| began.min(before));
        let samples = &next.chunk.samples;
        self.cut |= self.placed.is_none_or(|(last, _)| last != stream);
        self.placed = Some((stream, began));

        let block = BLOCK * self.channels;
        let mut run: Option<(i64, usize)> = None;
        for from in (0..samples.len()).step_by(block) {
            let at = began + samples_to_ns(next.first + (from / self.channels) as u64);
            let position = u64::try_from(at)
                .ok()
                .and_then(|at| clock.at_ns(at))
                .map(|at| ns_to_samples(at) as i64);
            match (position, run) {
                (Some(position), None) => run = Some((position, from)),
                (None, before) => {
                    if let Some((position, start)) = before {
                        self.append(position, &samples[start..from]);
                    }
                    self.cut = true;
                    run = None;
                }
                _ => {}
            }
        }
        if let Some((position, start)) = run {
            self.append(position, &samples[start..]);
        }
    }

    /// Adds samples that belong at `position`.
    fn append(&mut self, position: i64, samples: &[f32]) {
        let exactly = std::mem::take(&mut self.cut);
        let end = self.end() as i64;
        let ahead = position - end;
        let count = samples.len() / self.channels;
        let mut from = self.end();
        if exactly || ahead.abs() > JUMP {
            if ahead >= 0 {
                self.pad_to(position as u64);
                from = self.end();
                self.ready.extend(samples);
            } else {
                let skip = (-ahead) as usize * self.channels;
                self.ready.extend(samples.iter().skip(skip));
            }
        } else if ahead.abs() > IN_SYNC {
            let most = (count / STRETCH).max(1) as i64;
            let to = (count as i64 + ahead.clamp(-most, most)).max(1) as usize;
            self.ready.extend(stretch(samples, self.channels, to));
        } else {
            self.ready.extend(samples);
        }
        if self.end() > from {
            self.own_from.get_or_insert(from);
        }
    }

    /// Fills with silence up to `end`.
    pub fn pad_to(&mut self, end: u64) {
        let missing = end.saturating_sub(self.end()) as usize * self.channels;
        self.ready.extend(std::iter::repeat_n(0.0, missing));
    }

    /// Drops the samples from `end` on that were not taken out yet.
    pub fn take_back(&mut self, end: u64) {
        let keep = end.saturating_sub(self.taken) as usize * self.channels;
        if keep < self.ready.len() {
            self.ready.truncate(keep);
            self.cut = true;
            self.own_from.take_if(|from| *from >= end);
        }
    }

    /// Takes the samples up to `end`, all of which must be there.
    pub fn take_to(&mut self, end: u64) -> Vec<f32> {
        let count = (end.saturating_sub(self.taken) as usize * self.channels).min(self.ready.len());
        self.taken += (count / self.channels) as u64;
        self.ready.drain(..count).collect()
    }
}

fn samples_to_ns(samples: u64) -> i64 {
    (u128::from(samples) * 1_000_000_000 / u128::from(SAMPLE_RATE)) as i64
}

pub(super) fn ns_to_samples(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(SAMPLE_RATE) / 1_000_000_000) as u64
}

/// Resamples `samples` to `to` samples per channel. The two counts differ by a
/// fraction of a percent, for which a cubic through four neighbours is clean.
fn stretch(samples: &[f32], channels: usize, to: usize) -> Vec<f32> {
    let from = samples.len() / channels;
    if from < 2 || to < 2 {
        return samples.to_vec();
    }
    let step = (from - 1) as f64 / (to - 1) as f64;
    let mut out = Vec::with_capacity(to * channels);
    for index in 0..to {
        let at = index as f64 * step;
        let base = (at as usize).min(from - 2);
        let t = (at - base as f64) as f32;
        for channel in 0..channels {
            let sample = |offset: isize| {
                let index = base.saturating_add_signed(offset).min(from - 1);
                samples[index * channels + channel]
            };
            let (a, b, c, d) = (sample(-1), sample(0), sample(1), sample(2));
            out.push(
                b + 0.5
                    * t
                    * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a))),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;
    const START: u64 = 100 * SECOND;
    const RATE: usize = SAMPLE_RATE as usize;

    /// A stream whose sample `n` is taken `n / rate` after `START` on a card
    /// running at `rate`, delivered in 10 ms chunks with uneven delays. A
    /// sample's value is the second it was taken at. `deliver` may delay a
    /// chunk, given when it ends, or lose it.
    fn play(
        aligned: &mut Aligned,
        clock: &CaptureClock,
        seconds: usize,
        rate: f64,
        deliver: impl Fn(f64) -> Option<f64>,
    ) {
        let chunk = RATE / 100;
        let mut arrived_ns = 0;
        for index in 0..seconds * 100 {
            let taken = |n: usize| n as f64 / rate;
            let end = taken((index + 1) * chunk);
            let Some(late) = deliver(end) else {
                continue;
            };
            let delay = [0.0, 0.009, 0.003, 0.008, 0.001][index % 5];
            arrived_ns = arrived_ns.max(START + ((end + delay + late) * SECOND as f64) as u64);
            aligned.push(Chunk {
                samples: (0..chunk)
                    .map(|n| taken(index * chunk + n) as f32)
                    .collect(),
                arrived_ns,
                stream: 1,
            });
            aligned.settle(arrived_ns, clock);
        }
        aligned.settle_all(clock);
    }

    fn at_once(_: f64) -> Option<f64> {
        Some(0.0)
    }

    fn worst_error(samples: &[f32], expected: impl Fn(usize) -> f64) -> f64 {
        samples
            .iter()
            .enumerate()
            .map(|(n, value)| (f64::from(*value) - expected(n)).abs())
            .fold(0.0, f64::max)
    }

    #[test]
    fn samples_land_at_the_time_they_were_taken_across_a_pause() {
        let mut clock = CaptureClock::new(START + SECOND);
        clock.pause(START + 3 * SECOND);
        clock.resume(START + 5 * SECOND);
        let mut aligned = Aligned::new(1);
        play(&mut aligned, &clock, 8, f64::from(SAMPLE_RATE), at_once);
        assert!(aligned.end().abs_diff(5 * RATE as u64) <= 2 * BLOCK as u64);
        let samples = aligned.take_to(aligned.end());
        // The one block astride the cut may be on either side of it.
        let near_cut = (2 * RATE - BLOCK)..(2 * RATE + BLOCK);
        let away = worst_error(&samples[..near_cut.start], |n| n as f64 / RATE as f64 + 1.0).max(
            worst_error(&samples[near_cut.end..], |n| {
                (n + near_cut.end) as f64 / RATE as f64 + 3.0
            }),
        );
        assert!(away < 0.003, "off by {away} s");
    }

    #[test]
    fn a_card_that_runs_fast_or_slow_stays_in_sync() {
        for skew in [1.0003, 0.9997] {
            let clock = CaptureClock::new(START);
            let mut aligned = Aligned::new(1);
            play(
                &mut aligned,
                &clock,
                120,
                f64::from(SAMPLE_RATE) * skew,
                at_once,
            );
            let samples = aligned.take_to(aligned.end());
            let error = worst_error(&samples, |n| n as f64 / RATE as f64);
            assert!(error < 0.004, "off by {error} s at {skew}");
        }
    }

    #[test]
    fn a_burst_after_a_stall_keeps_its_place() {
        let clock = CaptureClock::new(START);
        let mut aligned = Aligned::new(1);
        // Nothing arrives between 2 s and 3.5 s, then everything at once.
        let stalled = |end| {
            Some(if (2.0..3.5).contains(&end) {
                3.5 - end
            } else {
                0.0
            })
        };
        play(&mut aligned, &clock, 6, f64::from(SAMPLE_RATE), stalled);
        let samples = aligned.take_to(aligned.end());
        assert!(samples.len().abs_diff(6 * RATE) <= 2 * BLOCK);
        let error = worst_error(&samples, |n| n as f64 / RATE as f64);
        assert!(error < 0.003, "off by {error} s");
    }

    #[test]
    fn lost_samples_become_silence_and_the_rest_stays_in_sync() {
        let clock = CaptureClock::new(START);
        let mut aligned = Aligned::new(1);
        let lossy = |end| (!(2.0..2.3).contains(&end)).then_some(0.0);
        play(&mut aligned, &clock, 6, f64::from(SAMPLE_RATE), lossy);
        let samples = aligned.take_to(aligned.end());
        let silent = samples[RATE..].iter().filter(|s| **s == 0.0).count();
        assert!(
            silent.abs_diff(RATE * 3 / 10) <= RATE / 100,
            "{silent} silent"
        );
        for (n, sample) in samples.iter().enumerate().skip(RATE) {
            let error = (f64::from(*sample) - n as f64 / RATE as f64).abs();
            // The chunks around the loss may lean on the wrong side of it.
            let near = (RATE * 19 / 10..RATE * 24 / 10).contains(&n);
            assert!(near || error < 0.003, "off by {error} s at sample {n}");
        }
    }

    #[test]
    fn a_dropout_just_before_the_end_moves_nothing_across_it() {
        let clock = CaptureClock::new(START);
        let mut aligned = Aligned::new(1);
        // 300 ms are lost right before a stop at 5 s; delivery goes on for a
        // moment, as it does while stopping.
        let lossy = |end| (!(4.65..4.95).contains(&end) && end < 5.25).then_some(0.0);
        play(&mut aligned, &clock, 6, f64::from(SAMPLE_RATE), lossy);
        let samples = aligned.take_to(5 * RATE as u64);
        let latest = samples.iter().fold(0f32, |most, sample| most.max(*sample));
        assert!(latest < 5.01, "sound from {latest} s is in the first 5 s");
    }

    #[test]
    fn what_waits_is_bounded_however_often_the_source_returns() {
        let mut aligned = Aligned::new(1);
        for stream in 1..=3 {
            for second in 1..=60 {
                aligned.push(Chunk {
                    samples: vec![0.5; RATE],
                    arrived_ns: START + second * SECOND,
                    stream,
                });
            }
        }
        let waiting: usize = aligned.waiting.iter().map(|w| w.chunk.samples.len()).sum();
        assert_eq!(waiting, 60 * RATE);
        // Room comes back as sound leaves.
        aligned.settle_all(&CaptureClock::new(START));
        aligned.push(Chunk {
            samples: vec![0.5; RATE],
            arrived_ns: START + 61 * SECOND,
            stream: 3,
        });
        assert_eq!(aligned.waiting.len(), 1);
    }

    #[test]
    fn a_source_that_returns_is_placed_after_the_silence() {
        let clock = CaptureClock::new(START);
        let mut aligned = Aligned::new(2);
        let chunk = |seconds: u64, stream| Chunk {
            samples: vec![0.5; RATE / 10 * 2],
            arrived_ns: START + seconds * SECOND,
            stream,
        };
        aligned.push(chunk(1, 1));
        aligned.push(chunk(3, 2));
        aligned.settle_all(&clock);
        let tenth = RATE as u64 / 10;
        assert_eq!(aligned.end(), 3 * RATE as u64);
        let samples = aligned.take_to(aligned.end());
        let loud = |n: u64| samples[n as usize * 2] == 0.5 && samples[n as usize * 2 + 1] == 0.5;
        let second = RATE as u64;
        assert!(!loud(second - tenth - 1) && loud(second - tenth) && loud(second - 1));
        assert!(!loud(second) && !loud(3 * second - tenth - 1) && loud(3 * second - tenth));
    }

    #[test]
    fn late_audio_does_not_repeat_what_was_filled_with_silence() {
        let clock = CaptureClock::new(START);
        let mut aligned = Aligned::new(1);
        aligned.pad_to(2 * RATE as u64);
        aligned.push(Chunk {
            samples: vec![0.5; 2 * RATE],
            arrived_ns: START + 3 * SECOND,
            stream: 1,
        });
        aligned.settle_all(&clock);
        let samples = aligned.take_to(aligned.end());
        assert_eq!(samples.len(), 3 * RATE);
        assert_eq!(samples.iter().filter(|s| **s == 0.5).count(), RATE);
    }

    #[test]
    fn a_source_that_ends_is_reported_and_reopened() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let listener = Listener::with_command(
            Source::Microphone,
            || {
                let mut command = Command::new("/bin/sh");
                command.args(["-c", "printf 'abcdefgh'; echo gone >&2; exit 1"]);
                Ok(command)
            },
            move |heard| {
                let _ = sender.send(match heard {
                    Heard::Chunk(chunk) => format!("{} from {}", chunk.samples.len(), chunk.stream),
                    Heard::Lost(error) => error,
                });
            },
        )
        .unwrap();
        let heard: Vec<String> = receiver.iter().take(4).collect();
        assert_eq!(heard, ["2 from 1", "gone", "2 from 2", "gone"]);
        drop(listener);
    }

    #[test]
    fn stopping_ends_a_running_source_at_once() {
        let listener = Listener::with_command(
            Source::Desktop,
            || {
                let mut command = Command::new("sleep");
                command.arg("60");
                Ok(command)
            },
            |_| {},
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let before = std::time::Instant::now();
        drop(listener);
        assert!(before.elapsed() < Duration::from_secs(5));
    }
}
