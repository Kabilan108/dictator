//! Looks closely at a moment of a finished capture: a dense numbered sheet of
//! frames, or the frames themselves.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/zoom.rs` and
//! `src/capture_host/annotate_read.rs` (MIT; see `LICENSE`).

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};

use super::canvas::{encode_png, resized};
use super::marks::{MarkEntry, find_mark};
use super::render::{MODEL_MAX_EDGE, zoom_cell, zoom_sheet};
use super::source::Movie;
use super::store::{Bundle, write_private};
use super::text::{format_clock_ms, join_words, parse_clock_ms};
use crate::capture::analysis::crop_frame;
use crate::capture::model::{Annotation, Frame, TimedText};

pub const DEFAULT_SPAN_MS: u64 = 2_000;
pub const DEFAULT_FRAMES: usize = 12;
pub const MAX_CELLS: usize = 48;
/// The most files one call writes: a close look, not a dump of the recording.
pub const MAX_FRAMES: usize = 240;
/// Frames decoded at once. Twelve 4K frames are 400 MB.
const BATCH: usize = 4;

/// Where to look.
#[derive(Clone, Copy, Debug)]
pub enum Focus<'a> {
    /// A time, or a phrase from the narration.
    At(&'a str),
    /// A mark, by number, pin or id, and the keyframe the number counts on.
    Mark(&'a str, Option<usize>),
}

#[derive(Clone, Copy, Debug)]
pub struct ZoomOptions {
    pub span_ms: u64,
    pub frames: usize,
    /// Show everything recorded even where the keyframes are cropped.
    pub full: bool,
}

impl Default for ZoomOptions {
    fn default() -> Self {
        Self {
            span_ms: DEFAULT_SPAN_MS,
            frames: DEFAULT_FRAMES,
            full: false,
        }
    }
}

/// A sheet written into the bundle's `zoom/` folder.
#[derive(Clone, Debug)]
pub struct Zoom {
    pub path: PathBuf,
    pub from_ms: u64,
    pub to_ms: u64,
    /// The time of each numbered frame.
    pub times: Vec<u64>,
    pub said: String,
    /// The mark asked for: the line that names it, and its data.
    pub mark: Option<(String, Value)>,
}

impl Zoom {
    pub fn text(&self) -> String {
        let frames: Vec<String> = self
            .times
            .iter()
            .enumerate()
            .map(|(index, t)| format!("#{} {}", index + 1, format_clock_ms(*t)))
            .collect();
        let mut out = String::new();
        if let Some((line, _)) = &self.mark {
            out.push_str(&format!("{line}\n"));
        }
        out.push_str(&format!(
            "{}\n{} → {}, {} frames: {}\n",
            self.path.display(),
            format_clock_ms(self.from_ms),
            format_clock_ms(self.to_ms),
            frames.len(),
            frames.join(", ")
        ));
        if !self.said.is_empty() {
            out.push_str(&format!("Said: “{}”\n", self.said));
        }
        out
    }

    pub fn json(&self) -> Value {
        let cells: Vec<Value> = self
            .times
            .iter()
            .enumerate()
            .map(
                |(index, t)| json!({"index": index + 1, "time_ms": t, "time": format_clock_ms(*t)}),
            )
            .collect();
        json!({
            "path": self.path,
            "from_ms": self.from_ms,
            "to_ms": self.to_ms,
            "mark": self.mark.as_ref().map(|(_, mark)| mark),
            "cells": cells,
            "said": self.said,
        })
    }
}

pub fn zoom(
    bundle: &Bundle,
    movie: &dyn Movie,
    focus: Focus,
    options: ZoomOptions,
) -> Result<Zoom> {
    ensure!(options.span_ms > 0, "the span must be longer than nothing");
    ensure!(
        (1..=MAX_CELLS).contains(&options.frames),
        "a sheet holds 1 to {MAX_CELLS} frames"
    );
    let annotation = &bundle.annotation;
    let duration = annotation.duration_ms;
    let video = bundle.video()?;
    let mut mark: Option<MarkEntry> = None;
    let (anchor, (from_ms, to_ms)) = match focus {
        Focus::At(at) => {
            let t = resolve_moment(annotation, at)?;
            ensure!(
                t <= duration,
                "{} is past the end ({})",
                format_clock_ms(t),
                format_clock_ms(duration)
            );
            (t, window(t, options.span_ms, duration))
        }
        Focus::Mark(query, keyframe) => {
            let entry = find_mark(annotation, query, keyframe).map_err(|error| anyhow!(error))?;
            let (t0, t1) = (entry.mark.t0, entry.mark.t1);
            mark = Some(entry);
            (
                // One frame of a mark shows it finished, not about to start.
                t1.min(duration),
                mark_window(t0, t1, options.span_ms, duration),
            )
        }
    };
    let times = if options.frames == 1 {
        vec![anchor]
    } else {
        sample_times(from_ms, to_ms, options.frames)
    };

    // One crop for the whole sheet: the point is to compare its frames.
    let crop = mark
        .as_ref()
        .and_then(|entry| entry.keyframe)
        .map_or_else(
            || crop_over(annotation, anchor, from_ms, to_ms),
            |index| {
                annotation
                    .keyframes
                    .iter()
                    .find(|k| k.index == index)
                    .and_then(|k| k.crop)
            },
        )
        .filter(|_| !options.full);
    let mut cells: Vec<(Frame, String)> = Vec::with_capacity(times.len());
    for batch in times.chunks(BATCH) {
        // A crop needs its pixels at full size; a whole frame can be decoded
        // at the size it will be shown.
        let decode_edge = if crop.is_some() { 0 } else { MODEL_MAX_EDGE };
        let frames = movie.frames_at(&video, batch, decode_edge)?;
        ensure!(
            frames.len() == batch.len(),
            "the video gave {} of {} frames",
            frames.len(),
            batch.len()
        );
        for (mut frame, t) in frames.into_iter().zip(batch) {
            if let Some(crop) = crop {
                frame = crop_frame(&frame, crop);
            }
            let aspect = frame.width as f32 / frame.height as f32;
            let (width, height, _) = zoom_cell(times.len(), aspect);
            if frame.width > width {
                frame = resized(&frame, width, height);
            }
            cells.push((frame, format_clock_ms(*t)));
        }
    }
    let sheet = zoom_sheet(&cells).context("no frames could be decoded")?;

    // One frame shows its moment rather than the window around it, so two
    // moments in one window must not share a file.
    let name = match times.as_slice() {
        [at] => format!("zoom-{from_ms}-{to_ms}-at-{at}.png"),
        _ => format!("zoom-{from_ms}-{to_ms}.png"),
    };
    let path = bundle.zoom_dir(None)?.join(name);
    write_private(&path, &encode_png(&sheet)?)?;
    Ok(Zoom {
        path,
        from_ms,
        to_ms,
        said: said_between(annotation, from_ms, to_ms),
        mark: mark.map(|entry| (entry.line(), entry.json())),
        times,
    })
}

/// Files written for a range of time.
#[derive(Clone, Debug)]
pub struct FrameRange {
    pub from_ms: u64,
    pub to_ms: u64,
    pub fps: u32,
    pub frames: Vec<(u64, PathBuf)>,
}

impl FrameRange {
    pub fn json(&self) -> Value {
        json!({
            "from_ms": self.from_ms,
            "to_ms": self.to_ms,
            "fps": self.fps,
            "times_ms": self.frames.iter().map(|(t, _)| t).collect::<Vec<_>>(),
            "paths": self.frames.iter().map(|(_, path)| path).collect::<Vec<_>>(),
        })
    }
}

/// Writes one plain PNG for each frame of a range, at full size. Without a
/// video, gives the keyframes inside the range instead.
pub fn frames(
    bundle: &Bundle,
    movie: &dyn Movie,
    from_ms: u64,
    to_ms: u64,
    fps: u32,
) -> Result<FrameRange> {
    ensure!((1..=240).contains(&fps), "fps must be between 1 and 240");
    let to_ms = to_ms.min(bundle.annotation.duration_ms);
    ensure!(from_ms <= to_ms, "the range ends before it starts");
    let count = (to_ms - from_ms) * u64::from(fps) / 1_000 + 1;
    ensure!(
        count <= MAX_FRAMES as u64,
        "a range gives at most {MAX_FRAMES} frames; narrow it or lower the fps"
    );
    let mut range = FrameRange {
        from_ms,
        to_ms,
        fps,
        frames: Vec::new(),
    };
    if bundle.annotation.video.is_none() {
        for keyframe in &bundle.annotation.keyframes {
            if (from_ms..=to_ms).contains(&keyframe.t) {
                range
                    .frames
                    .push((keyframe.t, bundle.file(&keyframe.file)?));
            }
        }
        return Ok(range);
    }
    let video = bundle.video()?;
    let dir = bundle.zoom_dir(Some(&format!("range-{from_ms}-{to_ms}")))?;
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name();
        let old = name.to_string_lossy();
        if old.starts_with("frame-") && old.ends_with(".png") {
            std::fs::remove_file(entry.path())?;
        }
    }
    let times: Vec<u64> = (0..count)
        .map(|index| from_ms + index * 1_000 / u64::from(fps))
        .collect();
    for batch in times.chunks(BATCH) {
        for (frame, t) in movie.frames_at(&video, batch, 0)?.into_iter().zip(batch) {
            let path = dir.join(format!("frame-{:03}.png", range.frames.len() + 1));
            write_private(&path, &encode_png(&frame)?)?;
            range.frames.push((*t, path));
        }
    }
    Ok(range)
}

