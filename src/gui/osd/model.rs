//! What the island shows, decided from the OSD stream alone: a state machine
//! over the daemon's events and the level history the dot scope reads. The
//! capture service only says whether its toolbar is in the island's place.
//! Times are seconds on the OSD's own clock.

use std::collections::VecDeque;

use crate::visual::{PreviewEvent, StateEvent, StateValue};

use super::placement::Toolbar;

/// Meter samples kept: a little over two seconds, more than the scope shows.
const HISTORY: usize = 72;
/// How long a paste stays on screen once it starts.
const PASTED_HOLD: f64 = 1.2;
/// The shortest an error stays, even when the daemon goes idle sooner.
const FAILED_HOLD: f64 = 2.4;
/// The longest an error stays when the daemon never reports idle.
const FAILED_CAP: f64 = 8.0;
/// How long a recording that looked gated may stay transcribing before the
/// island comes back for it.
const DISCARD_GRACE: f64 = 0.45;
/// The daemon's gate (`audio::timeline::gate`): shorter than this, or never
/// louder than -50 dBFS, and the recording is dropped without an upload.
const GATE_MIN_MS: i64 = 300;
const GATE_SILENCE_RMS: f32 = 0.003_162;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Input {
    State(StateEvent),
    Meter {
        rms: f32,
        peak: f32,
    },
    Preview(PreviewEvent),
    Disconnected,
    /// A screen recording's toolbar came up at the bottom of the screen,
    /// became its card, or went.
    Toolbar(Toolbar),
}

/// The newest live preview of a recording: the words two previews agreed
/// on, then the newest, which may still change.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PreviewText {
    pub(super) seq: u64,
    pub(super) stable: String,
    pub(super) tentative: String,
    /// Older words of a long recording were left out of the preview.
    pub(super) truncated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Mode {
    Hidden,
    Recording {
        since: f64,
        base_ms: i64,
        preview: Option<PreviewText>,
    },
    /// The recording looked like one the gate drops: the island leaves at
    /// once, and comes back as transcribing if the daemon keeps at it.
    Discarding {
        since: f64,
        duration_ms: i64,
        preview: Option<PreviewText>,
    },
    /// The preview stays up while the whole recording is transcribed.
    Transcribing {
        duration_ms: i64,
        preview: Option<PreviewText>,
    },
    Pasted {
        transcript: Option<String>,
        until: f64,
    },
    Failed {
        message: String,
        since: f64,
        idle: bool,
    },
    Leaving,
}

pub(super) struct Model {
    pub(super) mode: Mode,
    daemon: StateValue,
    loudest: f32,
    recording_id: u64,
    pub(super) toolbar: Toolbar,
    pub(super) levels: Levels,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            mode: Mode::Hidden,
            daemon: StateValue::Idle,
            loudest: 0.0,
            recording_id: 0,
            toolbar: Toolbar::Gone,
            levels: Levels::default(),
        }
    }
}

impl Model {
    /// Whether the island should be out of the edge.
    pub(super) fn present(&self) -> bool {
        matches!(
            self.mode,
            Mode::Recording { .. }
                | Mode::Transcribing { .. }
                | Mode::Pasted { .. }
                | Mode::Failed { .. }
        )
    }

    pub(super) fn recording(&self) -> bool {
        matches!(self.mode, Mode::Recording { .. })
    }

    /// Monotonic counter incremented each time a new recording starts.
    pub(super) fn recording_id(&self) -> u64 {
        self.recording_id
    }

    /// The live preview the island shows.
    pub(super) fn preview(&self) -> Option<&PreviewText> {
        match &self.mode {
            Mode::Recording { preview, .. } | Mode::Transcribing { preview, .. } => {
                preview.as_ref()
            }
            _ => None,
        }
    }

    /// The elapsed time a recording shows at `now`.
    pub(super) fn elapsed_ms(&self, now: f64) -> i64 {
        match self.mode {
            Mode::Recording { since, base_ms, .. } => {
                base_ms + ((now - since).max(0.0) * 1000.0) as i64
            }
            Mode::Transcribing { duration_ms, .. } | Mode::Discarding { duration_ms, .. } => {
                duration_ms
            }
            _ => 0,
        }
    }

