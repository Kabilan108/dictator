//! Finds speech in the narration and cuts it into pieces a provider accepts.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/audio.rs` (MIT; see
//! `LICENSE`), except the chunking.

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};

const WINDOW_MS: u64 = 50;
const MERGE_SILENCE_MS: u64 = 350;
const MIN_THRESHOLD: f64 = 0.0015;
const MAX_THRESHOLD: f64 = 0.02;
const SILENCE_RMS: f64 = 0.0005;
/// -50 dBFS, below which dictation discards a recording as silent too.
const QUIETEST_SPEECH_RMS: f64 = 0.00316;

/// The longest piece sent in one request: under 10 MB, and short enough that
/// a slow provider answers within the configured timeout.
pub const MAX_CHUNK_MS: u64 = 5 * 60_000;
/// A long narration is cut at its quietest moment after this much of a piece.
const MIN_CHUNK_MS: u64 = 3 * 60_000;
/// How long the quiet around a cut is.
const CUT_WINDOWS: usize = 8;

/// 16-bit mono PCM in a WAV file. The samples stay on disk: an hour of them
/// is 115 MB, and only one piece is needed at a time.
pub struct Narration {
    file: File,
    /// Where the samples start in the file.
    start: u64,
    samples: u64,
    rate: u32,
    /// Loudness of each 50 ms, as a fraction of full scale.
    levels: Vec<f64>,
}

impl Narration {
    pub fn read(path: &Path) -> Result<Self> {
        let file = File::open(path).context("could not read the narration")?;
        let length = file.metadata()?.len();
        let mut reader = BufReader::with_capacity(1 << 16, &file);
        let mut riff = [0; 12];
        ensure!(
            reader.read_exact(&mut riff).is_ok() && &riff[..4] == b"RIFF" && &riff[8..] == b"WAVE",
            "the narration is not a WAV file"
        );
        let mut rate = None;
        loop {
            let mut header = [0; 8];
            reader
                .read_exact(&mut header)
                .context("the narration holds no audio")?;
            let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
            let mut skip = i64::from(size) + i64::from(size % 2);
            match &header[..4] {
                b"fmt " => {
                    let mut format = [0; 16];
                    ensure!(size >= 16, "the narration's WAV header is cut short");
                    reader
                        .read_exact(&mut format)
                        .context("the narration's WAV header is cut short")?;
                    skip -= 16;
                    let word = |at: usize| u16::from_le_bytes([format[at], format[at + 1]]);
                    ensure!(
                        word(2) == 1 && word(14) == 16,
                        "the narration must be 16-bit mono"
                    );
                    let hz = u32::from_le_bytes([format[4], format[5], format[6], format[7]]);
                    ensure!(hz > 0, "the narration has no sample rate");
                    rate = Some(hz);
                }
                b"data" => {
                    let rate = rate.context("the narration has no format before its data")?;
                    let start = reader.stream_position()?;
                    let left = length.saturating_sub(start);
                    // A recorder that died before finishing the header leaves
                    // a size of 0 or the maximum; the samples are still good.
                    let size = if size == 0 { left } else { u64::from(size) };
                    let samples = size.min(left) / 2;
                    let levels = levels(reader, samples, rate)?;
                    return Ok(Self {
                        file,
                        start,
                        samples,
                        rate,
                        levels,
                    });
                }
                _ => {}
            }
            reader.seek_relative(skip)?;
        }
    }

    pub fn duration_ms(&self) -> u64 {
        self.samples * 1_000 / u64::from(self.rate)
    }

    /// The samples from `from_ms` to `to_ms` as a WAV file of their own.
    pub fn wav(&self, from_ms: u64, to_ms: u64) -> Result<Vec<u8>> {
        let index = |ms: u64| (ms * u64::from(self.rate) / 1_000).min(self.samples);
        let (from, to) = (index(from_ms), index(to_ms));
        let mut out = wav_header(self.rate, ((to - from) * 2) as u32);
        let start = out.len();
        out.resize(start + (to - from) as usize * 2, 0);
        self.file
            .read_exact_at(&mut out[start..], self.start + from * 2)
            .context("could not read the narration")?;
        Ok(out)
    }

