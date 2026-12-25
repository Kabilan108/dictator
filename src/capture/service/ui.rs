//! The bridge to the on-screen parts. The overlay and the picker need the
//! main thread, so the service asks for them through a channel that the UI
//! empties from its poll.
//!
//! The UI side keeps the [`UiInbox`], gives it the app's waker, and on every
//! poll handles [`UiInbox::next`] until it is `None`. `docs/capture-service.md`
//! says what each request needs.

use std::cell::Cell;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::ports::{Overlay, OverlaySetup, PickRequest, Picked, Picker};
use super::{ServiceHandle, Watchdog, Watched};
use crate::capture::model::Stroke;
use crate::capture::protocol::State;

/// The overlay allows itself 15 seconds while the process is young and 3.5
/// after that, so this is reached only when the UI hangs.
const SHOW_LIMIT: Duration = Duration::from_secs(16);
const CLEAR_LIMIT: Duration = Duration::from_secs(2);
/// The overlay itself gives up on a stuck UI after 2 seconds, and still has the
/// strokes that were done by then.
const FINISH_LIMIT: Duration = Duration::from_secs(4);
const CANCEL_POLL: Duration = Duration::from_millis(30);

/// The same type as Rune's `Waker`.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Answers one request. Dropping it unanswered counts as a failure.
pub struct Reply<T> {
    answer: Sender<T>,
    /// Until the UI has answered, whether or not anyone waits any more.
    watched: Option<Watched>,
}

impl<T> Reply<T> {
    /// What to drop once the UI has opened what was asked for, when only that is
    /// watched and not the answer.
    pub fn until_taken(&mut self) -> Option<Watched> {
        self.watched.take()
    }

    pub fn send(self, answer: T) {
        let Self {
            answer: to,
            watched,
        } = self;
        drop(watched);
        let _ = to.send(answer);
    }
}

pub enum UiRequest {
    /// Open the picker and answer with the choice, `Ok(None)` when the user
    /// backs out.
    Pick {
        request: PickRequest,
        reply: Reply<Result<Option<Picked>, String>>,
    },
    /// Close the picker if it still shows this pick; its answer is no longer
    /// wanted. A newer pick may be open by the time this is read.
    StopPicking {
        id: u64,
    },
    /// Take whatever is on screen away and answer once it is gone.
    Clear {
        reply: Reply<()>,
    },
    /// Open the overlay and answer once it is up. Keep `service` for strokes,
    /// the pen and the capsule's buttons until `Finish`.
    Show {
        setup: Box<OverlaySetup>,
        service: ServiceHandle,
        reply: Reply<Result<(), String>>,
    },
    State(Box<State>),
    /// Turn the pen on or off. Never an echo of what the UI reported.
    Draw(bool),
    Pause {
        at_ns: u64,
    },
    Resume {
        at_ns: u64,
    },
    /// Close the overlay and answer with every stroke.
    Finish {
        reply: Reply<Vec<Stroke>>,
    },
    /// The service has finished its work; leave the main loop.
    Quit,
}

pub fn ui_channel() -> (UiPort, UiInbox) {
    let (requests, inbox) = channel();
    let wake = Arc::new(Mutex::new(None));
    (
        UiPort {
            requests,
            wake: Arc::clone(&wake),
            watchdog: Arc::default(),
        },
        UiInbox {
            inbox,
            wake,
            newest_pick: Cell::new(0),
        },
    )
}

/// The main thread's end.
pub struct UiInbox {
    inbox: Receiver<UiRequest>,
    newest_pick: Cell<u64>,
    wake: Arc<Mutex<Option<Wake>>>,
}

impl UiInbox {
    /// Called from any thread whenever a request is waiting.
    pub fn set_waker(&self, wake: Wake) {
        // Anything sent before there was a waker is still waiting.
        wake();
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    /// Picks are asked for from threads of their own, so an abandoned one can
    /// arrive after the one that replaced it, and is left out. The end of an
    /// older one is not: its picker may still be on screen.
    pub fn next(&self) -> Option<UiRequest> {
        loop {
            let request = self.inbox.try_recv().ok()?;
            match &request {
                UiRequest::Pick { request, .. } if request.id < self.newest_pick.get() => {}
                UiRequest::Pick { request: pick, .. } => {
                    self.newest_pick.set(pick.id);
                    return Some(request);
                }
                _ => return Some(request),
            }
        }
    }
}

/// The service's end, which is its [`Picker`] and its [`Overlay`].
#[derive(Clone)]
pub struct UiPort {
    requests: Sender<UiRequest>,
    wake: Arc<Mutex<Option<Wake>>>,
    watchdog: Arc<OnceLock<Watchdog>>,
}

impl UiPort {
    /// Ends the main loop, for the service's `on_exit`.
    pub fn quit(&self) {
        self.ask(UiRequest::Quit);
    }

    /// `what` starts a sentence on what the UI is doing.
    fn reply<T>(&self, what: &'static str) -> (Reply<T>, Receiver<T>) {
        let (answer, answered) = channel();
        let watched = self.watchdog.get().map(|watchdog| watchdog.watch(what));
        (Reply { answer, watched }, answered)
    }

    /// Whether there is still a UI to receive it.
    fn ask(&self, request: UiRequest) -> bool {
        let sent = self.requests.send(request).is_ok();
        let wake = self
            .wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(wake) = wake {
            wake();
        }
        sent
    }
}

impl Picker for UiPort {
    fn pick(
        &self,
        request: &PickRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<Picked>, String> {
        // The user may take any time over it, so the UI ends the watch when it
        // opens the picker. Nothing else would tell that it hangs.
        let (reply, answer) = self.reply("Opening the picker");
        self.ask(UiRequest::Pick {
            request: request.clone(),
            reply,
        });
        loop {
            match answer.recv_timeout(CANCEL_POLL) {
                Ok(answer) => return answer,
                Err(RecvTimeoutError::Timeout) if !cancel.is_cancelled() => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.ask(UiRequest::StopPicking { id: request.id });
                    return Ok(None);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("The picker could not be opened".to_string());
                }
            }
        }
    }
}

impl Overlay for UiPort {
    fn watched_by(&self, watchdog: Watchdog) {
        let _ = self.watchdog.set(watchdog);
    }

