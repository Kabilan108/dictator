//! What is on screen for a recording: ink, click ripples, pressed keys and the
//! border around the recorded area, and the toolbar.
//!
//! Two Rune overlays show one [`Stage`]. The first covers the recorded output,
//! and everything it draws inside the recorded area ends up in the movie,
//! because the recorder captures the screen. It is click-through except over
//! the recorded area while drawing, and has the keyboard only then. The second
//! holds the toolbar, which niri can leave out of recordings by its namespace.
//! It is above the first, so its buttons work while drawing, and never takes
//! the keyboard.
//!
//! The overlay knows nothing of the service, evdev or niri. [`install`] adds
//! it to a Rune app; [`CaptureOverlay::send`] tells it things from any thread
//! and an [`Output`] channel carries what the user does back. Positions going
//! in are niri's global logical coordinates, times are `CLOCK_MONOTONIC`
//! nanoseconds, and strokes come out as [`Stroke`]s in capture time.
//!
//! The app needs `rune_theme_opencode`'s fonts, as `dictator-osd` has them.

mod board;
mod card;
mod clicks;
mod drawing;
mod geometry;
mod ink;
mod keys;
mod marks;
mod opening;
mod raised;
pub mod scenes;
mod spring;
mod stage;
mod strip;
mod toolbar;

use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rune::{
    Align, Availability, DisplayEvent, DisplayTarget, KeyPolicy, OverlayHandle, OverlayInput,
    OverlayLevel, OverlayOptions, OverlayPlacement, OverlaySpec, ScreenEdge, Tx,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::capture::clock::CaptureClock;
use crate::capture::drawing_keys::DrawingKeys;
use crate::capture::model::{Button, Rect, Stroke, Target};
use crate::capture::protocol::{Command, KeyDisplay, State};

pub use keys::KeyLabel;
use opening::{Gone, Opened};
use stage::{Ledger, Shared, Stage, Step, Surface};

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
    /// How long finished ink stays before it fades.
    pub ink_hold_ms: u64,
    pub drawing_keys: DrawingKeys,
    /// The draw key as it is called on a keyboard, such as "Left Alt".
    pub draw_key: String,
}

/// What the overlay is told.
#[derive(Clone, Debug)]
pub enum Input {
    /// The service's state. The toolbar is on screen while it says so, also for
    /// a recording that had no overlay.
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
    /// drawing and on the toolbar.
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
    Stroke { id: u64, stroke: Stroke },
    /// Undo or clear took these strokes back.
    Removed(Vec<u64>),
    /// `active`: the overlay has the pointer and the keyboard, so clicks and
    /// keys until this is false again are not the app's. It is sent before
    /// drawing takes either, and after the last stroke. `pen`: the pen is on,
    /// as `State::drawing` reports it.
    Drawing { active: bool, pen: bool },
    /// The pointer moves on the toolbar, so what it does until this is false
    /// again is not the app's. The keyboard still is.
    PointerTaken(bool),
    /// A button on the toolbar, or a card that went by itself. It is for the
    /// recording with this [`State::run`], whatever goes on by the time it is
    /// read.
    Command { run: u64, command: Command },
}

/// The overlay from outside. Clones are the same overlay; any thread may use
/// them.
#[derive(Clone)]
pub struct CaptureOverlay {
    /// The ink's surface. Everything that happens goes through its queue.
    handle: OverlayHandle<Shared>,
    toolbar: OverlayHandle<Shared>,
    /// The latest recording's strokes.
    ledger: Arc<Mutex<Ledger>>,
    installed: Instant,
}

