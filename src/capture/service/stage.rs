//! The thread that waits for the screen and the input devices, so the engine
//! does not. It does one thing after another, in the order it was asked, which
//! keeps one recording's overlay from being taken for the next one's.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};

use super::ports::{Overlay, OverlaySetup};
use crate::capture::model::Stroke;

type Task = Box<dyn FnOnce(&mut Scene) + Send>;

/// What is on screen, as the stage's thread knows it.
pub(super) struct Scene {
    pub overlay: Arc<dyn Overlay>,
    shown: bool,
}

impl Scene {
    pub fn clear(&mut self) {
        self.shown = false;
        self.overlay.clear();
    }

    pub fn show(
        &mut self,
        setup: OverlaySetup,
        service: super::ServiceHandle,
    ) -> Result<(), String> {
        self.shown = true;
        self.overlay.show(setup, service)
    }

    /// Closes the overlay. `None` when it cannot say what was drawn. One that
    /// never opened still remembers the last recording, so it is not asked.
    pub fn finish(&mut self) -> Option<Vec<Stroke>> {
        if std::mem::take(&mut self.shown) {
            self.overlay.finish()
        } else {
            Some(Vec::new())
        }
    }
}

pub(super) struct Stage(Sender<Task>);

impl Stage {
    pub fn new(overlay: Arc<dyn Overlay>) -> Self {
        let (tasks, queue) = channel::<Task>();
        let mut scene = Scene {
            overlay,
            shown: false,
        };
        let spawned = std::thread::Builder::new()
            .name("capture-stage".to_string())
            .spawn(move || {
                for task in queue {
                    // The next recording needs this thread, whatever went
                    // wrong with one step.
                    if catch_unwind(AssertUnwindSafe(|| task(&mut scene))).is_err() {
                        tracing::warn!("a step on the screen failed");
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "recordings go without an overlay and input");
        }
        Self(tasks)
    }

    /// Queues `task` and returns at once. Without the thread it is dropped,
    /// and with it whatever it was to answer.
    pub fn then(&self, task: impl FnOnce(&mut Scene) + Send + 'static) {
        let _ = self.0.send(Box::new(task));
    }
}