    fn clear(&self) {
        let (reply, answer) = self.reply("Clearing the screen");
        self.ask(UiRequest::Clear { reply });
        if answer.recv_timeout(CLEAR_LIMIT).is_err() {
            tracing::warn!("the last recording's overlay may still be on screen");
        }
    }

    fn show(&self, setup: OverlaySetup, service: ServiceHandle) -> Result<(), String> {
        let (reply, answer) = self.reply("Showing the overlay");
        self.ask(UiRequest::Show {
            setup: Box::new(setup),
            service,
            reply,
        });
        answer
            .recv_timeout(SHOW_LIMIT)
            .unwrap_or_else(|_| Err("the screen did not answer".to_string()))
    }

    fn state(&self, state: &State) {
        self.ask(UiRequest::State(Box::new(state.clone())));
    }

    fn draw(&self, on: bool) {
        self.ask(UiRequest::Draw(on));
    }

    fn pause(&self, at_ns: u64) {
        self.ask(UiRequest::Pause { at_ns });
    }

    fn resume(&self, at_ns: u64) {
        self.ask(UiRequest::Resume { at_ns });
    }

    fn finish(&self) -> Option<Vec<Stroke>> {
        let (reply, answer) = self.reply("Closing the overlay");
        self.ask(UiRequest::Finish { reply });
        answer.recv_timeout(FINISH_LIMIT).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::capture::service::lane::Calls;

    fn request(id: u64) -> PickRequest {
        PickRequest {
            id,
            kind: Default::default(),
            output: None,
        }
    }

    #[test]
    fn a_cancelled_pick_closes_the_picker_and_a_dropped_one_fails() {
        let (port, inbox) = ui_channel();
        let woken = Arc::new(AtomicUsize::new(0));
        inbox.set_waker({
            let woken = Arc::clone(&woken);
            Arc::new(move || {
                woken.fetch_add(1, Ordering::Relaxed);
            })
        });
        let cancel = CancellationToken::new();
        let picking = std::thread::spawn({
            let (port, cancel) = (port.clone(), cancel.clone());
            move || port.pick(&request(1), &cancel)
        });
        let next = || loop {
            if let Some(request) = inbox.next() {
                break request;
            }
            std::thread::yield_now();
        };
        let UiRequest::Pick { reply, .. } = next() else {
            panic!("expected a pick");
        };
        cancel.cancel();
        assert!(matches!(next(), UiRequest::StopPicking { id: 1 }));
        assert_eq!(picking.join().unwrap(), Ok(None));
        reply.send(Ok(None));
        assert!(woken.load(Ordering::Relaxed) >= 3);

        let picking = std::thread::spawn({
            let port = port.clone();
            move || port.pick(&request(2), &CancellationToken::new())
        });
        drop(next());
        assert!(picking.join().unwrap().is_err());

        drop(inbox);
        assert!(port.pick(&request(2), &CancellationToken::new()).is_err());
        assert!(port.finish().is_none());
    }

    #[test]
    fn a_pick_is_watched_until_the_ui_has_taken_it() {
        let (port, inbox) = ui_channel();
        let (calls, limit) = (Calls::default(), Duration::from_millis(40));
        port.watched_by(Watchdog::new(calls.clone(), limit));
        let cancel = CancellationToken::new();
        let pick = |id| {
            std::thread::spawn({
                let (port, cancel) = (port.clone(), cancel.clone());
                move || port.pick(&request(id), &cancel)
            })
        };
        let next = || loop {
            if let Some(UiRequest::Pick { reply, .. }) = inbox.next() {
                break reply;
            }
            std::thread::yield_now();
        };

        let picking = pick(1);
        let mut chosen_late = next();
        drop(chosen_late.until_taken());
        std::thread::sleep(limit * 3);
        assert_eq!(calls.overdue(), None, "the user may take any time");
        chosen_late.send(Ok(None));
        assert_eq!(picking.join().unwrap(), Ok(None));

        let picking = pick(2);
        let mut hung = next();
        let never_taken = hung.until_taken();
        cancel.cancel();
        assert_eq!(picking.join().unwrap(), Ok(None));
        drop(hung);
        std::thread::sleep(limit * 3);
        assert!(calls.overdue().unwrap().starts_with("Opening the picker"));
        drop(never_taken);
    }

    #[test]
    fn a_pick_that_was_replaced_is_never_shown() {
        let (port, inbox) = ui_channel();
        let pick = |id| {
            let (reply, answer) = port.reply("Picking");
            port.ask(UiRequest::Pick {
                request: request(id),
                reply,
            });
            answer
        };
        let newer: Receiver<Result<Option<Picked>, String>> = pick(2);
        let older = pick(1);
        port.ask(UiRequest::StopPicking { id: 1 });
        port.quit();
        let shown = inbox.next();
        assert!(matches!(&shown, Some(UiRequest::Pick { request, .. }) if request.id == 2));
        // The older one's picker may be up from before, so its end counts.
        assert!(matches!(
            inbox.next(),
            Some(UiRequest::StopPicking { id: 1 })
        ));
        assert!(matches!(inbox.next(), Some(UiRequest::Quit)));
        assert!(older.try_recv().is_err());
        drop((shown, newer));
    }
}
