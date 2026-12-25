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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::engine::{Answer, Msg};
use super::lane::Lane;
use super::machine::Run;
use super::ports::Collecting;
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

/// The way in to the engine from every other thread.
#[derive(Clone)]
pub(super) struct Door {
    engine: Sender<Msg>,
    input: Input,
    /// Held to stamp a request and queue it in one step, and never while
    /// waiting, so the queue is in the order of the stamps.
    order: Arc<Mutex<()>>,
}

impl Door {
    pub fn new(engine: Sender<Msg>, input: Input) -> Self {
        Self {
            engine,
            input,
            order: Arc::default(),
        }
    }

    fn enter(&self, shuts_input: bool, msg: impl FnOnce(Arrival) -> Msg) {
        let hold = shuts_input.then(|| self.input.hold());
        let _order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let at_ns = monotonic_ns();
        let _ = self.engine.send(msg(Arrival { at_ns, hold }));
    }

    /// `run` is the recording an overlay belongs to; the socket's commands are
    /// for whatever is going on.
    pub fn command(&self, run: Option<Run>, command: Command, answer: Answer) {
        let shuts_input = matches!(
            command,
            Command::Stop { .. } | Command::Pause | Command::TogglePause | Command::Cancel
        );
        self.enter(shuts_input, |arrival| {
            Msg::Command(run, command, arrival, answer)
        });
    }

    pub fn locked(&self, locked: bool) {
        self.enter(locked, |arrival| Msg::Locked(locked, arrival));
    }

    pub fn asleep(&self, asleep: bool) {
        self.enter(asleep, |arrival| Msg::Asleep(asleep, arrival));
    }

    pub fn lock_requested(&self) {
        self.enter(true, Msg::LockRequested);
    }

    pub fn died(&self, run: Run, reason: String) {
        self.enter(false, |arrival| Msg::Died(run, arrival.at_ns, reason));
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
        let door = Door::new(tx, input);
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
}
