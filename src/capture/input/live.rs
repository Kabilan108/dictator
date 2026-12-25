//! What the overlay hears while a recording runs.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::capture::model::Button;

use super::display::KeyItem;

/// Past this many unread messages the oldest go, so an overlay that stops
/// reading cannot grow the process.
const CAPACITY: usize = 1024;

/// Where the pointer is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointerPosition {
    pub at_ns: u64,
    /// niri's global logical coordinates.
    pub global: (f64, f64),
    /// Fractions of the target; outside `0.0..=1.0` when the pointer is on the
    /// output but off the target.
    pub fraction: (f32, f32),
}

impl PointerPosition {
    pub fn on_target(&self) -> bool {
        let inside = |v: f32| (0.0..=1.0).contains(&v);
        inside(self.fraction.0) && inside(self.fraction.1)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Live {
    /// `None` when the pointer left the recorded output or was hidden.
    Pointer(Option<PointerPosition>),
    Button {
        button: Button,
        pressed: bool,
        at: PointerPosition,
    },
    DrawKey {
        pressed: bool,
        at_ns: u64,
    },
    /// Another key went down before the draw key counted as held, so it is
    /// part of a shortcut and its release is not a tap. At most once a press,
    /// in every `KeyDisplay` mode, and never saying which key.
    DrawKeyCancelled {
        at_ns: u64,
    },
    /// A new item, or a newer version of the one with the same id.
    Keys(KeyItem),
}

pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Shared {
    queue: VecDeque<Live>,
    news: bool,
    waker: Option<Waker>,
}

/// The overlay's end of the live events. Clones share one queue.
#[derive(Clone, Default)]
pub struct LiveFeed {
    shared: Arc<Mutex<Shared>>,
}

impl LiveFeed {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Called from an input thread after new messages, with no lock held. It
    /// should be quick: input waits for it.
    pub fn set_waker(&self, waker: Waker) {
        self.lock().waker = Some(waker);
    }

    pub fn drain(&self) -> Vec<Live> {
        self.lock().queue.drain(..).collect()
    }

    /// Unread positions collapse into the newest, and so do unread versions of
    /// one key item, without moving past a button or draw key message. `wake`
    /// has to follow once the caller holds no lock.
    pub(super) fn push(&self, live: Live) {
        let mut shared = self.lock();
        let replaces = match (shared.queue.back(), &live) {
            (Some(Live::Pointer(_)), Live::Pointer(_)) => true,
            (Some(Live::Keys(old)), Live::Keys(new)) => old.id == new.id,
            _ => false,
        };
        if replaces {
            shared.queue.pop_back();
        } else if shared.queue.len() >= CAPACITY {
            shared.queue.pop_front();
        }
        shared.queue.push_back(live);
        shared.news = true;
    }

    pub(super) fn wake(&self) {
        let waker = {
            let mut shared = self.lock();
            let news = std::mem::take(&mut shared.news);
            shared.waker.clone().filter(|_| news)
        };
        if let Some(waker) = waker {
            waker();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64) -> PointerPosition {
        PointerPosition {
            global: (x, 0.0),
            ..PointerPosition::default()
        }
    }

    #[test]
    fn unread_moves_collapse_but_never_across_a_press() {
        let feed = LiveFeed::default();
        feed.push(Live::Pointer(Some(at(1.0))));
        feed.push(Live::Pointer(Some(at(2.0))));
        let press = Live::Button {
            button: Button::Left,
            pressed: true,
            at: at(2.0),
        };
        feed.push(press.clone());
        feed.push(Live::Pointer(Some(at(3.0))));
        assert_eq!(
            feed.drain(),
            [
                Live::Pointer(Some(at(2.0))),
                press,
                Live::Pointer(Some(at(3.0)))
            ]
        );
        assert!(feed.drain().is_empty());
    }
}
