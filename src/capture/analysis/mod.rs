//! Which moments matter and where: marks, keyframes and auto-crop.
//!
//! Push a sample of the recording every `CANDIDATE_INTERVAL_MS`, scaled to at
//! most `CANDIDATE_EDGE`, into [`Candidates`], then call [`analyse`] once the
//! session and transcript are complete.

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::capture::labels::Place;
use crate::capture::model::{Autocrop, Event, Keyframe, Mark, Session, Stroke, Target, Transcript};

pub mod autocrop;
mod candidates;
mod ink;
mod keyframes;
pub mod scale;
pub mod sketch;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

pub use autocrop::{Crop, CropKind, crop_frame, pixel_rect};
pub use candidates::{CANDIDATE_EDGE, CANDIDATE_INTERVAL_MS, Candidates};
pub use ink::{INK_FADE_MS, INK_HOLD_MS, OverlayLook};
pub use keyframes::{MAX_KEYFRAMES, keyframe_budget, said_per_keyframe};
pub use sketch::{
    COALESCE_MS, describe_event, describe_mark, mark_on_keyframe, marks_of, marks_on, pressed,
    settled_events, times,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub overlay: OverlayLook,
    pub autocrop: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            overlay: OverlayLook::default(),
            autocrop: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Analysis {
    /// Each with its `frame` set and its description complete: where a
    /// keyframe can't show all of a mark's ink, the description says so.
    pub marks: Vec<Mark>,
    /// Decode the frame on screen at `t`, which need not be a sampled one.
    /// `file` names where to write it and `crop` is set when it is cropped.
    pub keyframes: Vec<Keyframe>,
    /// One per keyframe when any is cropped, else empty.
    pub crops: Vec<Crop>,
    pub autocrop: Option<Autocrop>,
}

/// Finds the marks, keyframes and crops of a finished recording.
pub fn analyse(
    session: &Session,
    transcript: &Transcript,
    candidates: &Candidates,
    options: &Options,
) -> Analysis {
    let size = area_size(&session.target);
    let overlay = overlay_of(session, &options.overlay, size);
    let actions = without_drawing(&session.events, &session.strokes);
    let mut marks = marks_of(&session.strokes, size);
    let recording = keyframes::Recording {
        candidates,
        overlay: &overlay,
        transcript,
        duration_ms: session.duration_ms,
    };
    let budget = keyframe_budget(session.duration_ms);
    let selected = keyframes::select_keyframes(&recording, &mut marks, &actions, budget);

    let views: Vec<autocrop::View> = selected
        .iter()
        .map(|s| autocrop::View {
            t: s.keyframe.t,
            screen: s.screen,
            marks: (0..marks.len())
                .filter(|&i| mark_on_keyframe(&marks[i], &s.keyframe))
                .collect(),
            action: s.action.clone(),
        })
        .collect();
    // A crop bug must never cost the recording: fall back to the full frames.
    let cropped = catch_unwind(AssertUnwindSafe(|| {
        options
            .autocrop
            .then(|| autocrop::crops_for(session, &actions, &marks, &views, candidates, &overlay))
            .flatten()
    }))
    .unwrap_or_else(|_| {
        tracing::error!("auto-crop failed; keeping full frames");
        None
    });
    let mut keyframes: Vec<Keyframe> = selected.into_iter().map(|s| s.keyframe).collect();
    let (crops, autocrop) = match cropped {
        Some((crops, label)) => (crops, Some(Autocrop { label })),
        None => (Vec::new(), None),
    };
    for (keyframe, crop) in keyframes.iter_mut().zip(&crops) {
        keyframe.crop = (crop.kind != CropKind::Full).then_some(crop.rect);
    }
    Analysis {
        marks,
        keyframes,
        crops,
        autocrop,
    }
}

fn overlay_of<'a>(session: &'a Session, look: &'a OverlayLook, size: [f32; 2]) -> ink::Overlay<'a> {
    let mut overlay = ink::Overlay::new(
        &session.strokes,
        &session.pauses,
        &session.events,
        &session.cursor,
        look,
        size,
    );
    if let Some(output) = session.output {
        overlay.labels = Place::new(&session.target, output);
    }
    overlay
}

/// The captured area in logical units, never zero.
fn area_size(target: &Target) -> [f32; 2] {
    [target.frame.width, target.frame.height].map(|side| side.max(1.0) as f32)
}

/// The overlay holds the pointer while drawing, so a click or drag during a
/// stroke is the stroke itself, not something done to an app.
fn without_drawing(events: &[Event], strokes: &[Stroke]) -> Vec<Event> {
    const SLACK_MS: u64 = 50;
    events
        .iter()
        .filter(|event| {
            let t = event.time();
            !matches!(event, Event::Click { .. } | Event::Drag { .. })
                || !strokes
                    .iter()
                    .any(|s| s.t0 <= t + SLACK_MS && t <= s.t1 + SLACK_MS)
        })
        .cloned()
        .collect()
}
