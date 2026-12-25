//! What must not wait for the engine: noting when a request arrived, and
//! closing the input at that moment.
//!
//! Every way in goes through a [`Door`]. A request that ends or pauses a
//! recording holds the [`Gate`] shut from the thread it arrived on, until the
//! engine has dealt with it. However late that is, nothing typed after the
//! request is read, and the time it carries is where the recording ends.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::engine::{Answer, Msg};
use super::ports::Collecting;
use crate::capture::clock::monotonic_ns;
use crate::capture::protocol::Command;

#[derive(Default)]
struct Valve {
    input: Option<Box<dyn Collecting>>,
    /// Whether the engine wants the input read.
    open: bool,
    /// Requests that arrived and are not dealt with.
    holds: usize,
    reading: bool,
}

impl Valve {
    fn settle(&mut self) {
        let read = self.open && self.holds == 0;
        if let Some(input) = &self.input
            && read != self.reading
        {
            if read {
                input.resume();
            } else {
                input.pause();
            }
            self.reading = read;
        }
    }
}

/// Holds the collector of the recording under way.
#[derive(Default)]
pub(super) struct Gate(Mutex<Valve>);

impl Gate {
    fn valve(&self) -> MutexGuard<'_, Valve> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hold(self: &Arc<Self>) -> Hold {
        let mut valve = self.valve();
        valve.holds += 1;
        valve.settle();
        Hold(Arc::clone(self))
    }

    pub fn set_open(&self, open: bool) {
        let mut valve = self.valve();
        valve.open = open;
        valve.settle();
    }

    /// Puts a collector behind the gate. It is not read before the gate
    /// opens, whatever state it comes in.
    pub fn install(&self, input: Box<dyn Collecting>) {
        input.pause();
        let mut valve = self.valve();
        valve.input = Some(input);
        valve.reading = false;
        valve.settle();
    }

    pub fn take(&self) -> Option<Box<dyn Collecting>> {
        self.valve().input.take()
    }

    pub fn with<T>(&self, ask: impl FnOnce(&dyn Collecting) -> T) -> Option<T> {
        self.valve().input.as_deref().map(ask)
    }
}

/// Keeps the gate shut until it is dropped.
pub(super) struct Hold(Arc<Gate>);

impl Drop for Hold {
    fn drop(&mut self) {
        let mut valve = self.0.valve();
        valve.holds -= 1;
        valve.settle();
    }
}

/// When something arrived, and the hold it has on the input since.
pub(super) struct Arrival {
    pub at_ns: u64,
    pub hold: Option<Hold>,
}

/// The way in to the engine from every other thread.
#[derive(Clone)]
pub(super) struct Door {
    pub engine: Sender<Msg>,
    pub gate: Arc<Gate>,
}

impl Door {
    /// Call on the thread the request arrived on, before anything else.
    pub fn arrive(&self, shuts_input: bool) -> Arrival {
        Arrival {
            at_ns: monotonic_ns(),
            hold: shuts_input.then(|| self.gate.hold()),
        }
    }

    pub fn command(&self, command: Command, answer: Answer) {
        let shuts_input = matches!(
            command,
            Command::Stop { .. } | Command::Pause | Command::TogglePause | Command::Cancel
        );
        let arrival = self.arrive(shuts_input);
        self.send(Msg::Command(command, arrival, answer));
    }

    pub fn send(&self, msg: Msg) {
        let _ = self.engine.send(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::super::fakes::Fakes;
    use super::*;

    #[test]
    fn a_waiting_request_keeps_the_gate_shut_against_the_engine() {
        let fakes = Fakes::default();
        let calls = || std::mem::take(&mut fakes.script().calls);
        let gate = Arc::new(Gate::default());
        gate.set_open(true);
        gate.install(Box::new(fakes.clone()));
        assert_eq!(calls(), ["input pause", "input resume"]);

        let (stop, lock) = (gate.hold(), gate.hold());
        assert_eq!(calls(), ["input pause"]);
        gate.set_open(false);
        // The engine is still busy with a resume from before the stop.
        gate.set_open(true);
        drop(lock);
        assert_eq!(calls(), [""; 0]);
        gate.set_open(false);
        drop(stop);
        assert_eq!(calls(), [""; 0]);
        gate.set_open(true);
        assert_eq!(calls(), ["input resume"]);

        // A request that arrives before the collector does holds it, too.
        gate.take();
        let stop = gate.hold();
        gate.install(Box::new(fakes.clone()));
        assert_eq!(calls(), ["input pause"]);
        drop(stop);
        assert_eq!(calls(), ["input resume"]);
    }
}