    pub(super) fn apply(&mut self, input: Input, at: f64) {
        match input {
            Input::Meter { rms, peak } => {
                if self.recording() {
                    self.loudest = self.loudest.max(rms);
                    self.levels.push(meter_level(rms, peak), at);
                }
            }
            Input::Disconnected => {
                self.daemon = StateValue::Idle;
                if self.mode != Mode::Hidden {
                    self.mode = Mode::Leaving;
                }
            }
            Input::Toolbar(toolbar) => self.toolbar = toolbar,
            Input::State(event) => self.state(event, at),
            Input::Preview(event) => self.update_preview(event),
        }
    }

    /// Takes a newer preview of the current recording; an older or empty one
    /// is dropped, and so is one with no recording to show it.
    fn update_preview(&mut self, event: PreviewEvent) {
        let (Mode::Recording { preview, .. }
        | Mode::Discarding { preview, .. }
        | Mode::Transcribing { preview, .. }) = &mut self.mode
        else {
            return;
        };
        if preview
            .as_ref()
            .is_some_and(|current| event.seq <= current.seq)
            || (event.text.trim().is_empty() && event.tentative.trim().is_empty())
        {
            return;
        }
        *preview = Some(PreviewText {
            seq: event.seq,
            stable: event.text.trim().to_owned(),
            tentative: event.tentative.trim().to_owned(),
            truncated: event.truncated,
        });
    }

    /// Moves the preview out of a recording that is ending.
    fn take_preview(&mut self) -> Option<PreviewText> {
        match &mut self.mode {
            Mode::Recording { preview, .. } | Mode::Discarding { preview, .. } => preview.take(),
            _ => None,
        }
    }

    fn state(&mut self, event: StateEvent, at: f64) {
        let StateEvent {
            value,
            recording_duration_ms: duration_ms,
            message,
            provider: _,
            text,
        } = event;
        self.daemon = value;
        match value {
            StateValue::Recording => {
                if !self.recording() {
                    self.recording_id = self.recording_id.wrapping_add(1);
                    self.mode = Mode::Recording {
                        since: at,
                        base_ms: duration_ms.unwrap_or(0).max(0),
                        preview: None,
                    };
                    self.loudest = 0.0;
                    self.levels.reset();
                }
            }
            StateValue::Transcribing => {
                let was_recording = self.recording();
                let duration_ms = duration_ms.unwrap_or_else(|| self.elapsed_ms(at)).max(0);
                if matches!(self.mode, Mode::Transcribing { .. }) {
                    return;
                }
                let preview = self.take_preview();
                self.mode = if was_recording && likely_discarded(duration_ms, self.loudest) {
                    Mode::Discarding {
                        since: at,
                        duration_ms,
                        preview,
                    }
                } else {
                    Mode::Transcribing {
                        duration_ms,
                        preview,
                    }
                };
            }
            StateValue::Typing => {
                if !matches!(self.mode, Mode::Pasted { .. }) {
                    self.mode = Mode::Pasted {
                        transcript: non_blank(text),
                        until: at + PASTED_HOLD,
                    };
                }
            }
            StateValue::Error => {
                let message =
                    sentence_case(message.trim()).unwrap_or_else(|| "Dictation failed".to_string());
                self.mode = Mode::Failed {
                    message,
                    since: at,
                    idle: false,
                };
            }
            StateValue::Idle => match &mut self.mode {
                Mode::Hidden | Mode::Pasted { .. } => {}
                Mode::Failed { idle, .. } => *idle = true,
                _ => self.mode = Mode::Leaving,
            },
        }
    }

    /// Fires whatever deadline `now` has reached.
    pub(super) fn tick(&mut self, now: f64) {
        let next = match &self.mode {
            Mode::Pasted { until, .. } if now >= *until && self.daemon != StateValue::Typing => {
                Some(Mode::Leaving)
            }
            Mode::Failed { since, idle, .. }
                if (*idle && now >= since + FAILED_HOLD) || now >= since + FAILED_CAP =>
            {
                Some(Mode::Leaving)
            }
            Mode::Discarding {
                since,
                duration_ms,
                preview,
            } if now >= since + DISCARD_GRACE && self.daemon == StateValue::Transcribing => {
                Some(Mode::Transcribing {
                    duration_ms: *duration_ms,
                    preview: preview.clone(),
                })
            }
            _ => None,
        };
        if let Some(mode) = next {
            self.mode = mode;
        }
    }

    /// When [`Self::tick`] next has something to do.
    pub(super) fn deadline(&self) -> Option<f64> {
        match &self.mode {
            Mode::Pasted { until, .. } => Some(*until),
            Mode::Failed { since, idle, .. } => {
                Some(since + if *idle { FAILED_HOLD } else { FAILED_CAP })
            }
            Mode::Discarding { since, .. } => Some(since + DISCARD_GRACE),
            _ => None,
        }
    }

