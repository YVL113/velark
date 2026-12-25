//! Whether what the microphone hears may be sent: mute and push to talk. No device and no
//! network in it, so that every way of pressing and losing a key can be tried.
use std::time::{Duration, Instant};

/// How long a held key counts without being said again. A release that gets lost, or a
/// program that hangs, leaves the microphone closed and not open.
pub(crate) const LEASE: Duration = Duration::from_millis(500);
/// Still sent after the key is let go, so that the last word is whole.
pub(crate) const TAIL: Duration = Duration::from_millis(200);

pub(crate) struct Switch {
    /// Push to talk: closed unless held.
    push: bool,
    muted: bool,
    /// Nothing recorded before this is ever sent.
    since: Instant,
    /// Until when the key counts as held.
    until: Instant,
}
impl Switch {
    pub fn new(push: bool, now: Instant) -> Self {
        Self {
            push,
            muted: false,
            since: now,
            until: now,
        }
    }
    pub fn muted(&self) -> bool {
        self.muted
    }
    /// Mute wins over a held key.
    pub fn toggle_mute(&mut self, now: Instant) {
        self.muted = !self.muted;
        self.since = now;
    }
    /// The key is down. To be said again within `LEASE` for as long as it is.
    pub fn hold(&mut self, now: Instant) {
        if self.push && self.until <= now {
            self.since = now;
        }
        self.until = now + LEASE;
    }
    pub fn release(&mut self, now: Instant) {
        self.until = self.until.min(now + TAIL);
    }
    /// Whether a frame that was complete at `at` may be sent.
    pub fn lets_through(&self, at: Instant) -> bool {
        !self.muted && at >= self.since && (!self.push || at < self.until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn without_push_to_talk_everything_goes_until_muted() {
        let start = Instant::now();
        let mut switch = Switch::new(false, start);
        assert!(switch.lets_through(ms(start, 10_000)));
        switch.release(ms(start, 1));
        assert!(switch.lets_through(ms(start, 10_000)));
        switch.toggle_mute(ms(start, 20));
        assert!(switch.muted() && !switch.lets_through(ms(start, 30)));
        switch.toggle_mute(ms(start, 100));
        assert!(switch.lets_through(ms(start, 101)));
        assert!(!switch.lets_through(ms(start, 90)), "recorded while muted");
    }

    #[test]
    fn a_key_opens_and_letting_go_closes_after_the_last_word() {
        let start = Instant::now();
        let mut switch = Switch::new(true, start);
        assert!(!switch.lets_through(ms(start, 1)), "open unasked");
        switch.hold(ms(start, 1000));
        assert!(
            !switch.lets_through(ms(start, 990)),
            "from before the press"
        );
        assert!(switch.lets_through(ms(start, 1010)));
        switch.hold(ms(start, 1100));
        switch.release(ms(start, 1150));
        assert!(switch.lets_through(ms(start, 1340)));
        assert!(!switch.lets_through(ms(start, 1350)));
        // Saying it again does not bring back what was recorded in between.
        switch.hold(ms(start, 3000));
        assert!(!switch.lets_through(ms(start, 2000)));
    }

    #[test]
    fn a_release_that_is_lost_closes_it_by_itself() {
        let start = Instant::now();
        let mut switch = Switch::new(true, start);
        switch.hold(start);
        assert!(switch.lets_through(ms(start, 499)));
        assert!(!switch.lets_through(ms(start, 500)));
    }

    #[test]
    fn letting_go_of_what_is_not_held_opens_nothing() {
        let start = Instant::now();
        let mut switch = Switch::new(true, start);
        switch.release(ms(start, 100));
        assert!(!switch.lets_through(ms(start, 100)));
        assert!(!switch.lets_through(ms(start, 150)));
    }

    #[test]
    fn mute_wins_over_a_held_key() {
        let start = Instant::now();
        let mut switch = Switch::new(true, start);
        switch.hold(start);
        switch.toggle_mute(ms(start, 10));
        switch.hold(ms(start, 20));
        assert!(!switch.lets_through(ms(start, 30)));
        switch.toggle_mute(ms(start, 40));
        assert!(switch.lets_through(ms(start, 50)), "still held");
        switch.release(ms(start, 60));
        switch.toggle_mute(ms(start, 70));
        switch.toggle_mute(ms(start, 500));
        assert!(!switch.lets_through(ms(start, 510)));
    }
}
