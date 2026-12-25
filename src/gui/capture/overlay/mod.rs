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
pub mod scenes;
mod spring;
mod stage;

use std::sync::mpsc;
use std::time::Duration;

use rune::{
    DisplayTarget, KeyPolicy, OverlayHandle, OverlayInput, OverlayLevel, OverlayOptions,
    OverlayPlacement, OverlaySpec, Tx,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::model::{Button, Rect, Stroke, Target};
use crate::capture::protocol::{KeyDisplay, State};

pub use keys::KeyLabel;
use stage::{Stage, Surface};

/// How long [`CaptureOverlay::finish`] waits for the UI thread, first for the
/// input that already arrived to come through and then for what there is.
const SETTLE_WAIT: Duration = Duration::from_millis(400);
const FINISH_WAIT: Duration = Duration::from_millis(1_600);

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
}

/// The stage's surface and listener.
struct Link {
    handle: OverlayHandle<Stage>,
    output: UnboundedSender<Output>,
}

impl CaptureOverlay {
    /// Shows the overlay for a new recording, in place of any earlier one.
    pub fn show(&self, setup: Setup) {
        self.handle.update(move |stage, tx| {
            stage.open(&setup);
            if let Some(link) = &stage.link {
                link.handle.set_display(display_named(&setup.target.output));
                link.handle.show();
            }
            tx.request_poll();
        });
    }

    pub fn send(&self, input: Input) {
        self.handle.update_if(move |stage, tx| {
            let changed = stage.input(input, monotonic_ns());
            if changed {
                tx.request_poll();
            }
            changed
        });
    }

    /// Ends drawing and returns every stroke that was not taken back, oldest
    /// first. The capsule stays and shows the states that follow. `None` when
    /// the UI thread is gone or stuck.
    pub fn finish(&self) -> Option<Vec<Stroke>> {
        let (reply, strokes) = mpsc::channel();
        let late = reply.clone();
        self.handle.update(move |stage, tx| {
            stage.finish_settled(reply, monotonic_ns());
            tx.request_poll();
        });
        if let Ok(strokes) = strokes.recv_timeout(SETTLE_WAIT) {
            return Some(strokes);
        }
        // A covered or sleeping overlay may draw no frame to settle in.
        self.handle.update(move |stage, tx| {
            // The caller may have stopped waiting.
            let _ = late.send(stage.finish(monotonic_ns()));
            tx.request_poll();
        });
        strokes.recv_timeout(FINISH_WAIT).ok()
    }
}

impl CaptureOverlay {
    /// How many frames the overlay has shown, for the harness to see that it
    /// rests.
    fn presents(&self) -> u64 {
        self.handle.surface_stats().totals.presents
    }
}

/// The display with this connector name, or the primary one.
fn display_named(name: &str) -> DisplayTarget {
    let displays = rune::displays();
    let found = displays
        .iter()
        .find(|display| display.name.as_deref() == Some(name))
        .and_then(|display| display.id.clone());
    match found {
        Some(id) => DisplayTarget::Id(id),
        None => {
            let known: Vec<_> = displays.iter().map(|display| &display.name).collect();
            tracing::warn!(output = name, ?known, "the recorded output is not known");
            DisplayTarget::Primary
        }
    }
}

/// Adds the overlay to `app`, hidden and holding no GPU surface until
/// [`CaptureOverlay::show`]. `dark` overrides the system's appearance.
pub fn install<S: 'static>(
    app: &mut rune::App<S>,
    dark: Option<bool>,
    output: UnboundedSender<Output>,
) -> CaptureOverlay {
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
            .release_gpu_when_hidden()
            .poll(poll),
        Stage::new(dark),
    );
    let link = Link {
        handle: handle.clone(),
        output,
    };
    handle.update(move |stage, _| stage.link = Some(link));
    CaptureOverlay { handle }
}

fn poll(stage: &mut Stage, _clock: f64, tx: &mut Tx) -> bool {
    let Some(link) = &stage.link else {
        return false;
    };
    let (handle, output) = (link.handle.clone(), link.output.clone());
    tx.instant();
    let step = stage.step(monotonic_ns());
    for request in stage.surface.drain(..) {
        match request {
            Surface::TakeKeys => handle.request_keys(),
            Surface::ReleaseKeys => handle.release_keys(),
            Surface::Hide => handle.hide(),
        }
    }
    for event in stage.out.drain(..) {
        // Nobody listens any more once the service is shutting down.
        let _ = output.send(event);
    }
    if let Some(after) = step.wake {
        tx.wake_after(after);
    }
    step.changed
}
