//! How long one dictation waits for the tagger before it pastes as heard.
//!
//! A warm run over one window takes tens of milliseconds, but a CPU shared
//! with the rest of the desktop can take ten times that. So a dictation
//! waits [`WARM`] for its first window and [`PER_WINDOW`] for each further
//! one, never more than [`WARM_CAP`]: a wedged model still gives the
//! dictation back within a second. A model that is still loading (the daemon
//! warms it when a recording starts) is given [`LOADING`] for its load,
//! warm-up run and answer.

use std::time::Duration;

/// The wait for a warm model's first window, with room for a busy CPU.
pub(super) const WARM: Duration = Duration::from_millis(350);
/// The added wait for each further window of a long line.
pub(super) const PER_WINDOW: Duration = Duration::from_millis(250);
/// The most a warm model is waited for, however long the dictation.
pub(super) const WARM_CAP: Duration = Duration::from_millis(1_000);
/// The wait for a model still loading: Tract parses, folds and optimizes
/// the graph, then runs the warm-up line, before the dictation's own run.
/// That takes about 0.3 s on a desktop CPU; the rest is room for a slow
/// disk or a busy machine.
pub(super) const LOADING: Duration = Duration::from_millis(3_000);
/// Conservative words per 256-token window, including overlap. Unusually
/// long words still fail open at the overall deadline.
const WORDS_PER_WINDOW: usize = 140;

/// One dictation's wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Budget {
    /// A loaded model, given time for this many words' windows.
    Warm(Duration),
    /// A model still loading: the load and warm-up run, then the answer.
    Loading,
}

impl Budget {
    /// The wait for `text`, whose lines are read one at a time in windows.
    pub(super) fn for_text(text: &str, loaded: bool) -> Self {
        if !loaded {
            return Self::Loading;
        }
        let windows: u32 = text
            .split('\n')
            .map(|line| line.split_whitespace().count().div_ceil(WORDS_PER_WINDOW))
            .map(|windows| u32::try_from(windows).unwrap_or(u32::MAX))
            .fold(0, u32::saturating_add);
        let extra = PER_WINDOW.saturating_mul(windows.saturating_sub(1));
        Self::Warm(WARM.saturating_add(extra).min(WARM_CAP))
    }

    pub(super) fn duration(self) -> Duration {
        match self {
            Self::Warm(wait) => wait,
            Self::Loading => LOADING,
        }
    }

    /// Why the words stayed as heard when no answer came in time.
    pub(super) fn late(self) -> String {
        match self {
            Self::Warm(wait) => format!("the cleanup took longer than {} ms", wait.as_millis()),
            Self::Loading => format!(
                "the cleanup model was still loading after {} ms",
                LOADING.as_millis()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(count: usize) -> String {
        vec!["word"; count].join(" ")
    }

    #[test]
    fn a_short_dictation_waits_the_warm_budget_and_a_loading_model_longer() {
        assert_eq!(Budget::for_text("um so we ship", true), Budget::Warm(WARM));
        assert_eq!(Budget::for_text("", true), Budget::Warm(WARM));
        assert_eq!(Budget::for_text("um so we ship", false), Budget::Loading);
        assert_eq!(Budget::Loading.duration(), LOADING);
        assert_eq!(
            Budget::Warm(WARM).late(),
            "the cleanup took longer than 350 ms"
        );
        assert_eq!(
            Budget::Loading.late(),
            format!(
                "the cleanup model was still loading after {} ms",
                LOADING.as_millis()
            )
        );
    }

    #[test]
    fn each_further_window_adds_headroom_and_a_wedged_model_still_bails_within_a_second() {
        assert_eq!(
            Budget::for_text(&words(WORDS_PER_WINDOW), true),
            Budget::Warm(WARM)
        );
        assert_eq!(
            Budget::for_text(&words(WORDS_PER_WINDOW + 1), true),
            Budget::Warm(WARM + PER_WINDOW)
        );
        // Lines are read on their own: two short lines are two windows.
        assert_eq!(
            Budget::for_text("first line\n\nsecond line", true),
            Budget::Warm(WARM + PER_WINDOW)
        );
        assert_eq!(
            Budget::for_text(&words(2 * WORDS_PER_WINDOW), true).duration(),
            Duration::from_millis(600)
        );
        // However long the dictation, a warm model is never waited on past
        // the cap.
        assert_eq!(
            Budget::for_text(&words(100_000), true),
            Budget::Warm(WARM_CAP)
        );
    }
}
