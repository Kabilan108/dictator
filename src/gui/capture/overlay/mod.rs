//! What is drawn over a recording: ink, click ripples, pressed keys, the
//! border around the recorded area and the capsule.
//!
//! One Rune overlay covers the recorded output. It is click-through except
//! over the capsule and, while drawing, over the recorded area; it has the
//! keyboard only while drawing. Everything inside the recorded area ends up in
//! the movie, because the recorder captures the screen.
//!
//! The overlay knows nothing of the service, evdev or niri. [`install`] adds
//! it to a Rune app; [`CaptureOverlay::send`] tells it things from any thread
//! and an [`Output`] channel carries what the user does back. Positions going
//! in are niri's global logical coordinates, times are `CLOCK_MONOTONIC`
//! nanoseconds, and strokes come out as [`Stroke`]s in capture time.
//!
//! The app needs `rune_theme_opencode`'s fonts, as `dictator-osd` has them.

mod board;
mod capsule;
mod clicks;
mod drawing;
mod geometry;
mod ink;
mod keys;
mod marks;
mod opening;
pub mod scenes;
mod spring;
mod stage;

use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rune::{
    Availability, DisplayTarget, KeyPolicy, OverlayHandle, OverlayInput, OverlayLevel,
    OverlayOptions, OverlayPlacement, OverlaySpec, Tx,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::drawing_keys::DrawingKeys;
use crate::capture::model::{Button, Rect, Stroke, Target};
use crate::capture::protocol::{KeyDisplay, State};

pub use keys::KeyLabel;
use opening::{Gone, Opened};
use stage::{Ledger, Stage, Surface};

/// How long a show may take before it counts as failed. An output that is
/// asleep shows nothing and says nothing.
const OPEN_WAIT: Duration = Duration::from_millis(3_500);
/// How long after [`install`] a show may take longer than [`OPEN_WAIT`]. After
/// a driver update nothing is in the driver's shader cache, and compiling it
/// all again on a busy machine takes seconds.
const START_UP: Duration = Duration::from_secs(15);
/// How often Rune may drop a first frame, as when the surface is made anew
/// for another output, before only the wait counts.
const OPEN_TRIES: u8 = 8;
/// How long [`CaptureOverlay::finish`] waits for the UI thread and the input
/// that has already arrived there. The service gives up on the answer after
/// two seconds, which it starts to count before this begins.
const FINISH_WAIT: Duration = Duration::from_millis(1_500);

/// One recording, as the overlay needs to know it.
#[derive(Clone, Debug)]
pub struct Setup {
    pub target: Target,
    /// The whole output `target` is on, in niri's global logical coordinates.
    pub output: Rect,
    pub clock: CaptureClock,
    pub keys: KeyDisplay,
    /// Whether the pen and the draw key do anything.
    pub can_draw: bool,
    pub drawing_keys: DrawingKeys,
}

/// What the overlay is told.
#[derive(Clone, Debug)]
pub enum Input {
    /// The service's state, for the capsule. An ending closes the overlay a
    /// moment after it was shown, and later states change nothing.
    State(Box<State>),
    /// Send these before the `State` that follows from them, with the times
    /// the recorder's clock got.
    Pause {
        at_ns: u64,
    },
    Resume {
        at_ns: u64,
    },
    /// The `draw` command: the pen on, off, or the other way.
    Draw(Option<bool>),
    DrawKey {
        pressed: bool,
        at_ns: u64,
    },
    /// The draw key turned out to be part of a shortcut for the app below, so
    /// its release is not a tap.
    DrawKeyCancelled {
        at_ns: u64,
    },
    /// The pointer moved; only a held button's ring follows it.
    Pointer((f64, f64)),
    /// A real click. The overlay leaves out the ones it takes itself, while
    /// drawing and on the capsule.
    Button {
        button: Button,
        pressed: bool,
        at: (f64, f64),
    },
    /// A new label or a newer version of one.
    Key(KeyLabel),
    /// Closes without an ending.
    Hide,
}

/// What the user did on the overlay.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// A finished stroke. Ids are unique within a recording.
    Stroke {
        id: u64,
        stroke: Stroke,
    },
    /// Undo or clear took these strokes back.
    Removed(Vec<u64>),
    /// `active`: the overlay has the pointer and the keyboard, so clicks and
    /// keys until this is false again are not the app's. It is sent before the
    /// overlay takes either, and after the last stroke. `pen`: the pen is on,
    /// as `State::drawing` reports it.
    Drawing {
        active: bool,
        pen: bool,
    },
    Pause,
    Resume,
    Stop,
}

/// The overlay from outside. Clones are the same overlay; any thread may use
/// them.
#[derive(Clone)]
pub struct CaptureOverlay {
    handle: OverlayHandle<Stage>,
    /// The latest recording's strokes.
    ledger: Arc<Mutex<Ledger>>,
    installed: Instant,
}

