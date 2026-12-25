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
use crate::capture::protocol::Command;

/// Set while the engine wants input. The other bits count the requests that
/// arrived and are not dealt with.
const WANTED: u64 = 1 << 63;

/// Whether input may be read now.
#[derive(Default)]
pub(super) struct Gate(AtomicU64);

impl Gate {
    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::SeqCst) == WANTED
    }
}

/// The collector of the recording under way, on its lane.
#[derive(Default)]
pub(super) struct Ears {
    collector: Option<Box<dyn Collecting>>,
    reading: bool,
}

impl Ears {
    /// Takes a new collector in. It reads nothing before the gate opens,
    /// whatever state it comes in.
    pub fn put_on(&mut self, collector: Box<dyn Collecting>, gate: &Gate) {
        collector.pause();
        self.collector = Some(collector);
        self.reading = false;
        self.follow(gate);
    }

    pub fn take_off(&mut self) -> Option<Box<dyn Collecting>> {
        self.collector.take()
    }

    pub fn collector(&self) -> Option<&dyn Collecting> {
        self.collector.as_deref()
    }

    /// Does what the gate says by the time this runs, not what it said when
    /// this was asked for, so calls that wait in the lane do no harm.
    fn follow(&mut self, gate: &Gate) {
        let read = gate.is_open();
        if let Some(collector) = &self.collector
            && read != self.reading
        {
            if read {
                collector.resume();
            } else {
                collector.pause();
            }
            self.reading = read;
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

    fn hold(&self) -> Hold {
        self.gate.0.fetch_add(1, Ordering::SeqCst);
        self.follow();
        Hold(self.clone())
    }

    pub fn set_wanted(&self, wanted: bool) {
        let before = if wanted {
            self.gate.0.fetch_or(WANTED, Ordering::SeqCst)
        } else {
            self.gate.0.fetch_and(!WANTED, Ordering::SeqCst)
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
        self.0.gate.0.fetch_sub(1, Ordering::SeqCst);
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
    Input,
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

    fn enter(&self, shuts: Shuts, msg: impl FnOnce(Arrival) -> Msg) {
        let hold = (shuts != Shuts::Nothing).then(|| self.input.hold());
        let _order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let at_ns = monotonic_ns();
        if let Shuts::Recording(asked_by) = shuts {
            self.reel.pause(asked_by, at_ns, self.input.limit);
        }
        let _ = self.engine.send(msg(Arrival { at_ns, hold }));
    }

    /// `run` is the recording an overlay belongs to; the socket's commands are
    /// for whatever is going on.
    pub fn command(&self, run: Option<Run>, command: Command, answer: Answer) {
        let shuts = match command {
            Command::Stop { .. } | Command::Pause | Command::Cancel => Shuts::Recording(run),
            // Only the engine knows which way it goes.
            Command::TogglePause => Shuts::Input,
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

    pub fn input_is_open(&self) -> bool {
        self.input.gate.is_open()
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
        assert_eq!(calls(&input, &fakes), ["input pause", "input resume"]);

        let (stop, lock) = (input.hold(), input.hold());
        assert_eq!(calls(&input, &fakes), ["input pause"]);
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
        let stop = input.hold();
        put_on();
        assert!(!calls(&input, &fakes).contains(&"input resume".to_string()));
        drop(stop);
        assert_eq!(calls(&input, &fakes), ["input resume"]);
    }

    #[test]
    fn a_busy_collector_cannot_delay_the_cutoff_or_the_request() {
        let input = input();
        input.set_wanted(true);
        input.ears.call("Snapshotting", LIMIT, |_| {
            std::thread::sleep(Duration::from_secs(2));
        });
        let (tx, rx) = channel();
        let door = Door::new(tx, input, Reel::default());
        assert!(door.input_is_open());
        let asked = Instant::now();
        door.locked(true);
        assert!(!door.input_is_open());
        let Ok(Msg::Locked(true, arrival)) = rx.try_recv() else {
            panic!("the lock was not queued");
        };
        assert!(asked.elapsed() < Duration::from_secs(1));
        drop(arrival);
        assert!(door.input_is_open());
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
}