/// A time (`0:12`, `12.5`) or a phrase from the narration.
pub fn resolve_moment(annotation: &Annotation, at: &str) -> Result<u64> {
    parse_clock_ms(at)
        .or_else(|| find_phrase(annotation, at))
        .with_context(|| format!("“{at}” is neither a time nor a phrase in the narration"))
}

fn tokens(text: &str) -> Vec<String> {
    text.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn find_phrase(annotation: &Annotation, phrase: &str) -> Option<u64> {
    let wanted = tokens(phrase);
    if wanted.is_empty() {
        return None;
    }
    let transcript = &annotation.transcript;
    let spoken: Vec<(String, u64)> = transcript
        .words
        .iter()
        .flat_map(|word| tokens(&word.text).into_iter().map(|token| (token, word.t0)))
        .collect();
    if let Some(run) = spoken
        .windows(wanted.len())
        .find(|run| run.iter().map(|(token, _)| token).eq(&wanted))
    {
        return Some(run[0].1);
    }
    let joined = wanted.join(" ");
    transcript
        .segments
        .iter()
        .find(|segment| tokens(&segment.text).join(" ").contains(&joined))
        .map(|segment| segment.t0)
}

/// A quarter of the span before the moment and the rest after: what someone
/// points at usually happens as they say it or just after.
fn window(at_ms: u64, span_ms: u64, duration_ms: u64) -> (u64, u64) {
    let span = span_ms.min(duration_ms);
    let from = at_ms
        .saturating_sub(span / 4)
        .min(duration_ms.saturating_sub(span));
    (from, from + span)
}

/// The whole mark with half a second either side, centred.
fn mark_window(t0: u64, t1: u64, span_ms: u64, duration_ms: u64) -> (u64, u64) {
    let span = span_ms.max(t1.saturating_sub(t0) + 1_000).min(duration_ms);
    let from = (t0 / 2 + t1 / 2)
        .saturating_sub(span / 2)
        .min(duration_ms.saturating_sub(span));
    (from, from + span)
}

/// Evenly spaced times across a range, both ends included.
fn sample_times(from: u64, to: u64, count: usize) -> Vec<u64> {
    let steps = count.saturating_sub(1).max(1) as u64;
    let mut times: Vec<u64> = (0..count as u64)
        .map(|index| from + (to - from) * index / steps)
        .collect();
    times.dedup();
    times
}

/// Timed words when there are any, so a pause inside a sentence is silent.
fn said_between(annotation: &Annotation, from: u64, to: u64) -> String {
    let transcript = &annotation.transcript;
    let spoken = |spans: &[TimedText]| {
        let inside: Vec<TimedText> = spans
            .iter()
            .filter(|span| span.t1 >= from && span.t0 <= to)
            .cloned()
            .collect();
        join_words(&inside)
    };
    if transcript.words.is_empty() {
        spoken(&transcript.segments)
    } else {
        spoken(&transcript.words)
    }
}

/// A crop holding what every keyframe from `from` to `to`, and the one nearest
/// `at`, was cropped to. `None` when any of them is shown whole.
fn crop_over(annotation: &Annotation, at: u64, from: u64, to: u64) -> Option<[f32; 4]> {
    let keyframes = &annotation.keyframes;
    let nearest = keyframes.iter().min_by_key(|k| k.t.abs_diff(at))?;
    keyframes
        .iter()
        .filter(|keyframe| (from..=to).contains(&keyframe.t))
        .try_fold(nearest.crop?, |all, keyframe| {
            let crop = keyframe.crop?;
            Some([
                all[0].min(crop[0]),
                all[1].min(crop[1]),
                all[2].max(crop[2]),
                all[3].max(crop[3]),
            ])
        })
}

#[cfg(test)]
mod tests {
    use super::super::canvas::decode_png;
    use super::super::fixture;
    use super::*;

    #[test]
    fn windows_stay_inside_the_recording() {
        assert_eq!(window(10_000, 2_000, 60_000), (9_500, 11_500));
        assert_eq!(window(0, 2_000, 60_000), (0, 2_000));
        assert_eq!(window(60_000, 2_000, 60_000), (58_000, 60_000));
        assert_eq!(window(500, 2_000, 1_000), (0, 1_000));
        assert_eq!(mark_window(5_000, 9_000, 2_000, 60_000), (4_500, 9_500));
        assert_eq!(sample_times(0, 1_000, 5), [0, 250, 500, 750, 1_000]);
        assert_eq!(sample_times(5, 5, 4), [5]);
    }

    #[test]
    fn a_sheet_is_cropped_to_everything_shown_in_its_window() {
        let mut annotation = fixture::annotation();
        annotation.keyframes[2].crop = Some([0.1, 0.3, 0.5, 0.9]);
        let around = |from, to| crop_over(&annotation, 9_200, from, to);
        assert_eq!(around(9_000, 10_000), Some([0.2, 0.2, 0.98, 0.8]));
        assert_eq!(around(8_000, 10_000), Some([0.1, 0.2, 0.98, 0.9]));
        assert_eq!(around(6_000, 10_000), None, "one of them is shown whole");
    }

    #[test]
    fn moments_are_times_or_phrases_that_were_said() {
        let mut annotation = fixture::annotation();
        for (at, t) in [
            ("0:03", 3_000),
            ("the save button", 2_200),
            ("Save Button!", 2_500),
        ] {
            assert_eq!(resolve_moment(&annotation, at).unwrap(), t, "{at}");
        }
        assert!(resolve_moment(&annotation, "quarterly revenue").is_err());
        annotation.transcript.words.clear();
        assert!(resolve_moment(&annotation, "save button").is_ok());
    }

    #[test]
    fn a_sheet_covers_a_moment_and_says_what_was_said() {
        let (_root, bundle) = fixture::on_disk();
        let sheet = zoom(
            &bundle,
            &fixture::Screen,
            Focus::At("the save button"),
            ZoomOptions::default(),
        )
        .unwrap();
        assert_eq!((sheet.from_ms, sheet.to_ms), (1_700, 3_700));
        assert_eq!(sheet.times.len(), 12);
        assert!(sheet.said.contains("save button"), "{}", sheet.said);
        assert!(sheet.path.ends_with("zoom/zoom-1700-3700.png"));
        let image = decode_png(&std::fs::read(&sheet.path).unwrap()).unwrap();
        assert!(image.width.max(image.height) <= MODEL_MAX_EDGE);
        assert!(image.width > 1_200, "{}", image.width);
        assert!(sheet.text().contains("#12 0:03.700"), "{}", sheet.text());
        assert_eq!(sheet.json()["cells"][11]["time_ms"], 3_700);
        assert!(sheet.json()["mark"].is_null());
    }

    #[test]
    fn a_mark_is_shown_whole_and_one_frame_shows_it_finished() {
        let (_root, bundle) = fixture::on_disk();
        let options = ZoomOptions {
            frames: 1,
            ..ZoomOptions::default()
        };
        let sheet = zoom(&bundle, &fixture::Screen, Focus::Mark("2", None), options).unwrap();
        let mark = bundle
            .annotation
            .marks
            .iter()
            .find(|m| m.id == "m2")
            .unwrap();
        assert!(sheet.from_ms <= mark.t0 && mark.t1 <= sheet.to_ms);
        assert_eq!(sheet.times, [mark.t1]);
        assert!(sheet.text().starts_with("#1 ✎② "), "{}", sheet.text());
        assert_eq!(sheet.json()["mark"]["id"], "m2");
        let error = zoom(&bundle, &fixture::Screen, Focus::Mark("9", None), options).unwrap_err();
        assert_eq!(error.to_string(), "this capture has no mark 9");
    }

    #[test]
    fn a_range_writes_full_frames_and_replaces_its_own() {
        let (_root, bundle) = fixture::on_disk();
        let dense = frames(&bundle, &fixture::Screen, 1_000, 2_000, 8).unwrap();
        assert_eq!(dense.frames.len(), 9);
        let sparse = frames(&bundle, &fixture::Screen, 1_000, 2_000, 2).unwrap();
        assert_eq!(
            sparse.frames.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            [1_000, 1_500, 2_000]
        );
        let dir = sparse.frames[0].1.parent().unwrap();
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 3);
        let image = decode_png(&std::fs::read(&sparse.frames[0].1).unwrap()).unwrap();
        assert_eq!((image.width, image.height), fixture::size());

        let end = bundle.annotation.duration_ms;
        let clamped = frames(&bundle, &fixture::Screen, end - 500, end + 9_000, 2).unwrap();
        assert_eq!(clamped.to_ms, end);
        assert!(frames(&bundle, &fixture::Screen, 0, end, 240).is_err());
        assert!(frames(&bundle, &fixture::Screen, 2_000, 1_000, 4).is_err());
    }

    #[test]
    fn without_a_video_a_range_gives_its_keyframes_and_zoom_says_why_not() {
        let (_root, mut bundle) = fixture::on_disk();
        bundle.annotation.video = None;
        let end = bundle.annotation.duration_ms;
        let found = frames(&bundle, &fixture::Screen, 0, end, 1).unwrap();
        assert_eq!(found.frames.len(), bundle.annotation.keyframes.len());
        let error = zoom(
            &bundle,
            &fixture::Screen,
            Focus::At("0:01"),
            ZoomOptions::default(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "this capture has no video");
    }
}