/// The stage's surfaces and listener.
struct Link {
    ink: OverlayHandle<Shared>,
    toolbar: OverlayHandle<Shared>,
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
    /// brings up the toolbar, and `opened` hears nothing of it. If
    /// the app ends first it is called with an error, on whatever thread that
    /// happens.
    pub fn show(&self, setup: Setup, opened: impl FnOnce(Result<(), String>) + Send + 'static) {
        let opened = Opened::new(opened);
        // From now on, not from when the UI gets to it: until then a finish
        // must not find the last recording's strokes.
        let ledger = Ledger::default();
        *self.ledger.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&ledger);
        let overlay = self.clone();
        self.handle.update(move |shared, tx| {
            shared.act(|stage, now_ns| {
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
                            give_up(stage, show, why, now_ns);
                        }
                    }
                    Err(why) => {
                        give_up(stage, show, why, now_ns);
                    }
                }
            });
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
        self.handle.update(move |shared, tx| {
            shared.act(|stage, now_ns| {
                stage.clear(now_ns);
                carry_out(stage);
            });
            let toolbar = overlay.toolbar.clone();
            overlay
                .handle
                .after_hidden(move |_, _| toolbar.after_hidden(move |_, _| drop(gone)));
            tx.request_poll();
        });
    }

    fn await_first_frame(&self, show: u64, tries: u8) {
        let overlay = self.clone();
        self.handle.after_presented(move |shared, outcome, _| {
            shared.act(|stage, _| {
                if outcome.is_presented() {
                    stage.presented(show);
                    carry_out(stage);
                } else if stage.waits_for(show) {
                    // Rune records why a surface failed after it says this.
                    let again = overlay.clone();
                    overlay.handle.update_if(move |shared, _| {
                        let waits = shared.act(|stage, now_ns| {
                            !again.failed(stage, show, now_ns) && stage.waits_for(show)
                        });
                        if waits && tries > 0 {
                            again.await_first_frame(show, tries - 1);
                        }
                        false
                    });
                }
            });
        });
        // A surface that cannot be made at all has no frame to drop.
        let overlay = self.clone();
        self.handle.after_committed(move |_, outcome, _| {
            if outcome.is_not_committed() {
                let handle = overlay.handle.clone();
                handle.update_if(move |shared, _| {
                    shared.act(|stage, now_ns| overlay.failed(stage, show, now_ns))
                });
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
            overlay.handle.update_if(move |shared, _| {
                let why = format!("{output} showed nothing of the overlay. Is it asleep?");
                shared.act(|stage, now_ns| give_up(stage, show, why, now_ns))
            });
        })?;
        Ok(())
    }

    /// Gives up on `show` if the surface failed. Says whether it did.
    fn failed(&self, stage: &mut Stage, show: u64, now_ns: u64) -> bool {
        if self.handle.availability() != Availability::Unavailable {
            return false;
        }
        let why = self.handle.failure();
        let why = why.unwrap_or_else(|| "the compositor closed it".to_owned());
        let why = format!("The capture overlay could not be shown: {why}");
        give_up(stage, show, why, now_ns)
    }

    pub fn send(&self, input: Input) {
        self.handle.update_if(move |shared, tx| {
            let changed = shared.act(|stage, now_ns| {
                let changed = stage.input(input, now_ns);
                carry_out(stage);
                changed
            });
            if changed {
                tx.request_poll();
            }
            changed
        });
    }

    /// Ends drawing and returns every stroke that was not taken back, oldest
    /// first. The toolbar stays and shows the states that follow. Waits up to a
    /// second and a half for a stroke whose end is still on its way; if the UI
    /// does not get to it, the strokes that were done by then. `None` when the
    /// overlay is gone.
    pub fn finish(&self) -> Option<Vec<Stroke>> {
        let ledger = Arc::clone(&self.ledger.lock().unwrap_or_else(PoisonError::into_inner));
        let (reply, strokes) = mpsc::channel();
        self.handle.update(move |shared, tx| {
            shared.act(|stage, now_ns| {
                stage.finish_settled(reply, now_ns);
                carry_out(stage);
            });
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
    /// How many frames the ink's surface and the toolbar's have shown, for the
    /// harness to see that they rest.
    fn presents(&self) -> [u64; 2] {
        [&self.handle, &self.toolbar].map(|surface| surface.surface_stats().totals.presents)
    }
}

fn give_up(stage: &mut Stage, show: u64, why: String, now_ns: u64) -> bool {
    let waited = stage.unopened(show, why, now_ns);
    carry_out(stage);
    waited
}

/// Does what the stage asked of its surfaces and tells what the user did, in
/// the order it came to. After every update, so nothing a recording asked for
/// is left to be done to the next.
fn carry_out(stage: &mut Stage) {
    let behind = stage.toolbar_is_behind();
    let Some(link) = &stage.link else {
        return;
    };
    if behind {
        link.toolbar.update(|_, tx| tx.request_poll());
    }
    if std::mem::take(&mut stage.stir_ink) {
        link.ink.update(|_, tx| tx.request_poll());
    }
    for request in stage.surface.drain(..) {
        match request {
            Surface::TakeKeys => link.ink.request_keys(),
            Surface::ReleaseKeys => link.ink.release_keys(),
            Surface::Show => link.ink.show(),
            Surface::Hide => link.ink.hide(),
            Surface::ShowToolbar => {
                let display = toolbar_display(&mut stage.shown_on);
                link.toolbar.set_display(display);
                link.toolbar.show();
                follow_toolbar(&link.toolbar, stage.raised.asks());
            }
            Surface::HideToolbar => link.toolbar.hide(),
        }
    }
    for event in stage.out.drain(..) {
        // Nobody listens any more once the service is shutting down.
        let _ = link.output.send(event);
    }
}

/// Where the toolbar goes: the output with this name, or another when that one
/// is gone, whose name then takes its place. The compositor chooses when nobody
/// said where.
fn toolbar_display(name: &mut String) -> DisplayTarget {
    if name.is_empty() {
        return DisplayTarget::default();
    }
    display_named(name).unwrap_or_else(|_| {
        let other = rune::displays()
            .into_iter()
            .find_map(|display| Some((display.name?, display.id?)));
        other.map_or_else(DisplayTarget::default, |(other, id)| {
            *name = other;
            DisplayTarget::Id(id)
        })
    })
}

/// Hears whether the toolbar came up, as asked for the `ask`th time.
fn follow_toolbar(toolbar: &OverlayHandle<Shared>, ask: u64) {
    toolbar.after_presented(move |shared, outcome, tx| {
        if outcome.is_presented() {
            shared.act(|stage, now_ns| stage.toolbar_seen(ask, now_ns));
            tx.request_poll();
        }
    });
    let handle = toolbar.clone();
    toolbar.after_committed(move |_, outcome, _| {
        if outcome.is_not_committed() {
            // Rune records why a surface failed after it says this.
            let toolbar = handle.clone();
            handle.update_if(move |shared, tx| {
                let gone = shared.act(|stage, _| !is_connected(&stage.shown_on));
                if gone || toolbar.availability() == Availability::Unavailable {
                    lose_toolbar(shared, Some(ask), tx);
                }
                false
            });
        }
    });
}

/// `ask` is `None` for the surface as it is now.
fn lose_toolbar(shared: &Shared, ask: Option<u64>, tx: &mut Tx) {
    let given_up = shared.act(|stage, now_ns| {
        let given_up = stage.toolbar_lost(ask.unwrap_or(stage.raised.asks()), now_ns);
        carry_out(stage);
        given_up
    });
    if given_up {
        tracing::warn!("the capture toolbar cannot be shown; stop with `dictator-capture stop`");
    }
    tx.request_poll();
}

/// A name nobody gave could be any output's, so only its absence is certain.
fn is_connected(name: &str) -> bool {
    !name.is_empty() && display_named(name).is_ok()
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
    let shared = Shared::new(stage);
    // Hiding leaves nothing warm for the first show. The picker's hidden
    // surfaces do that for all, and keep the GPU device they share.
    let handle = app.overlay(
        OverlaySpec::new("dictator-capture", (1280.0, 720.0), stage::ink_view)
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
            .on_focus(|shared, focused, tx| {
                shared.act(|stage, now_ns| stage.focus(focused, now_ns));
                tx.request_poll();
            })
            .release_gpu_when_hidden()
            .poll(|shared, _, tx| poll(shared, Stage::step, tx)),
        shared.clone(),
    );
    let toolbar = app.overlay(
        OverlaySpec::new(toolbar::NAMESPACE, toolbar::SURFACE, stage::toolbar_view)
            .edge(ScreenEdge::Bottom)
            .align(Align::Center)
            .options(OverlayOptions {
                level: OverlayLevel::AboveStatus,
                input: OverlayInput::Regions,
                prewarm: true,
                ..OverlayOptions::default()
            })
            .on_availability(|shared, availability, tx| {
                if availability == Availability::Unavailable {
                    lose_toolbar(shared, None, tx);
                }
            })
            // An unplugged output takes the surface with it, and nothing else
            // says so.
            .on_displays(|shared, event, _, tx| {
                let removed = matches!(event, DisplayEvent::Removed(_));
                shared.act(|stage, now_ns| {
                    let gone = removed && !is_connected(&stage.shown_on);
                    stage.displays_changed(gone, now_ns);
                });
                tx.request_poll();
            })
            .release_gpu_when_hidden()
            .poll(|shared, _, tx| poll(shared, Stage::step_toolbar, tx)),
        shared,
    );
    let link = Link {
        ink: handle.clone(),
        toolbar: toolbar.clone(),
        output,
    };
    handle.update(move |shared, _| shared.act(|stage, _| stage.link = Some(link)));
    CaptureOverlay {
        handle,
        toolbar,
        ledger,
        installed: Instant::now(),
    }
}

/// How long a show may take that starts `up` after [`install`].
fn open_wait(up: Duration) -> Duration {
    OPEN_WAIT.max(START_UP.saturating_sub(up))
}

/// Steps one of the two surfaces.
fn poll(shared: &Shared, step: fn(&mut Stage, u64) -> Step, tx: &mut Tx) -> bool {
    tx.instant();
    let step = shared.act(|stage, now_ns| {
        let step = step(stage, now_ns);
        carry_out(stage);
        step
    });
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