    /// Spans of speech in milliseconds, by energy.
    pub fn speech(&self) -> Vec<(u64, u64)> {
        let levels = &self.levels;
        if levels.is_empty() {
            return Vec::new();
        }
        let mut sorted = levels.clone();
        sorted.sort_by(f64::total_cmp);
        let floor = sorted[sorted.len() / 10];
        let speech = sorted[sorted.len() * 9 / 10];
        if sorted[sorted.len() - 1] < QUIETEST_SPEECH_RMS {
            return Vec::new();
        }
        // Someone talking without a pause has no quiet floor to measure, so
        // the level of the speech itself bounds the threshold.
        let threshold = (floor * 3.0)
            .clamp(MIN_THRESHOLD, MAX_THRESHOLD)
            .max(floor * 2.0)
            .min(speech * 0.5)
            .max(SILENCE_RMS);
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for (index, _) in levels.iter().enumerate().filter(|(_, l)| **l > threshold) {
            let start = index as u64 * WINDOW_MS;
            let end = (start + WINDOW_MS).min(self.duration_ms());
            match spans.last_mut() {
                Some(last) if start.saturating_sub(last.1) < MERGE_SILENCE_MS => last.1 = end,
                _ => spans.push((start, end)),
            }
        }
        spans.retain(|(start, end)| end > start);
        spans
    }

    /// The whole narration in pieces of at most [`MAX_CHUNK_MS`], cut where
    /// it is quietest so no word is split.
    pub fn chunks(&self) -> Vec<(u64, u64)> {
        let duration = self.duration_ms();
        let levels = &self.levels;
        let mut chunks = Vec::new();
        let mut start = 0;
        while duration - start > MAX_CHUNK_MS {
            let first = ((start + MIN_CHUNK_MS) / WINDOW_MS) as usize;
            let last = ((start + MAX_CHUNK_MS) / WINDOW_MS) as usize;
            let quietest = levels[first..last.min(levels.len())]
                .windows(CUT_WINDOWS)
                .enumerate()
                .min_by(|(_, a), (_, b)| a.iter().sum::<f64>().total_cmp(&b.iter().sum::<f64>()))
                .map_or(last, |(offset, _)| first + offset + CUT_WINDOWS / 2);
            let cut = quietest as u64 * WINDOW_MS;
            chunks.push((start, cut));
            start = cut;
        }
        if duration > start {
            chunks.push((start, duration));
        }
        chunks
    }
}

fn wav_header(rate: u32, size: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    out
}

