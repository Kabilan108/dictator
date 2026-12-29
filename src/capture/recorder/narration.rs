//! The microphone alone as 16 kHz mono WAV, the input of transcription.

use std::path::Path;

use anyhow::{Context, Result};

use super::disk::{DiskFile, Storage};
use super::movie::SAMPLE_RATE;

const RATE: u32 = 16_000;
const KEEP_ONE_IN: usize = (SAMPLE_RATE / RATE) as usize;
const HEADER: usize = 44;
/// The low-pass filter's length; odd, so it delays by whole samples.
const TAPS: usize = 95;

pub(super) struct Narration {
    file: DiskFile,
    filter: [f32; TAPS],
    /// The last `TAPS - 1` samples, then what came after them.
    window: Vec<f32>,
    written: u32,
}

impl Narration {
    pub fn create(path: &Path) -> Result<Self> {
        let file =
            super::create_private(path).with_context(|| format!("create {}", path.display()))?;
        Self::on(file)
    }

    pub fn on(file: impl Storage) -> Result<Self> {
        let file = DiskFile::new(file)?;
        file.write_at(0, &header(0))?;
        Ok(Self {
            file,
            filter: low_pass(),
            // Half a filter of silence makes the first output line up with the
            // first input.
            window: vec![0.0; TAPS / 2],
            written: 0,
        })
    }

    /// Appends 48 kHz mono samples.
    pub fn push(&mut self, samples: &[f32]) -> Result<()> {
        self.window.extend_from_slice(samples);
        let mut bytes = Vec::with_capacity(samples.len() / KEEP_ONE_IN * 2 + 2);
        let mut at = 0;
        while at + TAPS <= self.window.len() {
            let sum: f32 = self.window[at..at + TAPS]
                .iter()
                .zip(&self.filter)
                .map(|(sample, weight)| sample * weight)
                .sum();
            let sample = (sum.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
            at += KEEP_ONE_IN;
        }
        self.window.drain(..at);
        let at = HEADER as u64 + u64::from(self.written);
        self.written += bytes.len() as u32;
        self.file
            .write_at(at, &bytes)
            // A header that is always right makes the file readable after a
            // crash.
            .and_then(|()| self.file.write_at(0, &header(self.written)))
            .context("write the narration")?;
        self.file.mark(HEADER as u64 + u64::from(self.written));
        Ok(())
    }

    /// Ends the file `end_ns` into the recording, dropping what is after that.
    /// The file ends there even if an earlier write failed, which is an error.
    pub fn finish_at(&mut self, end_ns: u64) -> Result<()> {
        let samples = u128::from(end_ns) * u128::from(RATE) / 1_000_000_000;
        let wanted = u32::try_from(samples * 2).context("the narration is too long")?;
        // Only what the filter still holds, and only if it is missing.
        let appended = if self.written < wanted {
            self.push(&[0.0; TAPS / 2])
        } else {
            Ok(())
        };
        self.file
            .finish_with(|file| {
                let there = file.len()?.saturating_sub(HEADER as u64) as u32;
                let data = wanted.min(there) & !1;
                file.set_len(HEADER as u64 + u64::from(data))?;
                file.write_all_at(&header(data), 0)
            })
            .context("write the narration")
            .and(appended)
    }
}

/// A windowed sinc that keeps speech and removes what 16 kHz cannot hold.
fn low_pass() -> [f32; TAPS] {
    let cutoff = 7_200.0 / f64::from(SAMPLE_RATE);
    let middle = (TAPS / 2) as f64;
    let mut filter = std::array::from_fn::<f64, TAPS, _>(|index| {
        use std::f64::consts::PI;
        let x = index as f64 - middle;
        let sinc = if x == 0.0 {
            2.0 * cutoff
        } else {
            (2.0 * PI * cutoff * x).sin() / (PI * x)
        };
        let phase = 2.0 * PI * index as f64 / (TAPS - 1) as f64;
        sinc * (0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos())
    });
    let sum: f64 = filter.iter().sum();
    filter.iter_mut().for_each(|weight| *weight /= sum);
    filter.map(|weight| weight as f32)
}

fn header(data: u32) -> [u8; HEADER] {
    let mut header = [0; HEADER];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        header[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
    };
    put(b"RIFF");
    put(&(data + HEADER as u32 - 8).to_le_bytes());
    put(b"WAVEfmt ");
    put(&16u32.to_le_bytes());
    put(&1u16.to_le_bytes());
    put(&1u16.to_le_bytes());
    put(&RATE.to_le_bytes());
    put(&(RATE * 2).to_le_bytes());
    put(&2u16.to_le_bytes());
    put(&16u16.to_le_bytes());
    put(b"data");
    put(&data.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hertz: f64, count: usize) -> Vec<f32> {
        (0..count)
            .map(|n| {
                let phase = 2.0 * std::f64::consts::PI * hertz * n as f64 / f64::from(SAMPLE_RATE);
                (phase.sin() * 0.5) as f32
            })
            .collect()
    }

    fn written(chunks: &[&[f32]]) -> Vec<f32> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audio.wav");
        let mut narration = Narration::create(&path).unwrap();
        for chunk in chunks {
            narration.push(chunk).unwrap();
        }
        narration.finish_at(u64::from(u32::MAX)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), HEADER + data);
        assert_eq!(&bytes[24..28], &RATE.to_le_bytes());
        bytes[HEADER..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|sample| f32::from(i16::from_le_bytes(*sample)) / f32::from(i16::MAX))
            .collect()
    }

    #[test]
    fn speech_keeps_its_timing_whatever_the_chunks() {
        let input = tone(440.0, SAMPLE_RATE as usize);
        let (a, rest) = input.split_at(1_000);
        let (b, c) = rest.split_at(7);
        let output = written(&[a, b, c]);
        assert_eq!(output.len(), RATE as usize);
        for (n, sample) in output.iter().enumerate().skip(100).take(15_000) {
            assert!((sample - input[n * KEEP_ONE_IN]).abs() < 0.01, "sample {n}");
        }
    }

    #[test]
    fn what_16_khz_cannot_hold_is_removed() {
        let output = written(&[&tone(11_000.0, SAMPLE_RATE as usize)]);
        let loudest = output[200..15_800]
            .iter()
            .fold(0f32, |most, s| most.max(s.abs()));
        assert!(loudest < 0.002, "an 11 kHz tone left {loudest}");
    }
}
