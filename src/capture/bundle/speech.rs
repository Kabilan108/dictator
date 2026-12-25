//! Finds speech in the narration and cuts it into pieces a provider accepts.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/audio.rs` (MIT; see
//! `LICENSE`), except the chunking.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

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

/// 16-bit mono PCM read from a WAV file.
pub struct Narration {
    rate: u32,
    samples: Vec<i16>,
}

impl Narration {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
            "the narration is not a WAV file"
        );
        let mut rest = &bytes[12..];
        let mut rate = None;
        while let Some((header, body)) = rest.split_at_checked(8) {
            let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
            match &header[..4] {
                b"fmt " => {
                    ensure!(body.len() >= 16, "the narration's WAV header is cut short");
                    let word = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
                    ensure!(
                        word(2) == 1 && word(14) == 16,
                        "the narration must be 16-bit mono"
                    );
                    let hz = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                    ensure!(hz > 0, "the narration has no sample rate");
                    rate = Some(hz);
                }
                b"data" => {
                    let rate = rate.context("the narration has no format before its data")?;
                    // A recorder that died before finishing the header leaves
                    // a size of 0 or the maximum; the samples are still good.
                    let size = if size == 0 { body.len() } else { size };
                    let samples = body[..size.min(body.len())]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                        .collect();
                    return Ok(Self { rate, samples });
                }
                _ => {}
            }
            rest = body.get(size + size % 2..).unwrap_or_default();
        }
        bail!("the narration holds no audio")
    }

    pub fn duration_ms(&self) -> u64 {
        self.samples.len() as u64 * 1_000 / u64::from(self.rate)
    }

    fn index(&self, ms: u64) -> usize {
        ((ms * u64::from(self.rate) / 1_000) as usize).min(self.samples.len())
    }

    /// The samples from `from_ms` to `to_ms` as a WAV file of their own.
    pub fn wav(&self, from_ms: u64, to_ms: u64) -> Vec<u8> {
        let samples = &self.samples[self.index(from_ms)..self.index(to_ms)];
        let size = samples.len() as u32 * 2;
        let mut out = Vec::with_capacity(44 + size as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + size).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&self.rate.to_le_bytes());
        out.extend_from_slice(&(self.rate * 2).to_le_bytes());
        out.extend_from_slice(&2_u16.to_le_bytes());
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&size.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    /// Loudness of each 50 ms, as a fraction of full scale.
    fn levels(&self) -> Vec<f64> {
        let window = (u64::from(self.rate) * WINDOW_MS / 1_000).max(1) as usize;
        self.samples
            .chunks(window)
            .map(|chunk| {
                let squares: f64 = chunk
                    .iter()
                    .map(|&x| (f64::from(x) / 32_768.0).powi(2))
                    .sum();
                (squares / chunk.len() as f64).sqrt()
            })
            .collect()
    }

    /// Spans of speech in milliseconds, by energy.
    pub fn speech(&self) -> Vec<(u64, u64)> {
        let levels = self.levels();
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
        let levels = self.levels();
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const RATE: u64 = 16_000;

    /// A WAV that is loud during `spans` (ms) and silent elsewhere.
    pub(crate) fn wav(duration_ms: u64, spans: &[(u64, u64)]) -> Vec<u8> {
        let samples = (0..duration_ms * RATE / 1_000)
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
        let narration = Narration {
            rate: RATE as u32,
            samples,
        };
        narration.wav(0, duration_ms)
    }

    #[test]
    fn speech_spans_join_across_short_silences_only() {
        let narration =
            Narration::parse(&wav(3_000, &[(500, 900), (1_100, 1_500), (2_200, 2_600)])).unwrap();
        assert_eq!(narration.speech(), [(500, 1_500), (2_200, 2_600)]);
        assert!(
            Narration::parse(&wav(1_000, &[]))
                .unwrap()
                .speech()
                .is_empty()
        );
    }

    #[test]
    fn talking_without_a_pause_is_still_speech() {
        let narration = Narration::parse(&wav(10_000, &[(0, 9_800)])).unwrap();
        assert_eq!(narration.speech(), [(0, 9_800)]);
    }

    #[test]
    fn long_narration_is_cut_in_its_pauses_and_loses_nothing() {
        let total = 12 * 60_000;
        let pauses = [(200_000, 201_000), (450_000, 451_000)];
        let narration = Narration::parse(&wav(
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
            .map(|&(a, b)| narration.wav(a, b).len() - 44)
            .sum();
        assert_eq!(bytes as u64, total * RATE / 1_000 * 2);
    }

    #[test]
    fn an_unfinished_header_still_yields_its_samples() {
        let mut bytes = wav(1_000, &[(0, 1_000)]);
        bytes[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Narration::parse(&bytes).unwrap().duration_ms(), 1_000);
        bytes[40..44].copy_from_slice(&0_u32.to_le_bytes());
        assert_eq!(Narration::parse(&bytes).unwrap().duration_ms(), 1_000);
        assert!(Narration::parse(b"RIFF").is_err());
        assert!(Narration::parse(&bytes[..30]).is_err());
    }
}
