//! One ordered queue for each part that can take its time, and one watchdog
//! over whatever is running in them.
//!
//! The engine only ever puts calls in a queue. A call that is still running
//! after its limit will not come back, and everything behind it waits for
//! nothing, so the service ends and is started again; the journal has what is
//! needed to go on.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

struct Call {
    what: &'static str,
    since: Instant,
    limit: Duration,
    got_stuck: bool,
}

#[derive(Default)]
struct Outstanding {
    calls: HashMap<u64, Call>,
    next: u64,
}

/// Every call that is running now, and how long it may.
#[derive(Clone, Default)]
pub(super) struct Calls(Arc<Mutex<Outstanding>>);

impl Calls {
    fn outstanding(&self) -> MutexGuard<'_, Outstanding> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts from now until the answer is dropped. `what` starts a sentence:
    /// "Opening the overlay".
    pub fn begin(&self, what: &'static str, limit: Duration) -> Running {
        let mut outstanding = self.outstanding();
        let id = outstanding.next;
        outstanding.next += 1;
        outstanding.calls.insert(
            id,
            Call {
                what,
                since: Instant::now(),
                limit,
                got_stuck: false,
            },
        );
        Running {
            calls: self.clone(),
            id,
        }
    }

    /// Why the service has to end, if it does.
    pub fn overdue(&self) -> Option<String> {
        let mut why = None;
        for call in self.outstanding().calls.values_mut() {
            if call.since.elapsed() > call.limit {
                call.got_stuck = true;
                why = Some(format!(
                    "{} got stuck for {} seconds, so the service starts again",
                    call.what,
                    call.limit.as_secs()
                ));
            }
        }
        why
    }
}

pub(super) struct Running {
    calls: Calls,
    id: u64,
}

impl Running {
    /// It got somewhere, so its time starts over.
    pub fn moved(&self) {
        if let Some(call) = self.calls.outstanding().calls.get_mut(&self.id) {
            call.since = Instant::now();
        }
    }

    /// Whether the service ends because of this, even if it goes on after all.
    pub fn got_stuck(&self) -> bool {
        let outstanding = self.calls.outstanding();
        outstanding
            .calls
            .get(&self.id)
            .is_some_and(|call| call.got_stuck)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.calls.outstanding().calls.remove(&self.id);
    }
}

/// Watches for what a part has been asked and has not answered, also after the
/// part itself stopped waiting for it.
#[derive(Clone)]
pub struct Watchdog {
    calls: Calls,
    limit: Duration,
}

impl Watchdog {
    pub(super) fn new(calls: Calls, limit: Duration) -> Self {
        Self { calls, limit }
    }

    /// Ends the service if the answer is not dropped in time.
    pub fn watch(&self, what: &'static str) -> Watched {
        Watched(self.calls.begin(what, self.limit))
    }
}

/// Something still to be answered.
pub struct Watched(#[expect(dead_code, reason = "counts until it is dropped")] Running);

struct Task<S> {
    what: &'static str,
    limit: Duration,
    run: Box<dyn FnOnce(&mut S) + Send>,
}

/// A part on a thread of its own, called in the order it was asked. The
/// thread ends, and drops the part, once every clone is gone.
pub(super) struct Lane<S>(Sender<Task<S>>);

impl<S> Clone for Lane<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S: Send + 'static> Lane<S> {
    pub fn new(name: &str, mut part: S, calls: &Calls) -> Self {
        let (tasks, queue) = channel::<Task<S>>();
        let calls = calls.clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                for task in queue {
                    let _running = calls.begin(task.what, task.limit);
                    // The next call needs this thread, whatever went wrong
                    // with one.
                    if catch_unwind(AssertUnwindSafe(|| (task.run)(&mut part))).is_err() {
                        tracing::warn!("{} failed", task.what);
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, name, "a part of capture cannot run");
        }
        Self(tasks)
    }

    /// Returns at once. Without the thread the call is dropped, and with it
    /// whatever it was to answer.
    pub fn call(
        &self,
        what: &'static str,
        limit: Duration,
        run: impl FnOnce(&mut S) + Send + 'static,
    ) {
        let _ = self.0.send(Task {
            what,
            limit,
            run: Box::new(run),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_run_in_order_and_a_failed_one_does_not_end_the_lane() {
        let lane = Lane::new("test", Vec::new(), &Calls::default());
        let limit = Duration::from_secs(5);
        for number in 0..3 {
            lane.call("Counting", limit, move |seen| {
                seen.push(number);
                assert!(number != 1, "failed on purpose");
            });
        }
        let (tx, rx) = channel();
        lane.call("Telling", limit, move |seen| tx.send(seen.clone()).unwrap());
        assert_eq!(rx.recv_timeout(limit).unwrap(), [0, 1, 2]);
    }

    #[test]
    fn only_a_call_that_runs_too_long_is_overdue() {
        let calls = Calls::default();
        let short = Duration::from_millis(40);
        let patient = calls.begin("Waiting", Duration::from_secs(60));
        let running = calls.begin("Hanging", short);
        assert_eq!(calls.overdue(), None);
        std::thread::sleep(short * 2);
        assert!(calls.overdue().unwrap().starts_with("Hanging got stuck"));
        running.moved();
        assert_eq!(calls.overdue(), None);
        std::thread::sleep(short * 2);
        drop(running);
        assert_eq!(calls.overdue(), None);
        drop(patient);
    }
}
