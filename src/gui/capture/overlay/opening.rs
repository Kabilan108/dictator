//! Whether a recording's overlay made it onto the screen, and that it has left
//! it, each told once.

type Tell = Box<dyn FnOnce(Result<(), String>) + Send>;

/// Who waits to hear whether the overlay opened. Dropped without an answer, as
/// when the app ends, it says so itself.
pub(super) struct Opened(Option<Tell>);

impl Opened {
    pub(super) fn new(tell: impl FnOnce(Result<(), String>) + Send + 'static) -> Self {
        Self(Some(Box::new(tell)))
    }

    fn answer(mut self, answer: Result<(), String>) {
        if let Some(tell) = self.0.take() {
            tell(answer);
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        if let Some(tell) = self.0.take() {
            tell(Err("The capture overlay is closing".to_owned()));
        }
    }
}

/// Numbers each show, so news of an earlier one is not taken for this one's.
#[derive(Default)]
pub(super) struct Opening {
    shows: u64,
    waiting: Option<Opened>,
}

impl Opening {
    pub(super) fn begin(&mut self, opened: Opened) -> u64 {
        self.end(Err(
            "Another recording took the overlay before it opened".to_owned()
        ));
        self.shows += 1;
        self.waiting = Some(opened);
        self.shows
    }

    pub(super) fn pending(&self) -> bool {
        self.waiting.is_some()
    }

    pub(super) fn waits_for(&self, show: u64) -> bool {
        self.waiting.is_some() && self.shows == show
    }

    pub(super) fn end(&mut self, answer: Result<(), String>) {
        if let Some(opened) = self.waiting.take() {
            opened.answer(answer);
        }
    }
}

/// Tells that the overlay is gone when it is dropped: by the callback that runs
/// once the compositor has taken the surface away, or with that callback when
/// it will never run.
pub(super) struct Gone(Option<Box<dyn FnOnce() + Send>>);

impl Gone {
    pub(super) fn new(tell: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(tell)))
    }
}

impl Drop for Gone {
    fn drop(&mut self) {
        if let Some(tell) = self.0.take() {
            tell();
        }
    }
}
