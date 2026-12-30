//! The real input collector behind the service's [`Input`].

use super::ports::{Collected, Collecting, Input, InputSetup};
use crate::capture::clock::CaptureClock;
use crate::capture::input::{Collector, Cutoff, DrawKey, LiveFeed, Options, Readable};
use crate::capture::protocol::KeyDisplay;

/// Reads the session's pointer, keyboards and windows.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionInput;

impl Input for SessionInput {
    fn start(&self, setup: InputSetup) -> Result<Box<dyn Collecting>, String> {
        Ok(Box::new(Collector::start(options(setup))))
    }
}

pub(super) fn options(setup: InputSetup) -> Options {
    Options {
        target: setup.target,
        keys: setup.keys,
        draw_key: DrawKey::parse(&setup.draw_key).unwrap_or_default(),
        paused: true,
    }
}

fn kept(collected: crate::capture::input::Collected) -> Collected {
    Collected {
        events: collected.events,
        cursor: collected.cursor,
        windows: collected.windows,
    }
}

impl Collecting for Collector {
    fn feed(&self) -> LiveFeed {
        Collector::feed(self)
    }

    fn warnings(&self) -> Vec<String> {
        Collector::warnings(self)
    }

    fn cutoff(&self) -> Cutoff {
        Collector::cutoff(self)
    }

    fn pause_at(&self, at_ns: u64) {
        Collector::pause_at(self, at_ns);
    }

    fn resume(&self) -> bool {
        Collector::resume(self)
    }

    fn set_drawing(&self, on: bool) {
        Collector::set_drawing(self, on);
    }

    fn set_pointer_taken(&self, taken: bool) {
        Collector::set_pointer_taken(self, taken);
    }

    fn show_keys(&self, keys: KeyDisplay) {
        Collector::show_keys(self, keys);
    }

    fn readable(&self) -> Readable {
        Collector::readable(self)
    }

    fn so_far(&self, clock: &CaptureClock) -> Collected {
        kept(Collector::so_far(self, clock))
    }

    fn stop(self: Box<Self>, clock: &CaptureClock) -> Collected {
        kept(Collector::stop(*self, clock))
    }
}
