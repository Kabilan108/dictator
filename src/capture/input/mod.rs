//! Pointer, buttons, keys and niri windows, on the monotonic clock.
//!
//! `Collector` runs all of it for one recording. `Desktop` answers questions
//! about outputs and windows at any time.

mod collector;
mod cursor;
mod devices;
mod display;
mod keymap;
mod keys;
mod live;
mod log;
mod niri;
mod pointer;
mod pointers;
mod settings;
mod socket;
mod space;

#[cfg(test)]
pub(crate) use collector::tests::simulated;
pub use collector::{Collected, Collector, Options, Switches};
pub(super) use cursor::display_path;
pub use display::{KeyItem, KeyItemKind};
pub use keys::DrawKey;
pub use live::{Cutoff, Live, LiveFeed, PointerPosition, Readable, Waker};
pub use niri::{Desktop, DesktopWindow, Output};
pub(super) use socket::{Deadline, connect};
