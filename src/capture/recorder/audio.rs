//! Microphone and desktop audio, each from its own `parec`, laid out on
//! capture time.
//!
//! Samples carry no timestamps. A chunk's arrival tells when its last sample
//! was taken plus a delay that varies with load, so the earliest arrivals of
//! the last few seconds fix where the stream lies on the monotonic clock. The
//! sound card's own clock runs a little fast or slow; the difference is
//! stretched away before anyone can hear or see it.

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
/// How far back the earliest arrival counts.
const ANCHOR_SAMPLES: u64 = 3 * SAMPLE_RATE as u64;
/// Pauses are cut to this precision: one millisecond.
const BLOCK: usize = SAMPLE_RATE as usize / 1000;
/// Beyond this, samples are missing or repeated rather than drifting.
const JUMP: i64 = SAMPLE_RATE as i64 * 30 / 1000;
/// Closer than this is in sync.
const IN_SYNC: i64 = SAMPLE_RATE as i64 * 2 / 1000;
/// The strongest stretch, one sample in this many: too little to hear.
const STRETCH: usize = 500;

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
    stream: u32,
    /// Samples per channel received from this stream.
    received: u64,
    /// Lowest first: `received` after a chunk, and when the stream would have
    /// begun had that chunk arrived without delay.
    anchors: VecDeque<(u64, i64)>,
    /// The next chunk begins a stream, so it is placed rather than nudged.
    place: bool,
    ready: VecDeque<f32>,
    /// Samples per channel taken out so far.
    taken: u64,
}

impl Aligned {
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            stream: 0,
            received: 0,
            anchors: VecDeque::new(),
            place: true,
            ready: VecDeque::new(),
            taken: 0,
        }
    }

    /// Where the samples end, in samples of capture time.
    pub fn end(&self) -> u64 {
        self.taken + (self.ready.len() / self.channels) as u64
    }

    pub fn push(&mut self, chunk: &Chunk, clock: &CaptureClock) {
        if chunk.stream != self.stream {
            self.stream = chunk.stream;
            self.received = 0;
            self.anchors.clear();
            self.place = true;
        }
        let count = (chunk.samples.len() / self.channels) as u64;
        let first = self.received;
        self.received += count;
        let began = self.anchor(chunk.arrived_ns);

        let mut run: Option<(i64, usize)> = None;
        let blocks = chunk.samples.chunks(BLOCK * self.channels);
        for (index, block) in blocks.enumerate() {
            let at = began + samples_to_ns(first + (index * BLOCK) as u64);
            let position = u64::try_from(at)
                .ok()
                .and_then(|at| clock.at_ns(at))
                .map(ns_to_samples);
            let from = index * BLOCK * self.channels;
            match (position, &mut run) {
                (Some(position), None) => run = Some((position as i64, from)),
                (None, Some((position, start))) => {
                    self.append(*position, &chunk.samples[*start..from]);
                    run = None;
                }
                _ => {}
            }
            if from + block.len() == chunk.samples.len()
                && let Some((position, start)) = run
            {
                self.append(position, &chunk.samples[start..]);
            }
        }
    }

    /// When the stream began, on the monotonic clock.
    fn anchor(&mut self, arrived_ns: u64) -> i64 {
        let began = arrived_ns as i64 - samples_to_ns(self.received);
        while self
            .anchors
            .back()
            .is_some_and(|&(_, other)| other >= began)
        {
            self.anchors.pop_back();
        }
        self.anchors.push_back((self.received, began));
        while self
            .anchors
            .front()
            .is_some_and(|&(at, _)| at + ANCHOR_SAMPLES < self.received)
        {
            self.anchors.pop_front();
        }
        self.anchors.front().map_or(began, |&(_, began)| began)
    }

    /// Adds samples that belong at `position`.
    fn append(&mut self, position: i64, samples: &[f32]) {
        let end = self.end() as i64;
        let ahead = position - end;
        let count = samples.len() / self.channels;
        if ahead.abs() > JUMP || self.place {
            self.place = false;
            if ahead >= 0 {
                self.pad_to(position as u64);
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
    }

    /// Fills with silence up to `end`.
    pub fn pad_to(&mut self, end: u64) {
        let missing = end.saturating_sub(self.end()) as usize * self.channels;
        self.ready.extend(std::iter::repeat_n(0.0, missing));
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
    /// sample's value is the capture second it was taken at.
    fn play(aligned: &mut Aligned, clock: &CaptureClock, seconds: usize, rate: f64) {
        let chunk = RATE / 100;
        for index in 0..seconds * 100 {
            let taken = |n: usize| n as f64 / rate;
            let samples = (0..chunk)
                .map(|n| taken(index * chunk + n) as f32)
                .collect();
            let end = START + (taken((index + 1) * chunk) * SECOND as f64) as u64;
            let delay = [0, 9, 3, 25, 1][index % 5] * 1_000_000;
            aligned.push(
                &Chunk {
                    samples,
                    arrived_ns: end + delay,
                    stream: 1,
                },
                clock,
            );
        }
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
        play(&mut aligned, &clock, 8, f64::from(SAMPLE_RATE));
        assert!(aligned.end().abs_diff(5 * RATE as u64) <= 2 * BLOCK as u64);
        let samples = aligned.take_to(aligned.end());
        let error = worst_error(&samples, |n| {
            let at = n as f64 / RATE as f64;
            if at < 2.0 { at + 1.0 } else { at + 3.0 }
        });
        // The one block astride the cut may be on either side of it.
        let near_cut = (2 * RATE - BLOCK)..(2 * RATE + BLOCK);
        let away = worst_error(&samples[..near_cut.start], |n| n as f64 / RATE as f64 + 1.0).max(
            worst_error(&samples[near_cut.end..], |n| {
                (n + near_cut.end) as f64 / RATE as f64 + 3.0
            }),
        );
        assert!(away < 0.002, "off by {away} s (worst {error} s)");
    }

    #[test]
    fn a_card_that_runs_fast_or_slow_stays_in_sync() {
        for skew in [1.0003, 0.9997] {
            let clock = CaptureClock::new(START);
            let mut aligned = Aligned::new(1);
            play(&mut aligned, &clock, 120, f64::from(SAMPLE_RATE) * skew);
            let samples = aligned.take_to(aligned.end());
            let error = worst_error(&samples, |n| n as f64 / RATE as f64);
            assert!(error < 0.004, "off by {error} s at {skew}");
        }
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
        aligned.push(&chunk(1, 1), &clock);
        aligned.push(&chunk(3, 2), &clock);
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
        aligned.push(
            &Chunk {
                samples: vec![0.5; 2 * RATE],
                arrived_ns: START + 3 * SECOND,
                stream: 1,
            },
            &clock,
        );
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
