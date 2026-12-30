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
use super::ports::{Collecting, Recording, Switches};
use crate::capture::clock::monotonic_ns;
use crate::capture::input::{Cutoff, Shut};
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
    /// How often it was closed. Raised last, so a close that counts has its
    /// time in `closed_ns` and has reached the cutoff.
    closes: AtomicU64,
    /// Of the collector now running. Held only to copy or replace it.
    cutoff: Mutex<Option<Cutoff>>,
    /// Of the same collector, with the recording it is for.
    switches: Mutex<Option<(Run, Arc<dyn Switches>)>>,
}

impl Gate {
    pub fn is_open(&self) -> bool {
        self.state.load(Ordering::SeqCst) == WANTED
    }

    fn cutoff(&self) -> MutexGuard<'_, Option<Cutoff>> {
        self.cutoff.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Of `run`'s collector, or of any, while it reads, and whose it is.
    pub fn switches(&self, run: Option<Run>) -> Option<(Run, Arc<dyn Switches>)> {
        let switches = self.switches.lock();
        let switches = switches.unwrap_or_else(PoisonError::into_inner);
        let is_wanted = |of: &Run| run.is_none_or(|run| run == *of);
        let of_run = switches.as_ref().filter(|(of, _)| is_wanted(of));
        of_run.map(|(run, switches)| (*run, Arc::clone(switches)))
    }

    fn set_collector(&self, collector: Option<(Run, &dyn Collecting)>) {
        *self.cutoff() = collector.map(|(_, collector)| collector.cutoff());
        let switches = collector.map(|(run, collector)| (run, collector.switches()));
        *self.switches.lock().unwrap_or_else(PoisonError::into_inner) = switches;
    }

