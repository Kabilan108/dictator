//! What the overlay hears while a recording runs.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::capture::clock::monotonic_ns;
use crate::capture::model::Button;
use crate::capture::protocol::KeyDisplay;

use super::display::KeyItem;

/// Past this many unread messages the oldest go, so an overlay that stops
/// reading cannot grow the process.
const CAPACITY: usize = 1024;
/// What happened this close to the start, a pause, a resume or the stop
/// belongs to neither side: clocks and threads are not that exact. So input
/// also waits this long before it is published.
pub(super) const MARGIN_NS: u64 = 2_000_000;

/// Stops a recording's input at once, from any thread and without waiting for
/// anything that takes time.
///
/// `close` takes effect where input is kept, where it is published and where
/// the overlay reads it. It is the fast half of a pause: `Collector::pause_at`
/// has to follow with the same time or a later one, and until it has,
/// `Collector::resume` does nothing.
#[derive(Clone, Debug, Default)]
pub struct Cutoff(Arc<Mutex<Times>>);

/// Only ever locked to read or set these.
#[derive(Debug)]
struct Times {
    /// Nothing from here on passes.
    cut_ns: u64,
    /// The latest `close` that no pause has dealt with, however early it is.
    open_ended_ns: Option<u64>,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            cut_ns: u64::MAX,
            open_ended_ns: None,
        }
    }
}

impl Cutoff {
    fn lock(&self) -> MutexGuard<'_, Times> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets nothing pass that happened at `at_ns` (`CLOCK_MONOTONIC`) or
    /// later, even if that is a little in the past.
    pub fn close(&self, at_ns: u64) {
        let mut times = self.lock();
        times.cut_ns = times.cut_ns.min(at_ns);
        times.open_ended_ns = times.open_ended_ns.max(Some(at_ns));
    }

    pub(super) fn passes(&self, at_ns: u64) -> bool {
        at_ns.saturating_add(MARGIN_NS) <= self.cut_ns()
    }

    pub(in crate::capture) fn cut_ns(&self) -> u64 {
        self.lock().cut_ns
    }

    /// Closes as of `at_ns` for a pause, which deals with every `close` up to
    /// then. Returns from when on nothing passes.
    pub(in crate::capture) fn pause(&self, at_ns: u64) -> u64 {
        let mut times = self.lock();
        times.cut_ns = times.cut_ns.min(at_ns);
        times.open_ended_ns = times.open_ended_ns.filter(|closed| *closed > at_ns);
        times.cut_ns
    }

    /// Opens again, unless a `close` still waits for its pause.
    pub(in crate::capture) fn open(&self) -> bool {
        let mut times = self.lock();
        if times.open_ended_ns.is_none() {
            times.cut_ns = u64::MAX;
        }
        times.open_ended_ns.is_none()
    }
}

/// Whether shortcuts could be shown now: there is a keyboard whose keys count,
/// and it is known what they mean. That can change at any time.
#[derive(Clone, Debug, Default)]
pub struct Readable(Arc<AtomicBool>);

impl Readable {
    pub fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub(in crate::capture) fn set(&self, readable: bool) {
        self.0.store(readable, Ordering::SeqCst);
    }
}

/// Which keys are shown, and the way to stop them at once from any thread.
///
/// A key counts only under what is shown from its press until it is decided. So
/// a change shuts this first, and with that everything undecided is void. A key
/// is published only under the lock that shuts it, which leaves no moment in
/// which one could still slip through.
#[derive(Clone, Default)]
pub struct KeyGate(Arc<Mutex<KeyState>>);

#[derive(Default)]
struct KeyState {
    display: KeyDisplay,
    /// How many changes were asked for and are not dealt with.
    shut: u32,
    /// Raised by every change. What was pressed in an earlier one is void.
    epoch: u64,
    /// A key from before this is void as well, however late it is read.
    since_ns: Option<u64>,
}

impl KeyState {
    fn reopen(&mut self, at_ns: u64) {
        self.shut -= 1;
        self.since_ns = self.since_ns.max(Some(at_ns));
    }
}

impl KeyGate {
    pub(super) fn new(display: KeyDisplay) -> Self {
        let gate = Self::default();
        gate.lock().display = display;
        gate
    }

    fn lock(&self) -> MutexGuard<'_, KeyState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows no key until the answer is dropped. Returns when that began: every
    /// key published by then was pressed before it.
    pub fn shut(&self) -> (Shut, u64) {
        let at_ns = self.close();
        (Shut(self.clone()), at_ns)
    }

    pub(super) fn close(&self) -> u64 {
        let mut state = self.lock();
        state.shut += 1;
        state.epoch += 1;
        monotonic_ns()
    }

    #[cfg(test)]
    pub(super) fn reopen(&self, at_ns: u64) {
        self.lock().reopen(at_ns);
    }

