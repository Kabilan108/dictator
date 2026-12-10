//! What the decoder decides for each word, and the span labels the model's
//! `runtime.json` must list in this order.

/// What happens to a word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Keep,
    DeleteFiller,
    DeleteOpener,
    DeleteRestart,
    DeleteCorrection,
}

impl Action {
    pub(super) fn is_delete(self) -> bool {
        self != Self::Keep
    }
}

/// The span head's labels in BIO form, as `runtime.json` lists them.
pub(super) const SPAN_NAMES: [&str; 11] = [
    "O", "B_NUMBER", "I_NUMBER", "B_EMAIL", "I_EMAIL", "B_URL", "I_URL", "B_CODE", "I_CODE",
    "B_UNIT", "I_UNIT",
];
