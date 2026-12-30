//! Whether the toolbar's surface is on screen. It can fail to come up, and it
//! can go without being asked to: the compositor closes it, or its output is
//! unplugged. Without it the user has no way to stop, so it is asked for again,
//! a few times and then only when something has changed.

/// How often it is asked for in a row after the first time.
const TRIES: u8 = 3;
/// How much longer each try waits than the one before, in seconds.
const PATIENCE: f64 = 0.5;
/// One that stayed this long worked, so losing it begins a new row.
const HELD: f64 = 10.0;

#[derive(Debug, Default)]
pub(super) struct Raised {
    /// Counts the times it was asked for, so news of an earlier one is not
    /// taken for this one's.
    asks: u64,
    /// Since when it is on screen.
    seen: Option<f64>,
    tries: u8,
    again: Option<f64>,
    given_up: bool,
}

impl Raised {
    pub(super) fn ask(&mut self) {
        self.asks += 1;
        self.seen = None;
        self.again = None;
    }

    pub(super) fn asks(&self) -> u64 {
        self.asks
    }

    pub(super) fn seen(&mut self, ask: u64, now: f64) {
        if ask == self.asks {
            self.seen.get_or_insert(now);
        }
    }

    pub(super) fn since(&self) -> Option<f64> {
        self.seen
    }

    /// It is not on screen, or not any more. Says whether that is the end of
    /// it for now.
    pub(super) fn lost(&mut self, ask: u64, now: f64) -> bool {
        if ask != self.asks || self.again.is_some() || self.given_up {
            return false;
        }
        if self.seen.take().is_some_and(|since| now >= since + HELD) {
            self.tries = 0;
        }
        self.given_up = self.tries >= TRIES;
        if !self.given_up {
            self.again = Some(now + PATIENCE * f64::from(self.tries));
            self.tries += 1;
        }
        self.given_up
    }

    /// Something is different, so one that was given up on may work now.
    pub(super) fn hope(&mut self, now: f64) {
        if std::mem::take(&mut self.given_up) {
            self.tries = 0;
            self.again = Some(now);
        }
    }

    /// When to ask for it again.
    pub(super) fn again(&self) -> Option<f64> {
        self.again
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_asked_for_a_few_times_and_then_only_with_new_hope() {
        let mut raised = Raised::default();
        let mut waits = Vec::new();
        raised.ask();
        let mut now = 100.0;
        while !raised.lost(raised.asks(), now) {
            let again = raised.again().unwrap();
            waits.push(again - now);
            now = again;
            raised.ask();
        }
        assert_eq!(waits, [0.0, 0.5, 1.0]);
        assert!(raised.again().is_none() && !raised.lost(raised.asks(), now));
        raised.hope(200.0);
        assert_eq!(raised.again(), Some(200.0));
    }

    /// One that comes up and is closed at once, over and over, is no better.
    #[test]
    fn only_one_that_stayed_begins_a_new_row() {
        let mut raised = Raised::default();
        for (stays, ends) in [(0.1, true), (HELD, false)] {
            let mut now = 0.0;
            raised = Raised::default();
            let mut ended = false;
            for _ in 0..12 {
                raised.ask();
                raised.seen(raised.asks(), now);
                now += stays;
                ended |= raised.lost(raised.asks(), now);
                now = raised.again().unwrap_or(now);
            }
            assert_eq!(ended, ends, "{stays}");
        }
        assert!(raised.since().is_none());
    }

    #[test]
    fn news_of_an_earlier_one_says_nothing_of_this_one() {
        let mut raised = Raised::default();
        raised.ask();
        let first = raised.asks();
        raised.ask();
        raised.seen(first, 1.0);
        assert!(raised.since().is_none());
        raised.seen(raised.asks(), 2.0);
        raised.lost(first, 3.0);
        assert_eq!((raised.since(), raised.again()), (Some(2.0), None));
    }
}