    fn close(&self, at_ns: u64) {
        self.state.fetch_add(1, Ordering::SeqCst);
        self.closed_ns.fetch_max(at_ns, Ordering::SeqCst);
        if let Some(cutoff) = &*self.cutoff() {
            cutoff.close(at_ns);
        }
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

/// The collector of the recording under way, on its lane.
#[derive(Default)]
pub(super) struct Ears {
    collector: Option<Box<dyn Collecting>>,
    reading: bool,
    /// How many closes a pause has followed. Counted, because the cutoff wants
    /// a pause after each, also after one that is no later than the last.
    handled: u64,
}

impl Ears {
    /// Takes in a new collector, which is paused.
    pub fn put_on(&mut self, run: Run, collector: Box<dyn Collecting>, gate: &Gate) {
        gate.set_collector(Some((run, collector.as_ref())));
        self.collector = Some(collector);
        self.reading = false;
        self.handled = 0;
        self.follow(gate);
    }

    pub fn take_off(&mut self, gate: &Gate) -> Option<Box<dyn Collecting>> {
        gate.set_collector(None);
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
        let closes = gate.closes.load(Ordering::SeqCst);
        if closes != self.handled {
            collector.pause_at(gate.closed_ns.load(Ordering::SeqCst));
            self.handled = closes;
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
pub(super) struct Reel {
    loaded: Arc<Mutex<Loaded>>,
    /// Requests still with the engine that may resume the recorder, or pause it
    /// for the first time. A later pause that went ahead of one would come too
    /// early to count or leave the wrong time behind.
    turns: Arc<AtomicU64>,
}

impl Reel {
    fn current(&self) -> MutexGuard<'_, Loaded> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn load(&self, run: Run, lane: Lane<Tape>) {
        *self.current() = Some((run, lane));
    }

    pub fn unload(&self) {
        *self.current() = None;
    }

    fn is_of_another(&self, run: Run) -> bool {
        self.current().as_ref().is_some_and(|(of, _)| *of != run)
    }

    /// Pauses the recorder now if that is in order. The engine asks for the
    /// same pause when it gets to the request, which then changes nothing.
    fn pause(&self, asked_by: Option<Run>, at_ns: u64, limit: Duration) -> bool {
        let lane = match &*self.current() {
            Some((run, lane)) if asked_by.is_none_or(|by| by == *run) => lane.clone(),
            _ => return false,
        };
        if self.turns.load(Ordering::SeqCst) > 0 {
            return false;
        }
        pause_tape(&lane, at_ns, limit);
        true
    }

    fn turn(&self) -> Turn {
        self.turns.fetch_add(1, Ordering::SeqCst);
        Turn(Arc::clone(&self.turns))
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

/// Keeps later requests from getting to the recorder ahead of the engine until
/// it is dropped.
pub(super) struct Turn(Arc<AtomicU64>);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// When a request arrived, and what it holds until the engine has done all that
/// it leads to.
pub(super) struct Arrival {
    pub at_ns: u64,
    pub hold: Option<Hold>,
    pub turn: Option<Turn>,
    /// No key shows until the engine has changed which do, or has refused to.
    pub shut: Option<Shut>,
    /// Whose keys that shut. A change for any other recording would come too
    /// late: keys of that one may have shown since the request.
    pub shut_for: Option<Run>,
}

/// What a request may do to the clocks, and for whose recording if it is only
/// for one.
#[derive(Clone, Copy)]
enum Does {
    Neither,
    Pause(Option<Run>),
    Resume,
    /// Only the engine knows which.
    Either(Option<Run>),
    /// Change which keys show.
    Show(Option<Run>),
}

impl Does {
    fn when(away: bool) -> Self {
        if away {
            Self::Pause(None)
        } else {
            Self::Neither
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
    /// time and in one order: the input is cut off, or the shown keys are, the
    /// recorder pauses and the engine is told. The engine then goes through the requests in that same
    /// order and asks the recorder for every pause and resume with those
    /// times. A pause that was already made changes nothing, and only the
    /// engine resumes, so all clocks end up the same.
    fn enter(&self, does: Does, msg: impl FnOnce(Arrival) -> Msg) {
        let _order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let does = match does {
            // The engine refuses it, and this recording must not miss a thing
            // until then.
            Does::Pause(Some(by)) | Does::Either(Some(by)) if self.reel.is_of_another(by) => {
                Does::Neither
            }
            does => does,
        };
        let switches = match does {
            Does::Show(asked_by) => self.input.gate.switches(asked_by),
            _ => None,
        };
        let shut_for = switches.as_ref().map(|(run, _)| *run);
        let (shut, at_ns) = match switches.map(|(_, switches)| switches.key_gate().shut()) {
            Some((shut, at_ns)) => (Some(shut), at_ns),
            None => (None, monotonic_ns()),
        };
        let (pauses, resumes) = match does {
            Does::Neither | Does::Show(_) => (None, false),
            Does::Pause(asked_by) => (Some(asked_by), false),
            Does::Either(asked_by) => (Some(asked_by), true),
            Does::Resume => (None, true),
        };
        let hold = pauses.map(|_| self.input.hold(at_ns));
        let paused = pauses.map(|by| self.reel.pause(by, at_ns, self.input.limit));
        let turn = (resumes || paused == Some(false)).then(|| self.reel.turn());
        let _ = self.engine.send(msg(Arrival {
            at_ns,
            hold,
            turn,
            shut,
            shut_for,
        }));
    }

    #[cfg(test)]
    pub fn before_the_collector_is_there(&self, during: impl FnOnce()) {
        let switches = self.input.gate.switches.lock().unwrap().take();
        during();
        *self.input.gate.switches.lock().unwrap() = switches;
    }

    /// `run` is the recording an overlay belongs to; the socket's commands are
    /// for whatever is going on.
    pub fn command(&self, run: Option<Run>, command: Command, answer: Answer) {
        let does = match command {
            Command::Stop { .. } | Command::Pause | Command::Cancel | Command::Discard => {
                Does::Pause(run)
            }
            Command::TogglePause => Does::Either(run),
            Command::Resume => Does::Resume,
            Command::ShowKeys { .. } => Does::Show(run),
            _ => Does::Neither,
        };
        self.enter(does, |arrival| Msg::Command(run, command, arrival, answer));
    }

    /// Whose recorder a pause goes to.
    #[cfg(test)]
    pub fn loaded_for(&self) -> Option<Run> {
        self.reel.current().as_ref().map(|(run, _)| *run)
    }

    pub fn locked(&self, locked: bool) {
        self.enter(Does::when(locked), |arrival| Msg::Locked(locked, arrival));
    }

    pub fn asleep(&self, asleep: bool) {
        self.enter(Does::when(asleep), |arrival| Msg::Asleep(asleep, arrival));
    }

    pub fn lock_requested(&self) {
        self.enter(Does::Pause(None), Msg::LockRequested);
    }

    pub fn died(&self, run: Run, reason: String) {
        self.enter(Does::Neither, |arrival| {
            Msg::Died(run, arrival.at_ns, reason)
        });
    }

    /// What the overlay takes from the app. The input hears of it before this
    /// returns, because what is pressed next is already the overlay's.
    pub fn drawing(&self, run: Run, active: bool, pen: bool) {
        if let Some((_, switches)) = self.input.gate.switches(Some(run)) {
            switches.set_drawing(active, monotonic_ns());
        }
        self.send(Msg::Drawing(run, pen));
    }

    pub fn pointer_taken(&self, run: Run, taken: bool) {
        if let Some((_, switches)) = self.input.gate.switches(Some(run)) {
            switches.set_pointer_taken(taken, monotonic_ns());
        }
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
                ears.put_on(1, collector, &gate);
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
    fn a_pause_follows_every_close_whatever_its_time() {
        let fakes = Fakes::default();
        let input = input();
        input.set_wanted(true);
        let (gate, collector) = (Arc::clone(&input.gate), Box::new(fakes.clone()));
        input.ears.call("Starting", LIMIT, move |ears| {
            ears.put_on(1, collector, &gate);
        });
        let at_ns = monotonic_ns();
        for (case, at_ns) in [
            ("first", at_ns),
            ("same time", at_ns),
            ("earlier", at_ns - 1_000_000),
        ] {
            drop(input.hold(at_ns));
            let calls = calls(&input, &fakes);
            assert!(
                calls.contains(&"input pause".to_string()),
                "{case}: {calls:?}"
            );
            assert_eq!(
                fakes.script().cutoff.cut_ns(),
                u64::MAX,
                "{case}: still shut"
            );
        }
    }

    #[test]
    fn a_busy_collector_cannot_delay_the_cutoff_or_the_request() {
        let fakes = Fakes::default();
        let input = input();
        input.set_wanted(true);
        let (gate, collector) = (Arc::clone(&input.gate), Box::new(fakes.clone()));
        input.ears.call("Starting", LIMIT, move |ears| {
            ears.put_on(1, collector, &gate);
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

    /// Has every call in the lane done.
    fn finish<S: Send + 'static>(lane: &Lane<S>) {
        let (done, is_done) = channel();
        lane.call("Catching up", LIMIT, move |_| done.send(()).unwrap());
        is_done.recv_timeout(LIMIT).unwrap();
    }

    fn recorder(fakes: &Fakes) -> Lane<Tape> {
        let recording: Box<dyn Recording> = Box::new(fakes.recording());
        Lane::new("test-recorder", Some(recording), &Calls::default())
    }

    /// Two requests with nobody handling them, as when the engine is busy.
    fn unhandled(first: Command) -> (Fakes, Vec<u64>, u64) {
        let fakes = Fakes::default();
        let (tx, rx) = channel();
        let (input, reel) = (input(), Reel::default());
        let gate = Arc::clone(&input.gate);
        let lane = recorder(&fakes);
        reel.load(1, lane.clone());
        let door = Door::new(tx, input, reel);
        door.command(None, first, Box::new(|_| {}));
        door.locked(true);
        finish(&lane);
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
    fn nothing_overtakes_a_request_from_before_the_recorder_was_known() {
        let fakes = Fakes::default();
        let (tx, rx) = channel();
        let reel = Reel::default();
        let door = Door::new(tx, input(), reel.clone());
        door.command(None, Command::Pause, Box::new(|_| {}));
        let lane = recorder(&fakes);
        reel.load(1, lane.clone());
        door.locked(true);
        finish(&lane);
        assert_eq!(fakes.script().paused_at, [0; 0], "the lock came first");

        // The engine gets to both, and the next one may go ahead again.
        drop(rx.try_iter().collect::<Vec<_>>());
        door.locked(true);
        finish(&lane);
        assert_eq!(fakes.script().paused_at.len(), 1);
    }

    #[test]
    fn nothing_overtakes_a_resume_that_the_engine_has_yet_to_make() {
        let fakes = Fakes::default();
        let (tx, rx) = channel();
        let reel = Reel::default();
        let door = Door::new(tx, input(), reel.clone());
        let lane = recorder(&fakes);
        reel.load(1, lane.clone());
        for command in [Command::Pause, Command::Resume, Command::Pause] {
            door.command(None, command, Box::new(|_| {}));
        }
        door.locked(true);
        finish(&lane);
        assert_eq!(fakes.script().paused_at.len(), 1);
        drop(rx);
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
        // The lock's own pause waits for what the engine makes of the toggle.
        assert_eq!(fakes.script().paused_at, times[..1]);
    }
}