    /// The island has gone back into the edge.
    pub(super) fn retracted(&mut self) {
        if self.mode == Mode::Leaving {
            self.mode = Mode::Hidden;
        }
    }
}

/// The daemon's error messages are lower case (`transcription failed`).
fn sentence_case(message: &str) -> Option<String> {
    let mut chars = message.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

fn non_blank(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

fn likely_discarded(duration_ms: i64, loudest_rms: f32) -> bool {
    duration_ms < GATE_MIN_MS || loudest_rms < GATE_SILENCE_RMS
}

/// A meter sample as a 0 to 0.92 level: dBFS for the body of speech, the
/// peak for transients. The mapping the shell's dictation pill was tuned on.
pub(super) fn meter_level(rms: f32, peak: f32) -> f32 {
    if !rms.is_finite() || !peak.is_finite() {
        return 0.0;
    }
    let decibels = 20.0 * rms.max(1e-8).log10();
    let body = ((decibels + 50.0) / 38.0).clamp(0.0, 1.0).powf(0.65);
    let transient = ((peak - 0.03) / 0.77).clamp(0.0, 1.0).sqrt();
    (body * 0.88).max(transient * 0.55).clamp(0.0, 0.92)
}

/// Quick to rise, slower to fall, so syllables read as words.
fn follow(previous: f32, target: f32) -> f32 {
    if target > previous {
        previous * 0.45 + target * 0.55
    } else {
        previous * 0.75 + target * 0.25
    }
}

/// How much of a column a level lights, 0 to 1: quiet room noise stays flat.
pub(super) fn bar_shape(level: f32) -> f32 {
    ((level - 0.2) / 0.8).clamp(0.0, 1.0).powf(1.35)
}

#[derive(Default)]
pub(super) struct Levels {
    /// Smoothed levels with the time each arrived.
    samples: VecDeque<(f64, f32)>,
    smoothed: f32,
}

impl Levels {
    fn reset(&mut self) {
        self.samples.clear();
        self.smoothed = 0.0;
    }

    pub(super) fn push(&mut self, level: f32, at: f64) {
        self.smoothed = follow(self.smoothed, level);
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back((at, self.smoothed));
    }

    /// The smoothed level at `t`, interpolated between the samples around it.
    pub(super) fn at(&self, t: f64) -> f32 {
        let Some(&(last_at, last)) = self.samples.back() else {
            return 0.0;
        };
        if t >= last_at {
            return last;
        }
        let mut later = (last_at, last);
        for &(at, level) in self.samples.iter().rev().skip(1) {
            if at <= t {
                let span = (later.0 - at).max(1e-6);
                let share = ((t - at) / span) as f32;
                return level + (later.1 - level) * share;
            }
            later = (at, level);
        }
        later.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::visual::new_state_event;

    fn state(value: StateValue, duration_ms: Option<i64>) -> Input {
        Input::State(StateEvent {
            recording_duration_ms: duration_ms,
            ..new_state_event(value, None, "")
        })
    }

    fn speak(model: &mut Model, from: f64, seconds: f64) {
        let mut t = from;
        while t < from + seconds {
            model.apply(
                Input::Meter {
                    rms: 0.05,
                    peak: 0.3,
                },
                t,
            );
            t += 1.0 / 30.0;
        }
    }

    #[test]
    fn meter_level_maps_silence_to_zero_and_speech_up_to_a_ceiling() {
        assert_eq!(meter_level(0.0, 0.0), 0.0);
        assert_eq!(meter_level(0.003, 0.01), 0.0);
        assert!(meter_level(0.05, 0.3) > 0.6);
        assert_eq!(meter_level(1.0, 1.0), 0.88);
        assert_eq!(meter_level(f32::NAN, 0.5), 0.0);
        assert_eq!(bar_shape(0.1), 0.0);
        assert!((bar_shape(1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_dictation_runs_recording_transcribing_pasted_then_leaves() {
        let mut model = Model::default();
        model.apply(
            Input::State(
                new_state_event(StateValue::Recording, Some(Duration::ZERO), "")
                    .with_provider("openai"),
            ),
            0.1,
        );
        assert!(model.recording());
        speak(&mut model, 0.1, 3.0);
        assert_eq!(model.elapsed_ms(2.1), 2000);
        model.apply(state(StateValue::Transcribing, Some(3000)), 3.1);
        assert_eq!(
            model.mode,
            Mode::Transcribing {
                duration_ms: 3000,
                preview: None
            }
        );
        model.apply(
            Input::State(new_state_event(StateValue::Typing, None, "").with_text("Ship it.")),
            4.0,
        );
        model.apply(state(StateValue::Idle, None), 4.6);
        assert!(model.present(), "a paste holds past the daemon's idle");
        model.tick(5.1);
        assert!(model.present());
        model.tick(5.21);
        assert_eq!(model.mode, Mode::Leaving);
        model.retracted();
        assert_eq!(model.mode, Mode::Hidden);
    }

    #[test]
    fn a_daemon_without_text_shows_none() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        model.apply(state(StateValue::Typing, None), 1.0);
        assert!(matches!(
            model.mode,
            Mode::Pasted {
                transcript: None,
                ..
            }
        ));

        let mut blank = Model::default();
        blank.apply(
            Input::State(new_state_event(StateValue::Typing, None, "").with_text("  ")),
            0.0,
        );
        assert!(matches!(
            blank.mode,
            Mode::Pasted {
                transcript: None,
                ..
            }
        ));
    }

    #[test]
    fn a_gated_recording_leaves_quietly_and_comes_back_if_transcribed_after_all() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        model.apply(
            Input::Meter {
                rms: 0.002,
                peak: 0.006,
            },
            0.1,
        );
        model.apply(state(StateValue::Transcribing, Some(250)), 0.25);
        assert!(matches!(model.mode, Mode::Discarding { .. }));
        assert!(!model.present());
        model.apply(state(StateValue::Idle, None), 0.4);
        assert_eq!(model.mode, Mode::Leaving);

        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        model.apply(state(StateValue::Transcribing, Some(200)), 0.2);
        model.tick(0.5);
        assert!(matches!(model.mode, Mode::Discarding { .. }));
        model.tick(0.66);
        assert_eq!(
            model.mode,
            Mode::Transcribing {
                duration_ms: 200,
                preview: None
            }
        );
    }

    #[test]
    fn a_spoken_recording_is_not_mistaken_for_a_gated_one() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        speak(&mut model, 0.0, 0.5);
        model.apply(state(StateValue::Transcribing, Some(500)), 0.5);
        assert_eq!(
            model.mode,
            Mode::Transcribing {
                duration_ms: 500,
                preview: None
            }
        );
    }

    fn preview(seq: u64, text: &str, tentative: &str) -> Input {
        Input::Preview(PreviewEvent {
            seq,
            text: text.into(),
            tentative: tentative.into(),
            truncated: false,
        })
    }

    fn shown(model: &Model) -> Option<(u64, &str, &str)> {
        model
            .preview()
            .map(|text| (text.seq, text.stable.as_str(), text.tentative.as_str()))
    }

    #[test]
    fn a_preview_follows_the_recording_into_transcribing_and_ends_with_it() {
        let mut model = Model::default();
        model.apply(preview(1, "early", ""), 0.0);
        assert_eq!(shown(&model), None, "no recording to show it");
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        speak(&mut model, 0.0, 2.0);
        model.apply(preview(1, "", "Okay so"), 1.0);
        model.apply(preview(2, "Okay so", "the plan"), 1.5);
        assert_eq!(shown(&model), Some((2, "Okay so", "the plan")));
        model.apply(preview(1, "stale", ""), 1.6);
        model.apply(preview(2, "repeat", ""), 1.6);
        model.apply(preview(3, " ", ""), 1.7);
        assert_eq!(
            shown(&model),
            Some((2, "Okay so", "the plan")),
            "older, repeated or empty"
        );
        model.apply(state(StateValue::Recording, Some(1800)), 1.8);
        assert_eq!(
            shown(&model),
            Some((2, "Okay so", "the plan")),
            "a snapshot keeps it"
        );

        model.apply(state(StateValue::Transcribing, Some(2000)), 2.0);
        assert_eq!(shown(&model), Some((2, "Okay so", "the plan")));
        model.apply(preview(3, "Okay so the plan.", ""), 2.1);
        assert_eq!(shown(&model), Some((3, "Okay so the plan.", "")));
        model.apply(
            Input::State(new_state_event(StateValue::Typing, None, "").with_text("Okay.")),
            2.4,
        );
        assert_eq!(shown(&model), None);

        model.apply(state(StateValue::Recording, Some(0)), 5.0);
        assert_eq!(shown(&model), None, "a new recording starts blank");
        model.apply(preview(1, "", "again"), 5.5);
        assert_eq!(shown(&model), Some((1, "", "again")));
        model.apply(
            Input::State(new_state_event(StateValue::Error, None, "")),
            6.0,
        );
        assert_eq!(shown(&model), None);

        model.apply(state(StateValue::Recording, Some(0)), 7.0);
        model.apply(preview(1, "", "gone"), 7.5);
        model.apply(Input::Disconnected, 8.0);
        assert_eq!(shown(&model), None);
    }

    #[test]
    fn a_preview_survives_a_recording_that_only_looked_gated() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        model.apply(preview(1, "", "hm"), 0.1);
        model.apply(state(StateValue::Transcribing, Some(250)), 0.25);
        assert!(matches!(model.mode, Mode::Discarding { .. }));
        assert_eq!(shown(&model), None, "not shown while away");
        model.tick(0.8);
        assert_eq!(shown(&model), Some((1, "", "hm")));
    }

    #[test]
    fn an_error_holds_after_idle_then_leaves() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        speak(&mut model, 0.0, 1.0);
        model.apply(state(StateValue::Transcribing, Some(1000)), 1.0);
        model.apply(
            Input::State(new_state_event(
                StateValue::Error,
                None,
                "provider timed out",
            )),
            2.0,
        );
        model.apply(state(StateValue::Idle, None), 2.5);
        model.tick(4.3);
        assert!(
            matches!(&model.mode, Mode::Failed { message, .. } if message == "Provider timed out")
        );
        assert_eq!(model.deadline(), Some(2.0 + FAILED_HOLD));
        model.tick(2.0 + FAILED_HOLD);
        assert_eq!(model.mode, Mode::Leaving);

        let mut stuck = Model::default();
        stuck.apply(state(StateValue::Error, None), 0.0);
        assert!(
            matches!(&stuck.mode, Mode::Failed { message, .. } if message == "Dictation failed")
        );
        stuck.tick(8.0);
        assert_eq!(stuck.mode, Mode::Leaving);
    }

    #[test]
    fn a_lost_socket_sends_the_island_away() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(0)), 0.0);
        model.apply(Input::Disconnected, 1.0);
        assert_eq!(model.mode, Mode::Leaving);
        model.retracted();
        model.apply(state(StateValue::Idle, None), 2.0);
        assert_eq!(model.mode, Mode::Hidden);
    }

    #[test]
    fn a_recording_looks_the_same_whatever_provider_it_names() {
        let recording = |provider: &str| {
            let mut model = Model::default();
            let started = new_state_event(StateValue::Recording, Some(Duration::ZERO), "");
            model.apply(Input::State(started.with_provider(provider)), 0.0);
            model.mode
        };
        assert_eq!(recording("openai"), recording(""));
    }

    #[test]
    fn the_toolbar_outlasts_dictations_and_the_daemon() {
        let mut model = Model::default();
        model.apply(Input::Toolbar(Toolbar::Bar), 0.0);
        assert_eq!(model.mode, Mode::Hidden, "nothing to show for it");
        model.apply(state(StateValue::Recording, Some(0)), 1.0);
        model.apply(Input::Disconnected, 2.0);
        assert_eq!(model.toolbar, Toolbar::Bar);
        model.apply(Input::Toolbar(Toolbar::Gone), 3.0);
        assert_eq!(model.toolbar, Toolbar::Gone);
    }

    #[test]
    fn a_snapshot_mid_recording_keeps_its_elapsed_time() {
        let mut model = Model::default();
        model.apply(state(StateValue::Recording, Some(4200)), 10.0);
        assert_eq!(model.elapsed_ms(11.0), 5200);
        model.apply(state(StateValue::Recording, Some(5200)), 11.0);
        assert_eq!(model.elapsed_ms(11.0), 5200);
    }

    #[test]
    fn levels_interpolate_between_samples_and_hold_the_newest() {
        let mut levels = Levels::default();
        assert_eq!(levels.at(1.0), 0.0);
        levels.samples.extend([(0.0, 0.0), (1.0, 1.0)]);
        assert!((levels.at(0.25) - 0.25).abs() < 1e-6);
        assert_eq!(levels.at(2.0), 1.0);
        assert_eq!(levels.at(-1.0), 0.0);
    }
}
