//! The real input collector behind the service's [`Input`].

use super::ports::{Collected, Collecting, Input, InputSetup};
use crate::capture::clock::CaptureClock;
use crate::capture::input::{Collector, DrawKey, LiveFeed, Options};

/// Reads the session's pointer, keyboards and windows.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionInput;

impl Input for SessionInput {
    fn start(&self, setup: InputSetup) -> Result<Box<dyn Collecting>, String> {
        Ok(Box::new(Collector::start(Options {
            target: setup.target,
            keys: setup.keys,
            draw_key: DrawKey::parse(&setup.draw_key).unwrap_or_default(),
            ..Options::default()
        })))
    }
}

impl Collecting for Collector {
    fn feed(&self) -> LiveFeed {
        Collector::feed(self)
    }

    fn warnings(&self) -> Vec<String> {
        Collector::warnings(self).to_vec()
    }

    fn pause(&self) {
        Collector::pause(self);
    }

    fn resume(&self) {
        Collector::resume(self);
    }

    fn set_drawing(&self, on: bool) {
        Collector::set_drawing(self, on);
    }

    fn stop(self: Box<Self>, clock: &CaptureClock) -> Collected {
        let collected = Collector::stop(*self, clock);
        Collected {
            events: collected.events,
            cursor: collected.cursor,
            windows: collected.windows,
        }
    }
}