/// The stage's surface and listener.
struct Link {
    handle: OverlayHandle<Stage>,
    output: UnboundedSender<Output>,
}

impl CaptureOverlay {
    /// Shows the overlay for a new recording, in place of any earlier one.
    ///
    /// `opened` is called once, on the UI thread, and must not block: `Ok`
    /// when the first frame is on the screen, or a sentence saying why it will
    /// not be, within about four seconds. Any end of the recording before that
    /// frame is such an error. After one, nothing of the recording is shown but
    /// how it ends: [`Input::State`] with `Processing`, `Done` or `Error` still
    /// brings up the capsule's message, and `opened` hears nothing of it. If
    /// the app ends first it is called with an error, on whatever thread that
    /// happens.
    pub fn show(&self, setup: Setup, opened: impl FnOnce(Result<(), String>) + Send + 'static) {
        let opened = Opened::new(opened);
        // From now on, not from when the UI gets to it: until then a finish
        // must not find the last recording's strokes.
        let ledger = Ledger::default();
        *self.ledger.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&ledger);
        let overlay = self.clone();
        self.handle.update(move |stage, tx| {
            let show = stage.open(&setup, opened, ledger);
            let output = setup.target.output;
            match display_named(&output) {
                Ok(display) => {
                    overlay.handle.set_display(display);
                    stage.surface.push(Surface::Show);
                    carry_out(stage);
                    overlay.await_first_frame(show, OPEN_TRIES);
                    if let Err(error) = overlay.limit(show, output) {
                        let why = format!("The capture overlay could not be timed: {error}");
                        give_up(stage, show, why);
                    }
                }
                Err(why) => {
                    give_up(stage, show, why);
                    // There is no output to show its ending on either.
                    stage.forget();
                }
            }
            tx.request_poll();
        });
    }

    /// Takes whatever is shown off the screen at once, with no fade, so none of
    /// it is in the next movie's first frame. `gone` is called once, as soon as
    /// the compositor has taken the surface away, or right away when nothing is
    /// shown. It must not block. A recording still under way ends as with
    /// [`Self::finish`]. Wait for `gone` before the next [`Self::show`].
    pub fn clear(&self, gone: impl FnOnce() + Send + 'static) {
        let gone = Gone::new(gone);
        let overlay = self.clone();
        self.handle.update(move |stage, tx| {
            stage.clear(monotonic_ns());
            carry_out(stage);
            overlay.handle.after_hidden(move |_, _| drop(gone));
            tx.request_poll();
        });
    }

    fn await_first_frame(&self, show: u64, tries: u8) {
        let overlay = self.clone();
        self.handle.after_presented(move |stage, outcome, _| {
            if outcome.is_presented() {
                stage.presented(show);
            } else if stage.waits_for(show) {
                // Rune records why a surface failed after it says this.
                let again = overlay.clone();
                overlay.handle.update_if(move |stage, _| {
                    if !again.failed(stage, show) && stage.waits_for(show) && tries > 0 {
                        again.await_first_frame(show, tries - 1);
                    }
                    false
                });
            }
        });
        // A surface that cannot be made at all has no frame to drop.
        let overlay = self.clone();
        self.handle.after_committed(move |_, outcome, _| {
            if outcome.is_not_committed() {
                let handle = overlay.handle.clone();
                handle.update_if(move |stage, _| overlay.failed(stage, show));
            }
        });
    }

    /// Ends the wait for `show` after [`open_wait`]. A thread, because an
    /// overlay that gets no frames may not be polled either.
    fn limit(&self, show: u64, output: String) -> std::io::Result<()> {
        let overlay = self.clone();
        let wait = open_wait(self.installed.elapsed());
        let timer = std::thread::Builder::new().name("capture-overlay-open".into());
        timer.spawn(move || {
            std::thread::sleep(wait);
            overlay.handle.update_if(move |stage, _| {
                let why = format!("{output} showed nothing of the overlay. Is it asleep?");
                give_up(stage, show, why)
            });
        })?;
        Ok(())
    }

    /// Gives up on `show` if the surface failed. Says whether it did.
    fn failed(&self, stage: &mut Stage, show: u64) -> bool {
        if self.handle.availability() != Availability::Unavailable {
            return false;
        }
        let why = self.handle.failure();
        let why = why.unwrap_or_else(|| "the compositor closed it".to_owned());
        give_up(
            stage,
            show,
            format!("The capture overlay could not be shown: {why}"),
        )
    }

    pub fn send(&self, input: Input) {
        self.handle.update_if(move |stage, tx| {
            let changed = stage.input(input, monotonic_ns());
            carry_out(stage);
            if changed {
                tx.request_poll();
            }
            changed
        });
    }

    /// Ends drawing and returns every stroke that was not taken back, oldest
    /// first. The capsule stays and shows the states that follow. Waits up to a
    /// second and a half for a stroke whose end is still on its way; if the UI
    /// does not get to it, the strokes that were done by then. `None` when the
    /// overlay is gone.
    pub fn finish(&self) -> Option<Vec<Stroke>> {
        let ledger = Arc::clone(&self.ledger.lock().unwrap_or_else(PoisonError::into_inner));
        let (reply, strokes) = mpsc::channel();
        self.handle.update(move |stage, tx| {
            stage.finish_settled(reply, monotonic_ns());
            carry_out(stage);
            tx.request_poll();
        });
        match strokes.recv_timeout(FINISH_WAIT) {
            Ok(strokes) => Some(strokes),
            // Not to be hurried with a second update: it would run right after
            // the first, ahead of the input both wait for.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let ledger = ledger.lock().unwrap_or_else(PoisonError::into_inner);
                Some(ledger.iter().map(|(_, stroke)| stroke.clone()).collect())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        }
    }
}

