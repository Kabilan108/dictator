//! What the overlay hears while a recording runs.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::capture::model::Button;

use super::display::KeyItem;

/// Past this many unread messages the oldest go, so an overlay that stops
/// reading cannot grow the process.
const CAPACITY: usize = 1024;
/// What happened this close to the start, a pause, a resume or the stop
/// belongs to neither side: clocks and threads are not that exact. So input
/// also waits this long before it is published.
pub(super) const MARGIN_NS: u64 = 2_000_000;

/// Stops a recording's input at once, from any thread and without waiting.
///
/// `close` takes effect where input is kept, where it is published and where
/// the overlay reads it. It is the fast half of a pause: `Collector::pause_at`
/// has to follow with the same time or a later one, and until it has,
/// `Collector::resume` does nothing.
#[derive(Clone, Debug)]
pub struct Cutoff(Arc<Times>);

#[derive(Debug)]
struct Times {
    /// Nothing from here on passes.
    cut_ns: AtomicU64,
    /// The latest `close`.
    closed_ns: AtomicU64,
}

impl Default for Cutoff {
    fn default() -> Self {
        Self(Arc::new(Times {
            cut_ns: AtomicU64::new(u64::MAX),
            closed_ns: AtomicU64::new(0),
        }))
    }
}

impl Cutoff {
    /// Lets nothing pass that happened at `at_ns` (`CLOCK_MONOTONIC`) or
    /// later, even if that is a little in the past.
    pub fn close(&self, at_ns: u64) {
        self.0.closed_ns.fetch_max(at_ns, SeqCst);
        self.0.cut_ns.fetch_min(at_ns, SeqCst);
    }

    pub(super) fn passes(&self, at_ns: u64) -> bool {
        at_ns.saturating_add(MARGIN_NS) <= self.cut_ns()
    }

    pub(in crate::capture) fn cut_ns(&self) -> u64 {
        self.0.cut_ns.load(SeqCst)
    }

    /// Opens again, unless there was a `close` later than `handled_ns`.
    pub(in crate::capture) fn open(&self, handled_ns: u64) -> bool {
        let handled = || self.0.closed_ns.load(SeqCst) <= handled_ns;
        if !handled() {
            return false;
        }
        self.0.cut_ns.store(u64::MAX, SeqCst);
        // One that came in between was just overwritten.
        let still = handled();
        if !still {
            self.0
                .cut_ns
                .fetch_min(self.0.closed_ns.load(SeqCst), SeqCst);
        }
        still
    }
}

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
    /// With when each happened, or 0 for what only ends something.
    queue: VecDeque<(u64, Live)>,
    news: bool,
    waker: Option<Waker>,
}

/// The overlay's end of the live events. Clones share one queue.
#[derive(Clone, Default)]
pub struct LiveFeed {
    shared: Arc<Mutex<Shared>>,
    cutoff: Cutoff,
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

    /// Takes what is new. What a cutoff has overtaken since is left out.
    pub fn drain(&self) -> Vec<Live> {
        let queue = std::mem::take(&mut self.lock().queue);
        queue
            .into_iter()
            .filter(|(at_ns, _)| self.cutoff.passes(*at_ns))
            .map(|(_, live)| live)
            .collect()
    }

    pub(super) fn cutoff(&self) -> &Cutoff {
        &self.cutoff
    }

    /// Takes back what the cutoff has overtaken, before it opens again.
    pub(super) fn withdraw(&self) {
        let passes = |(at_ns, _): &(u64, Live)| self.cutoff.passes(*at_ns);
        self.lock().queue.retain(passes);
    }

    /// Unread positions collapse into the newest, and so do unread versions of
    /// one key item, without moving past a button or draw key message. `wake`
    /// has to follow once the caller holds no lock.
    pub(super) fn push(&self, at_ns: u64, live: Live) {
        let mut shared = self.lock();
        let replaces = match (shared.queue.back(), &live) {
            (Some((_, Live::Pointer(_))), Live::Pointer(_)) => true,
            (Some((_, Live::Keys(old))), Live::Keys(new)) => old.id == new.id,
            _ => false,
        };
        if replaces {
            shared.queue.pop_back();
        } else if shared.queue.len() >= CAPACITY {
            shared.queue.pop_front();
        }
        shared.queue.push_back((at_ns, live));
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
        feed.push(0, Live::Pointer(Some(at(1.0))));
        feed.push(0, Live::Pointer(Some(at(2.0))));
        let press = Live::Button {
            button: Button::Left,
            pressed: true,
            at: at(2.0),
        };
        feed.push(0, press.clone());
        feed.push(0, Live::Pointer(Some(at(3.0))));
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

    #[test]
    fn a_close_is_undone_only_once_it_was_handled() {
        let cutoff = Cutoff::default();
        assert!(cutoff.passes(u64::MAX - 1));
        cutoff.close(10 * MARGIN_NS);
        assert!(cutoff.passes(9 * MARGIN_NS) && !cutoff.passes(9 * MARGIN_NS + 1));
        cutoff.close(20 * MARGIN_NS);
        assert_eq!(cutoff.cut_ns(), 10 * MARGIN_NS);
        assert!(!cutoff.open(10 * MARGIN_NS));
        assert!(!cutoff.passes(10 * MARGIN_NS));
        assert!(cutoff.open(20 * MARGIN_NS));
        assert!(cutoff.passes(30 * MARGIN_NS));
    }

    #[test]
    fn what_was_not_read_before_a_cutoff_is_not_read_after_it() {
        let feed = LiveFeed::default();
        let fill = || {
            feed.push(1_000 * MARGIN_NS, Live::DrawKeyCancelled { at_ns: 1 });
            feed.push(1_009 * MARGIN_NS + 1, Live::DrawKeyCancelled { at_ns: 2 });
            feed.push(0, Live::DrawKeyCancelled { at_ns: 3 });
        };
        let left = [1, 3].map(|at_ns| Live::DrawKeyCancelled { at_ns });
        fill();
        feed.cutoff().close(1_010 * MARGIN_NS);
        assert_eq!(feed.drain(), left);
        fill();
        feed.withdraw();
        assert!(feed.cutoff().open(1_010 * MARGIN_NS));
        assert_eq!(feed.drain(), left);
    }
}
