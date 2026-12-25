//! The bridge to the on-screen parts. The overlay and the picker need the
//! main thread, so the service asks for them through a channel that the UI
//! empties from its poll.
//!
//! The UI side keeps the [`UiInbox`], gives it the app's waker, and on every
//! poll handles [`UiInbox::next`] until it is `None`. `docs/capture-service.md`
//! says what each request needs.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::ServiceHandle;
use super::ports::{Overlay, OverlaySetup, PickRequest, Picker};
use crate::capture::model::{Stroke, Target};
use crate::capture::protocol::State;

const SHOW_LIMIT: Duration = Duration::from_secs(5);
const FINISH_LIMIT: Duration = Duration::from_secs(2);
const CANCEL_POLL: Duration = Duration::from_millis(30);

/// The same type as Rune's `Waker`.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Answers one request. Dropping it unanswered counts as a failure.
#[derive(Debug)]
pub struct Reply<T>(Sender<T>);

impl<T> Reply<T> {
    pub fn send(self, answer: T) {
        let _ = self.0.send(answer);
    }
}

pub enum UiRequest {
    /// Open the picker and answer with the choice, `Ok(None)` when the user
    /// backs out.
    Pick {
        request: PickRequest,
        reply: Reply<Result<Option<Target>, String>>,
    },
    /// Close the picker; its answer is no longer wanted.
    StopPicking,
    /// Open the overlay and answer once it is up. Keep `service` for strokes,
    /// the pen and the capsule's buttons until `Finish`.
    Show {
        setup: Box<OverlaySetup>,
        service: ServiceHandle,
        reply: Reply<Result<(), String>>,
    },
    State(Box<State>),
    /// Turn the pen on or off. Repeats what the UI reported itself, too.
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
        },
        UiInbox { inbox, wake },
    )
}

/// The main thread's end.
pub struct UiInbox {
    inbox: Receiver<UiRequest>,
    wake: Arc<Mutex<Option<Wake>>>,
}

impl UiInbox {
    /// Called from any thread whenever a request is waiting.
    pub fn set_waker(&self, wake: Wake) {
        // Anything sent before there was a waker is still waiting.
        wake();
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    pub fn next(&self) -> Option<UiRequest> {
        self.inbox.try_recv().ok()
    }
}

/// The service's end, which is its [`Picker`] and its [`Overlay`].
#[derive(Clone)]
pub struct UiPort {
    requests: Sender<UiRequest>,
    wake: Arc<Mutex<Option<Wake>>>,
}

impl UiPort {
    /// Ends the main loop, for the service's `on_exit`.
    pub fn quit(&self) {
        self.ask(UiRequest::Quit);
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
    ) -> Result<Option<Target>, String> {
        let (reply, answer) = channel();
        self.ask(UiRequest::Pick {
            request: request.clone(),
            reply: Reply(reply),
        });
        loop {
            match answer.recv_timeout(CANCEL_POLL) {
                Ok(answer) => return answer,
                Err(RecvTimeoutError::Timeout) if !cancel.is_cancelled() => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.ask(UiRequest::StopPicking);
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
    fn show(&self, setup: OverlaySetup, service: ServiceHandle) -> Result<(), String> {
        let (reply, answer) = channel();
        self.ask(UiRequest::Show {
            setup: Box::new(setup),
            service,
            reply: Reply(reply),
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
        let (reply, answer) = channel();
        self.ask(UiRequest::Finish {
            reply: Reply(reply),
        });
        answer.recv_timeout(FINISH_LIMIT).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn request() -> PickRequest {
        PickRequest {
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
            move || port.pick(&request(), &cancel)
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
        assert!(matches!(next(), UiRequest::StopPicking));
        assert_eq!(picking.join().unwrap(), Ok(None));
        reply.send(Ok(None));
        assert!(woken.load(Ordering::Relaxed) >= 3);

        let picking = std::thread::spawn({
            let port = port.clone();
            move || port.pick(&request(), &CancellationToken::new())
        });
        drop(next());
        assert!(picking.join().unwrap().is_err());

        drop(inbox);
        assert!(port.pick(&request(), &CancellationToken::new()).is_err());
        assert!(port.finish().is_none());
    }
}
