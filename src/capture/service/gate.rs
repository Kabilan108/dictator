//! What must not wait for anyone: noting when a request arrived, and cutting
//! the input off at that moment.
//!
//! Every way in goes through a [`Door`]. A request that ends or pauses a
//! recording shuts the [`Gate`] from the thread it arrived on, which is one
//! atomic step, and keeps it shut until the engine has dealt with it. However
//! late that is, nothing typed after the request is shown or kept, and the
//! time it carries is where the recording ends.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::engine::{Answer, Msg};
use super::lane::Lane;
use super::machine::Run;
use super::ports::{Collecting, Recording};
use crate::capture::clock::monotonic_ns;
use crate::capture::input::Cutoff;
use crate::capture::protocol::Command;

/// Set while the engine wants input. The other bits count the requests that
/// arrived and are not dealt with.
///
/// The collector's own cutoff makes sure that a pause follows every close. It
/// cannot know that the engine, with that request still in its queue, is about
/// to ask for a resume from before it, or that the request is then refused.
const WANTED: u64 = 1 << 63;

/// Whether input may be read now.
#[derive(Default)]
pub(super) struct Gate {
    state: AtomicU64,
    /// When the latest request arrived that closed it.
    closed_ns: AtomicU64,
    /// Of the collector now running. Held only to copy or replace it.
    cutoff: Mutex<Option<Cutoff>>,
}

impl Gate {
    pub fn is_open(&self) -> bool {
        self.state.load(Ordering::SeqCst) == WANTED
    }

    fn cutoff(&self) -> MutexGuard<'_, Option<Cutoff>> {
        self.cutoff.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self, at_ns: u64) {
        self.state.fetch_add(1, Ordering::SeqCst);
        self.closed_ns.fetch_max(at_ns, Ordering::SeqCst);
        if let Some(cutoff) = &*self.cutoff() {
            cutoff.close(at_ns);
        }
    }
}

/// The collector of the recording under way, on its lane.
#[derive(Default)]
pub(super) struct Ears {
    collector: Option<Box<dyn Collecting>>,
    reading: bool,
    /// The latest close that a pause has followed.
    handled_ns: u64,
}

impl Ears {
    /// Takes in a new collector, which is paused.
    pub fn put_on(&mut self, collector: Box<dyn Collecting>, gate: &Gate) {
        *gate.cutoff() = Some(collector.cutoff());
        self.collector = Some(collector);
        self.reading = false;
        self.handled_ns = 0;
        self.follow(gate);
    }

    pub fn take_off(&mut self, gate: &Gate) -> Option<Box<dyn Collecting>> {
        *gate.cutoff() = None;
        self.collector.take()
    }

    pub fn collector(&self) -> Option<&dyn Collecting> {
        self.collector.as_deref()
    }

    /// Does what the gate says by the time this runs, not what it said when
    /// this was asked for, so calls that wait in the lane do no harm.
    fn follow(&mut self, gate: &Gate) {
        let Some(collector) = &self.collector else {
            return;
        };
        let closed_ns = gate.closed_ns.load(Ordering::SeqCst);
        if closed_ns > self.handled_ns {
            collector.pause_at(closed_ns);
            self.handled_ns = closed_ns;
            self.reading = false;
        }
        match (gate.is_open(), self.reading) {
            // When it stays shut a request has just arrived, and has put
            // another call like this one in the lane.
            (true, false) => self.reading = collector.resume(),
            (false, true) => {
                collector.pause_at(monotonic_ns());
                self.reading = false;
            }
            _ => {}
        }
    }
}

/// The gate, and the lane that makes the collector follow it.
#[derive(Clone)]
pub(super) struct Input {
    pub gate: Arc<Gate>,
    pub ears: Lane<Ears>,
    pub limit: Duration,
}

impl Input {
    fn follow(&self) {
        let gate = Arc::clone(&self.gate);
        self.ears
            .call("Pausing the input", self.limit, move |ears| {
                ears.follow(&gate);
            });
    }

    fn hold(&self, at_ns: u64) -> Hold {
        self.gate.close(at_ns);
        self.follow();
        Hold(self.clone())
    }

    pub fn set_wanted(&self, wanted: bool) {
        let before = if wanted {
            self.gate.state.fetch_or(WANTED, Ordering::SeqCst)
        } else {
            self.gate.state.fetch_and(!WANTED, Ordering::SeqCst)
        };
        if (before & WANTED != 0) != wanted {
            self.follow();
        }
    }
}

/// The recorder of one recording, on its lane, until it is stopped.
pub(super) type Tape = Option<Box<dyn Recording>>;

/// A recorder, and the recording it is for.
type Loaded = Option<(Run, Lane<Tape>)>;

/// The recorder now running, for requests that cannot wait for the engine. A
/// pause does not take back pictures that are already in the movie.
#[derive(Clone, Default)]
pub(super) struct Reel(Arc<Mutex<Loaded>>);

