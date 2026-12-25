//! When a chime is due. Nothing that makes a sound is in here.
use std::time::{Duration, Instant};

/// After entering, or coming back, those who are told of were there already.
const SETTLING: Duration = Duration::from_secs(3);
/// The least between two chimes, so that many at once ring once.
const APART: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct Chimes {
    quiet_until: Option<Instant>,
    rang: Option<Instant>,
}
impl Chimes {
    /// When it last rang.
    #[cfg(test)]
    pub fn rang(&self) -> Option<Instant> {
        self.rang
    }

    /// We have just entered, or come back.
    pub fn settle(&mut self, now: Instant) {
        self.quiet_until = Some(now + SETTLING);
    }

    /// Whether to ring now. `somebody` if it is about somebody coming or going.
    pub fn may(&mut self, somebody: bool, now: Instant) -> bool {
        let settling = somebody && self.quiet_until.is_some_and(|until| now < until);
        let soon = self.rang.is_some_and(|at| now < at + APART);
        if settling || soon {
            return false;
        }
        self.rang = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_was_there_already_and_a_burst_ring_nobody_up() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut chimes = Chimes::default();
        chimes.settle(start);
        assert!(!chimes.may(true, after(2900)), "was there when we came");
        assert!(chimes.may(false, after(100)), "a message is news at once");
        assert!(chimes.may(true, after(3000)));
        let burst = (0..10).filter(|n| chimes.may(true, after(3000 + n * 100)));
        assert_eq!(burst.count(), 0);
        assert!(chimes.may(true, after(5000)));
        chimes.settle(after(60_000));
        assert!(!chimes.may(true, after(61_000)), "came back");
    }
}