    pub(super) fn change(&self, display: KeyDisplay, at_ns: u64) {
        let mut state = self.lock();
        state.display = display;
        state.epoch += 1;
        state.since_ns = state.since_ns.max(Some(at_ns));
    }

    /// What the device reader may let out.
    pub(super) fn display(&self) -> KeyDisplay {
        let state = self.lock();
        if state.shut > 0 {
            KeyDisplay::Off
        } else {
            state.display
        }
    }

    pub(super) fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    pub(super) fn admits(&self, at_ns: u64) -> bool {
        let state = self.lock();
        let since = |since_ns| at_ns >= since_ns + MARGIN_NS;
        state.shut == 0 && state.since_ns.is_none_or(since)
    }

    /// Runs `publish` for a key that was decided in `epoch`, unless anything
    /// has changed since.
    pub(super) fn pass(&self, epoch: u64, publish: impl FnOnce()) {
        let state = self.lock();
        if state.shut == 0 && state.epoch == epoch {
            publish();
        }
    }
}

/// Keeps a [`KeyGate`] shut until it is dropped.
pub struct Shut(KeyGate);

impl Drop for Shut {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        // Only now: waiting for the lock is time in which it was still shut.
        state.reopen(monotonic_ns());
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
    /// With when each happened, or 0 for what only ends something and says
    /// nothing of a key.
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
        // Under the lock, which a pause takes as well: the cutoff cannot open
        // again between taking these and looking at them.
        let mut shared = self.lock();
        let queue = shared.queue.drain(..);
        queue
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
        assert_eq!(cutoff.pause(10 * MARGIN_NS), 10 * MARGIN_NS);
        assert!(!cutoff.open());
        assert!(!cutoff.passes(10 * MARGIN_NS));
        cutoff.pause(20 * MARGIN_NS);
        assert!(cutoff.open());
        assert!(cutoff.passes(30 * MARGIN_NS));
        // Earlier than a pause long dealt with, and still a new one.
        cutoff.close(5 * MARGIN_NS);
        assert!(!cutoff.open() && !cutoff.passes(5 * MARGIN_NS));
        cutoff.pause(5 * MARGIN_NS);
        assert!(cutoff.open());
    }

    #[test]
    fn a_key_from_before_the_gate_really_opens_is_void_however_long_that_takes() {
        let gate = KeyGate::default();
        let (shut, _) = gate.shut();
        let busy = gate.lock();
        let opening = std::thread::spawn(move || drop(shut));
        std::thread::sleep(std::time::Duration::from_nanos(MARGIN_NS * 4));
        let pressed_ns = monotonic_ns();
        drop(busy);
        opening.join().unwrap();
        assert!(!gate.admits(pressed_ns));
    }

    /// Keys are published as fast as can be while another thread shuts the gate.
    #[test]
    fn nothing_is_published_once_the_gate_is_shut_whoever_drains() {
        const ROUNDS: u64 = 2_000;
        let (gate, feed) = (KeyGate::default(), LiveFeed::default());
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !over.load(Ordering::SeqCst) {
                    let epoch = gate.epoch();
                    gate.pass(epoch, || {
                        feed.push(0, Live::DrawKeyCancelled { at_ns: epoch });
                    });
                }
            });
            for _ in 0..ROUNDS {
                let (shut, _) = gate.shut();
                feed.drain();
                std::thread::yield_now();
                let late = feed.drain().len();
                drop(shut);
                if late > 0 {
                    over.store(true, Ordering::SeqCst);
                    panic!("{late} published while shut");
                }
            }
            over.store(true, Ordering::SeqCst);
        });
    }

    /// Another thread closes, pauses and opens again while this one drains.
    #[test]
    fn a_drain_under_way_hands_out_nothing_from_before_a_pause_that_ended() {
        use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
        const ROUNDS: u64 = 400;
        let feed = LiveFeed::default();
        let closed = AtomicU64::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    let at_ns = round * 10 * MARGIN_NS;
                    for _ in 0..CAPACITY {
                        feed.push(at_ns, Live::DrawKeyCancelled { at_ns: round });
                    }
                    feed.cutoff().close(at_ns);
                    closed.store(round, SeqCst);
                    std::thread::yield_now();
                    feed.cutoff().pause(at_ns);
                    feed.withdraw();
                    assert!(feed.cutoff().open());
                }
            });
            while closed.load(SeqCst) < ROUNDS {
                let gone = closed.load(SeqCst);
                for live in feed.drain() {
                    let Live::DrawKeyCancelled { at_ns: round } = live else {
                        unreachable!()
                    };
                    assert!(round > gone, "{round} was over, and {gone} was closed");
                }
            }
        });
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
        feed.cutoff().pause(1_010 * MARGIN_NS);
        assert!(feed.cutoff().open());
        assert_eq!(feed.drain(), left);
    }
}