impl Reel {
    fn current(&self) -> MutexGuard<'_, Loaded> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn load(&self, run: Run, lane: Lane<Tape>) {
        *self.current() = Some((run, lane));
    }

    pub fn unload(&self) {
        *self.current() = None;
    }

    /// The engine asks for the same pause again when it gets to the request,
    /// which changes nothing, or resumes first when that was asked before.
    fn pause(&self, asked_by: Option<Run>, at_ns: u64, limit: Duration) {
        let lane = match &*self.current() {
            Some((run, lane)) if asked_by.is_none_or(|by| by == *run) => lane.clone(),
            _ => return,
        };
        pause_tape(&lane, at_ns, limit);
    }
}

pub(super) fn pause_tape(lane: &Lane<Tape>, at_ns: u64, limit: Duration) {
    lane.call("Pausing the recorder", limit, move |tape| {
        if let Some(recording) = tape {
            recording.pause(at_ns);
        }
    });
}

/// Keeps the gate shut until it is dropped.
pub(super) struct Hold(Input);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.gate.state.fetch_sub(1, Ordering::SeqCst);
        self.0.follow();
    }
}

/// When a request arrived, and the hold it has on the input since.
pub(super) struct Arrival {
    pub at_ns: u64,
    pub hold: Option<Hold>,
}

/// What a request puts an end to the moment it arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shuts {
    Nothing,
    /// The input and the recording, if it is the one the request is for.
    Recording(Option<Run>),
}

impl Shuts {
    fn when(away: bool) -> Self {
        if away {
            Self::Recording(None)
        } else {
            Self::Nothing
        }
    }
}

/// The way in to the engine from every other thread.
#[derive(Clone)]
pub(super) struct Door {
    engine: Sender<Msg>,
    input: Input,
    reel: Reel,
    /// Held to stamp a request and queue it in one step, and never while
    /// waiting, so the queue is in the order of the stamps.
    order: Arc<Mutex<()>>,
}

impl Door {
    pub fn new(engine: Sender<Msg>, input: Input, reel: Reel) -> Self {
        Self {
            engine,
            input,
            reel,
            order: Arc::default(),
        }
    }

    /// Everything a request does the moment it arrives happens here, with one
    /// time and in one order: the input is cut off, the recorder pauses and the
    /// engine is told. The engine then goes through the requests in that same
    /// order and asks the recorder for every pause and resume with those
    /// times. A pause that was already made changes nothing, and only the
    /// engine resumes, so all clocks end up the same.
    fn enter(&self, shuts: Shuts, msg: impl FnOnce(Arrival) -> Msg) {
        let _order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let at_ns = monotonic_ns();
        let hold = match shuts {
            Shuts::Nothing => None,
            Shuts::Recording(asked_by) => {
                let hold = self.input.hold(at_ns);
                self.reel.pause(asked_by, at_ns, self.input.limit);
                Some(hold)
            }
        };
        let _ = self.engine.send(msg(Arrival { at_ns, hold }));
    }

    /// `run` is the recording an overlay belongs to; the socket's commands are
    /// for whatever is going on.
    pub fn command(&self, run: Option<Run>, command: Command, answer: Answer) {
        let shuts = match command {
            // A toggle of a paused recording finds it paused, and the engine
            // resumes it.
            Command::Stop { .. } | Command::Pause | Command::TogglePause | Command::Cancel => {
                Shuts::Recording(run)
            }
            _ => Shuts::Nothing,
        };
        self.enter(shuts, |arrival| Msg::Command(run, command, arrival, answer));
    }

    pub fn locked(&self, locked: bool) {
        self.enter(Shuts::when(locked), |arrival| Msg::Locked(locked, arrival));
    }

    pub fn asleep(&self, asleep: bool) {
        self.enter(Shuts::when(asleep), |arrival| Msg::Asleep(asleep, arrival));
    }

    pub fn lock_requested(&self) {
        self.enter(Shuts::Recording(None), Msg::LockRequested);
    }

    pub fn died(&self, run: Run, reason: String) {
        self.enter(Shuts::Nothing, |arrival| {
            Msg::Died(run, arrival.at_ns, reason)
        });
    }