impl CaptureOverlay {
    /// How many frames the overlay has shown, for the harness to see that it
    /// rests.
    fn presents(&self) -> u64 {
        self.handle.surface_stats().totals.presents
    }
}

fn give_up(stage: &mut Stage, show: u64, why: String) -> bool {
    let waited = stage.unopened(show, why, monotonic_ns());
    carry_out(stage);
    waited
}

/// Does what the stage asked of its surface and tells what the user did, in
/// the order it came to. After every update, so nothing a recording asked for
/// is left to be done to the next.
fn carry_out(stage: &mut Stage) {
    let Some(link) = &stage.link else {
        return;
    };
    for request in stage.surface.drain(..) {
        match request {
            Surface::TakeKeys => link.handle.request_keys(),
            Surface::ReleaseKeys => link.handle.release_keys(),
            Surface::Show => link.handle.show(),
            Surface::Hide => link.handle.hide(),
        }
    }
    for event in stage.out.drain(..) {
        // Nobody listens any more once the service is shutting down.
        let _ = link.output.send(event);
    }
}

/// The display with this connector name. Anywhere else the overlay would frame
/// the wrong screen and not be in the movie.
fn display_named(name: &str) -> Result<DisplayTarget, String> {
    rune::displays()
        .into_iter()
        .find(|display| display.name.as_deref() == Some(name))
        .and_then(|display| display.id)
        .map(DisplayTarget::Id)
        .ok_or_else(|| format!("The output {name} is not connected"))
}

/// Adds the overlay to `app`, hidden and holding no GPU surface until
/// [`CaptureOverlay::show`]. `dark` overrides the system's appearance.
pub fn install<S: 'static>(
    app: &mut rune::App<S>,
    dark: Option<bool>,
    output: UnboundedSender<Output>,
) -> CaptureOverlay {
    let stage = Stage::new(dark);
    let ledger = Arc::new(Mutex::new(Arc::clone(&stage.ledger)));
    let handle = app.overlay(
        OverlaySpec::new("dictator-capture", (1280.0, 720.0), stage::view)
            .options(OverlayOptions {
                placement: Some(OverlayPlacement::FullScreen),
                level: OverlayLevel::AboveStatus,
                input: OverlayInput::Regions,
                // The held draw key draws without a click, and only an
                // exclusive surface gets the keyboard without one.
                keys: KeyPolicy::Exclusive,
                prewarm: true,
                ..OverlayOptions::default()
            })
            .on_key(stage::on_key)
            .on_focus(|stage, focused, tx| {
                stage.focus(focused, monotonic_ns());
                tx.request_poll();
            })
            // This leaves nothing warm for the first show. The picker's hidden
            // surfaces do that for both, and keep the GPU device they share.
            .release_gpu_when_hidden()
            .poll(poll),
        stage,
    );
    let link = Link {
        handle: handle.clone(),
        output,
    };
    handle.update(move |stage, _| stage.link = Some(link));
    CaptureOverlay {
        handle,
        ledger,
        installed: Instant::now(),
    }
}

/// How long a show may take that starts `up` after [`install`].
fn open_wait(up: Duration) -> Duration {
    OPEN_WAIT.max(START_UP.saturating_sub(up))
}

fn poll(stage: &mut Stage, _clock: f64, tx: &mut Tx) -> bool {
    tx.instant();
    let step = stage.step(monotonic_ns());
    carry_out(stage);
    if let Some(after) = step.wake {
        tx.wake_after(after);
    }
    step.changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_show_during_start_up_may_take_longer() {
        let second = Duration::from_secs(1);
        assert_eq!(open_wait(Duration::ZERO), 15 * second);
        assert_eq!(open_wait(5 * second), 10 * second);
        assert_eq!(open_wait(12 * second), OPEN_WAIT);
        assert_eq!(open_wait(3_600 * second), OPEN_WAIT);
    }
}