fn levels(mut reader: impl Read, samples: u64, rate: u32) -> Result<Vec<f64>> {
    let window = (u64::from(rate) * WINDOW_MS / 1_000).max(1);
    let mut bytes = vec![0; window as usize * 2];
    let mut levels = Vec::with_capacity(samples.div_ceil(window) as usize);
    let mut left = samples;
    while left > 0 {
        let count = left.min(window);
        let bytes = &mut bytes[..count as usize * 2];
        reader
            .read_exact(bytes)
            .context("could not read the narration")?;
        let squares: f64 = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (f64::from(i16::from_le_bytes(*pair)) / 32_768.0).powi(2))
            .sum();
        levels.push((squares / count as f64).sqrt());
        left -= count;
    }
    Ok(levels)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const RATE: u64 = 16_000;

    /// A WAV that is loud during `spans` (ms) and silent elsewhere.
    pub(crate) fn wav(duration_ms: u64, spans: &[(u64, u64)]) -> Vec<u8> {
        let samples: Vec<i16> = (0..duration_ms * RATE / 1_000)
            .map(|i| {
                let ms = i * 1_000 / RATE;
                let loud = spans.iter().any(|&(a, b)| a <= ms && ms < b);
                if !loud {
                    0
                } else if i % 80 < 40 {
                    6_000
                } else {
                    -6_000
                }
            })
            .collect();
        let mut out = wav_header(RATE as u32, samples.len() as u32 * 2);
        out.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        out
    }

    fn opened(bytes: &[u8]) -> Result<Narration> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        Narration::read(file.path())
    }

    /// The reason goes into the summary, which leaves this machine.
    #[test]
    fn a_narration_that_is_gone_does_not_say_where_it_was() {
        let error = Narration::read(Path::new("/home/someone/audio.wav"));
        let error = format!("{:#}", error.err().unwrap());
        assert!(!error.contains("someone"), "{error}");
    }

    fn peak_memory_kb() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    #[test]
    #[ignore = "subprocess probe"]
    fn memory_probe_child() {
        let path = std::env::var_os("NARRATION").unwrap();
        let before = peak_memory_kb();
        let narration = Narration::read(Path::new(&path)).unwrap();
        assert_eq!(narration.duration_ms(), 30 * 60_000);
        assert!(narration.speech().is_empty());
        let chunks = narration.chunks();
        assert_eq!(chunks.len(), 10);
        assert!(narration.wav(chunks[9].0, chunks[9].1).is_ok());
        let grown = peak_memory_kb() - before;
        assert!(grown < 20_000, "reading 58 MB took {grown} kB");
    }

    #[test]
    fn a_long_narration_is_not_held_in_memory() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), wav(0, &[])).unwrap();
        file.as_file().set_len(44 + 30 * 60 * RATE * 2).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([concat!(module_path!(), "::memory_probe_child")
                .split_once("::")
                .unwrap()
                .1])
            .args(["--exact", "--ignored"])
            .env("NARRATION", file.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
    }

    #[test]
    fn speech_spans_join_across_short_silences_only() {
        let narration = opened(&wav(3_000, &[(500, 900), (1_100, 1_500), (2_200, 2_600)])).unwrap();
        assert_eq!(narration.speech(), [(500, 1_500), (2_200, 2_600)]);
        assert!(opened(&wav(1_000, &[])).unwrap().speech().is_empty());
    }

    #[test]
    fn talking_without_a_pause_is_still_speech() {
        let narration = opened(&wav(10_000, &[(0, 9_800)])).unwrap();
        assert_eq!(narration.speech(), [(0, 9_800)]);
    }

    #[test]
    fn long_narration_is_cut_in_its_pauses_and_loses_nothing() {
        let total = 12 * 60_000;
        let pauses = [(200_000, 201_000), (450_000, 451_000)];
        let narration = opened(&wav(
            total,
            &[(0, 200_000), (201_000, 450_000), (451_000, total)],
        ))
        .unwrap();
        let chunks = narration.chunks();
        assert_eq!(chunks.first().map(|c| c.0), Some(0));
        assert_eq!(chunks.last().map(|c| c.1), Some(total));
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
        }
        assert!(
            chunks.iter().all(|(a, b)| b - a <= MAX_CHUNK_MS),
            "{chunks:?}"
        );
        for (chunk, (from, to)) in chunks.iter().zip(pauses) {
            assert!(from < chunk.1 && chunk.1 < to, "{chunks:?}");
        }
        let bytes: usize = chunks
            .iter()
            .map(|&(a, b)| narration.wav(a, b).unwrap().len() - 44)
            .sum();
        assert_eq!(bytes as u64, total * RATE / 1_000 * 2);
    }

    #[test]
    fn an_unfinished_header_still_yields_its_samples() {
        let mut bytes = wav(1_000, &[(0, 1_000)]);
        bytes[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(opened(&bytes).unwrap().duration_ms(), 1_000);
        bytes[40..44].copy_from_slice(&0_u32.to_le_bytes());
        assert_eq!(opened(&bytes).unwrap().duration_ms(), 1_000);
        assert!(opened(b"RIFF").is_err());
        assert!(opened(&bytes[..30]).is_err());
    }
}
