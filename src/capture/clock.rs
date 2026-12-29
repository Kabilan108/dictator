//! Capture time: milliseconds since the first recorded frame, with paused
//! spans removed.

use super::model::Pause;

/// `CLOCK_MONOTONIC` in nanoseconds, the clock every source reports.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec and CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

/// Converts monotonic timestamps to capture time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureClock {
    start_ns: u64,
    pauses: Vec<(u64, Option<u64>)>,
}

impl CaptureClock {
    pub fn new(start_ns: u64) -> Self {
        Self {
            start_ns,
            pauses: Vec::new(),
        }
    }

    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    pub fn is_paused(&self) -> bool {
        matches!(self.pauses.last(), Some((_, None)))
    }

    pub fn pause(&mut self, at_ns: u64) {
        if !self.is_paused() {
            self.pauses.push((at_ns.max(self.start_ns), None));
        }
    }

    pub fn resume(&mut self, at_ns: u64) {
        if let Some((from, until @ None)) = self.pauses.last_mut() {
            *until = Some(at_ns.max(*from));
        }
    }

    /// Capture time in nanoseconds, or `None` before the start or in a pause.
    pub fn at_ns(&self, monotonic_ns: u64) -> Option<u64> {
        let since = monotonic_ns.checked_sub(self.start_ns)?;
        let mut removed = 0;
        for &(from, until) in &self.pauses {
            if monotonic_ns < from {
                break;
            }
            match until {
                Some(until) if monotonic_ns >= until => removed += until - from,
                _ => return None,
            }
        }
        Some(since - removed)
    }

    /// Capture time in milliseconds, or `None` before the start or in a pause.
    pub fn at_ms(&self, monotonic_ns: u64) -> Option<u64> {
        self.at_ns(monotonic_ns).map(|ns| ns / 1_000_000)
    }

    /// The pauses that ended.
    pub fn pauses(&self) -> Vec<Pause> {
        let mut removed = 0;
        let ended = self
            .pauses
            .iter()
            .filter_map(|&(from, until)| Some((from, until? - from)));
        ended
            .map(|(from, lasted_ns)| {
                let t = (from - self.start_ns - removed) / 1_000_000;
                removed += lasted_ns;
                Pause {
                    t,
                    lasted_ms: lasted_ns / 1_000_000,
                }
            })
            .collect()
    }

    /// Time recorded up to `now_ns`; stands still during a pause.
    pub fn elapsed_ms(&self, now_ns: u64) -> u64 {
        self.elapsed_ns(now_ns) / 1_000_000
    }

    /// The same in nanoseconds.
    pub fn elapsed_ns(&self, now_ns: u64) -> u64 {
        let until = match self.pauses.last() {
            Some(&(from, None)) => from.min(now_ns),
            _ => now_ns,
        };
        let removed: u64 = self
            .pauses
            .iter()
            .filter_map(|&(from, to)| Some(to?.min(until).saturating_sub(from)))
            .sum();
        until.saturating_sub(self.start_ns).saturating_sub(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn pauses_are_cut_out_of_capture_time() {
        let mut clock = CaptureClock::new(1_000 * MS);
        clock.pause(1_500 * MS);
        assert_eq!(clock.at_ms(900 * MS), None);
        assert_eq!(clock.at_ms(1_400 * MS), Some(400));
        assert_eq!(clock.at_ms(1_600 * MS), None);
        assert_eq!(clock.elapsed_ms(1_900 * MS), 500);
        clock.resume(2_000 * MS);
        assert_eq!(clock.at_ms(1_600 * MS), None);
        assert_eq!(clock.at_ms(2_000 * MS), Some(500));
        assert_eq!(clock.at_ms(2_250 * MS), Some(750));
        assert_eq!(clock.elapsed_ms(2_250 * MS), 750);
    }

    #[test]
    fn ended_pauses_are_told_in_capture_time() {
        let mut clock = CaptureClock::new(1_000 * MS);
        clock.pause(1_500 * MS);
        clock.resume(2_500 * MS);
        clock.pause(2_800 * MS);
        clock.resume(2_900 * MS);
        clock.pause(3_000 * MS);
        let pauses = [(500, 1_000), (800, 100)].map(|(t, lasted_ms)| Pause { t, lasted_ms });
        assert_eq!(clock.pauses(), pauses);
    }

    #[test]
    fn repeated_pause_and_resume_change_nothing() {
        let mut clock = CaptureClock::new(0);
        clock.resume(5 * MS);
        clock.pause(10 * MS);
        clock.pause(20 * MS);
        clock.resume(30 * MS);
        clock.resume(40 * MS);
        assert_eq!(clock.at_ms(50 * MS), Some(30));
    }
}