    /// For what has no time of its own.
    pub fn send(&self, msg: Msg) {
        let _ = self.engine.send(msg);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;
    use std::time::Instant;

    use super::super::fakes::Fakes;
    use super::super::lane::Calls;
    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn input() -> Input {
        Input {
            gate: Arc::default(),
            ears: Lane::new("test-ears", Ears::default(), &Calls::default()),
            limit: LIMIT,
        }
    }

    /// Everything asked of the collector so far, once its lane is idle.
    fn calls(input: &Input, fakes: &Fakes) -> Vec<String> {
        let (tx, rx) = channel();
        input
            .ears
            .call("Catching up", LIMIT, move |_| tx.send(()).unwrap());
        rx.recv_timeout(LIMIT).unwrap();
        std::mem::take(&mut fakes.script().calls)
    }

    #[test]
    fn a_waiting_request_keeps_the_gate_shut_against_the_engine() {
        let fakes = Fakes::default();
        let input = input();
        let put_on = || {
            let (gate, collector) = (Arc::clone(&input.gate), Box::new(fakes.clone()));
            input.ears.call("Starting", LIMIT, move |ears| {
                ears.put_on(collector, &gate);
            });
        };
        input.set_wanted(true);
        put_on();
        assert_eq!(calls(&input, &fakes), ["input resume"]);

        let (stop, lock) = (input.hold(monotonic_ns()), input.hold(monotonic_ns()));
        let paused = calls(&input, &fakes);
        assert!(!paused.is_empty());
        assert!(
            paused.iter().all(|call| call == "input pause"),
            "{paused:?}"
        );
        input.set_wanted(false);
        // The engine is still busy with a resume from before the stop.
        input.set_wanted(true);
        drop(lock);
        assert_eq!(calls(&input, &fakes), [""; 0]);
        input.set_wanted(false);
        drop(stop);
        assert_eq!(calls(&input, &fakes), [""; 0]);
        input.set_wanted(true);
        assert_eq!(calls(&input, &fakes), ["input resume"]);

        // A request that arrives before the collector does holds it, too.
        let stop = input.hold(monotonic_ns());
        put_on();
        assert!(!calls(&input, &fakes).contains(&"input resume".to_string()));
        drop(stop);
        assert_eq!(calls(&input, &fakes), ["input resume"]);
    }

    #[test]
    fn a_busy_collector_cannot_delay_the_cutoff_or_the_request() {
        let fakes = Fakes::default();
        let input = input();
        input.set_wanted(true);
        let (gate, collector) = (Arc::clone(&input.gate), Box::new(fakes.clone()));
        input.ears.call("Starting", LIMIT, move |ears| {
            ears.put_on(collector, &gate);
        });
        assert_eq!(calls(&input, &fakes), ["input resume"]);
        input.ears.call("Snapshotting", LIMIT, |_| {
            std::thread::sleep(Duration::from_secs(2));
        });
        let (tx, rx) = channel();
        let gate = Arc::clone(&input.gate);
        let door = Door::new(tx, input, Reel::default());
        // The cutoff only shows its times.
        let times = || format!("{:?}", fakes.script().cutoff);
        let open = times();
        let asked = Instant::now();
        door.locked(true);
        assert!(!gate.is_open());
        assert_ne!(times(), open, "the collector was not cut off");
        let Ok(Msg::Locked(true, arrival)) = rx.try_recv() else {
            panic!("the lock was not queued");
        };
        assert!(asked.elapsed() < Duration::from_secs(1));
        drop(arrival);
        assert!(gate.is_open());
    }

    #[test]
    fn requests_from_many_threads_queue_in_the_order_of_their_times() {
        let (tx, rx) = channel();
        let door = Door::new(tx, input(), Reel::default());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..300).for_each(|_| door.lock_requested()));
            }
        });
        let times: Vec<u64> = rx
            .try_iter()
            .map(|msg| match msg {
                Msg::LockRequested(arrival) => arrival.at_ns,
                _ => panic!("not a lock"),
            })
            .collect();
        assert_eq!(times.len(), 1200);
        assert!(times.is_sorted());
    }

    /// Two requests with nobody handling them, as when the engine is busy.
    fn unhandled(first: Command) -> (Fakes, Vec<u64>, u64) {
        let fakes = Fakes::default();
        let (tx, rx) = channel();
        let (input, reel) = (input(), Reel::default());
        let gate = Arc::clone(&input.gate);
        let lane = Lane::new(
            "test-recorder",
            Some(Box::new(fakes.recording()) as Box<dyn Recording>),
            &Calls::default(),
        );
        reel.load(1, lane.clone());
        let door = Door::new(tx, input, reel);
        door.command(None, first, Box::new(|_| {}));
        door.locked(true);
        let (done, is_done) = channel();
        lane.call("Catching up", LIMIT, move |_| done.send(()).unwrap());
        is_done.recv_timeout(LIMIT).unwrap();
        let times = rx
            .try_iter()
            .map(|msg| match msg {
                Msg::Command(_, _, arrival, _) | Msg::Locked(_, arrival) => arrival.at_ns,
                _ => panic!("unexpected"),
            })
            .collect();
        (fakes, times, gate.closed_ns.load(Ordering::SeqCst))
    }

    #[test]
    fn a_request_has_one_time_everywhere() {
        let (fakes, times, closed_ns) = unhandled(Command::Pause);
        assert_eq!(fakes.script().paused_at, times);
        assert_eq!(closed_ns, times[1]);
    }

    #[test]
    fn a_lock_cannot_overtake_a_toggle() {
        let (fakes, times, _) = unhandled(Command::TogglePause);
        assert_eq!(fakes.script().paused_at, times);
    }
}
