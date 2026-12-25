//! How many bits of video a way can carry, judged by whoever sends on it: a client for its
//! way to the server, the server for its way to each listener. See "Bit rate" in
//! `docs/framework.md`.
//!
//! The engine already holds back what a path does not take, and drops what grows old. So the
//! signs of too much are dropped messages and a round trip that rises and stays. Loss alone
//! is not one: on a noisy link the engine repairs it and keeps sending.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use velark_native::Stats;

/// Where a way starts, before anything is known about it.
const START: f64 = 1_000_000.0;
/// Extra round trip that counts as a queue, on top of a quarter of the shortest one.
const QUEUE: Duration = Duration::from_millis(60);
/// The least time between two cuts: the first one has to show before the next.
const HOLD: Duration = Duration::from_millis(1000);
/// Rise per second when all is quiet, and the least of it.
const GROWTH: f64 = 0.08;
const LEAST_GROWTH: f64 = 50_000.0;
/// How long the shortest round trip is remembered, in steps of a second.
const MEMORY: usize = 20;
/// Cuts for delay alone that changed nothing before the delay is taken to be the path.
const PATIENCE: u8 = 2;
/// How long after a cut a way still counts as full.
const FULL: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct Estimator {
    floor: f64,
    /// For one stream, and for all that share the way.
    ceiling: f64,
    most: f64,
    target: f64,
    /// The shortest round trip of each of the last seconds.
    shortest: VecDeque<(Instant, Duration)>,
    /// What was last seen of the counter of dropped messages, and whether it grew.
    dropped: u64,
    dropping: bool,
    updated: Option<Instant>,
    /// No cut and no rise before this.
    hold: Option<Instant>,
    delay_cuts: u8,
}
impl Estimator {
    pub fn new(floor: u64, ceiling: u64) -> Self {
        let floor = floor.min(ceiling) as f64;
        let ceiling = ceiling as f64;
        Self {
            floor,
            ceiling,
            most: ceiling,
            target: START.clamp(floor, ceiling),
            shortest: VecDeque::new(),
            dropped: 0,
            dropping: false,
            updated: None,
            hold: None,
            delay_cuts: 0,
        }
    }

    /// Bits a second.
    pub fn target(&self) -> f64 {
        self.target
    }

    /// How many streams share the way. Each may have the highest rate.
    pub fn shared_by(&mut self, streams: u32) {
        self.most = self.ceiling * f64::from(streams.max(1));
        self.target = self.target.min(self.most);
    }

    /// Whether it was too much lately. Until then a low target only means that nobody has
    /// tried more.
    pub fn full(&self, now: Instant) -> bool {
        self.hold.is_some_and(|until| now < until + FULL)
    }

    /// Learn from the counters of the session. `used` is what was sent over it, in bits a
    /// second, so that an idle way does not earn a rate that nobody has tried.
    pub fn update(&mut self, now: Instant, stats: &Stats, used: f64) {
        let dropped = stats.messages_dropped.saturating_sub(self.dropped);
        self.dropped = stats.messages_dropped;
        let Some(before) = self.updated.replace(now) else {
            return;
        };
        let passed = now.saturating_duration_since(before).as_secs_f64().min(1.0);
        let Some(rtt) = stats.smoothed_rtt else {
            return;
        };
        let base = self.base(now, rtt);
        let queue = rtt.saturating_sub(base);
        // One dropped message can be bad luck. Two, or drops twice in a row, are not.
        let drops = dropped >= 2 || (dropped > 0 && self.dropping);
        self.dropping = dropped > 0;
        let limit = QUEUE + base / 4;
        let delayed = queue > limit;
        if queue <= limit / 2 {
            self.delay_cuts = 0;
        }
        let held = self.hold.is_some_and(|until| now < until);
        if drops || delayed {
            if held {
                return;
            }
            if !drops {
                if self.delay_cuts >= PATIENCE {
                    // Cutting did not help, so this is how long the way is now.
                    self.shortest.clear();
                    self.shortest.push_back((now, rtt));
                    self.delay_cuts = 0;
                    return;
                }
                self.delay_cuts += 1;
            }
            // What the engine would send over this path in a second.
            let capacity = stats.congestion_window as f64 * 8.0 / rtt.as_secs_f64().max(1e-3);
            // Cut from what was really sent, not from a rate that nobody used. But an
            // application that sent little for another reason loses half at most.
            let from = if used > 0.0 {
                self.target.min(used.max(self.target / 2.0))
            } else {
                self.target
            };
            let to = (from * 0.85).min((capacity * 0.85).max(from * 0.6));
            self.target = to.clamp(self.floor, self.most);
            self.hold = Some(now + HOLD.max(rtt * 4));
        } else if !held && queue <= limit / 2 && used >= self.target / 2.0 {
            let rise = (self.target * GROWTH).max(LEAST_GROWTH) * passed;
            self.target = (self.target + rise).min(self.most);
        }
    }

    /// The shortest round trip of the last seconds, this one included.
    fn base(&mut self, now: Instant, rtt: Duration) -> Duration {
        match self.shortest.back_mut() {
            Some((since, least)) if now.saturating_duration_since(*since).as_secs() < 1 => {
                *least = (*least).min(rtt);
            }
            _ => self.shortest.push_back((now, rtt)),
        }
        while self.shortest.len() > MEMORY {
            self.shortest.pop_front();
        }
        self.shortest.iter().map(|s| s.1).min().unwrap_or(rtt)
    }
}

/// The rate to send one stream at, from what each listener can take of it.
///
/// The slowest fifth is left out, so that one bad listener does not spoil the picture of all.
/// With two there is no majority, so the slower one counts, but never below a quarter of the
/// faster one. One listener decides alone.
pub(crate) fn for_listeners(mut shares: Vec<f64>) -> Option<f64> {
    shares.sort_by(f64::total_cmp);
    match shares[..] {
        [] => None,
        [only] => Some(only),
        [slow, fast] => Some(slow.max(fast / 4.0)),
        _ => shares.get(shares.len().div_ceil(5)).copied(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Way {
        estimator: Estimator,
        now: Instant,
        stats: Stats,
    }
    impl Way {
        fn new() -> Self {
            let mut way = Self {
                estimator: Estimator::new(100_000, 4_000_000),
                now: Instant::now(),
                stats: Stats::default(),
            };
            way.stats.congestion_window = 1 << 20;
            way.stats.smoothed_rtt = Some(Duration::from_millis(40));
            way
        }
        /// Some seconds of samples, with so many drops in each, at this round trip.
        fn run(&mut self, seconds: u32, drops: u64, rtt: u64) -> f64 {
            for _ in 0..seconds * 4 {
                self.now += Duration::from_millis(250);
                self.stats.messages_dropped += drops;
                self.stats.smoothed_rtt = Some(Duration::from_millis(rtt));
                let used = self.estimator.target();
                self.estimator.update(self.now, &self.stats, used);
            }
            self.estimator.target()
        }
    }

    #[test]
    fn drops_cut_fast_and_quiet_raises_slowly_to_the_ceiling() {
        let mut way = Way::new();
        way.run(2, 0, 40);
        let before = way.estimator.target();
        let after = way.run(3, 3, 40);
        assert!(after < before * 0.7, "{after} of {before}");
        let soon = way.run(2, 0, 40);
        assert!(soon < after * 1.2, "{soon} of {after}");
        assert_eq!(way.run(100, 0, 40), 4_000_000.0);
    }

    #[test]
    fn no_way_falls_below_the_floor() {
        let mut way = Way::new();
        assert_eq!(way.run(60, 9, 500), 100_000.0);
    }

    #[test]
    fn a_queue_cuts_but_a_longer_path_is_soon_accepted() {
        let mut way = Way::new();
        way.run(10, 0, 40);
        let before = way.estimator.target();
        let during = way.run(3, 0, 300);
        assert!(during < before);
        // The delay stays, nothing drops: it is the path.
        let later = way.run(20, 0, 300);
        assert!(later > during, "{later} {during}");
        assert!(later > before * 0.5, "{later} {before}");
    }

    #[test]
    fn loss_without_drops_or_delay_is_not_congestion() {
        let mut way = Way::new();
        way.run(2, 0, 40);
        let before = way.estimator.target();
        way.stats.packets_lost = 1000;
        way.stats.packets_sent = 4000;
        assert!(way.run(5, 0, 40) > before);
    }

    #[test]
    fn an_unused_way_does_not_earn_a_higher_rate() {
        let mut way = Way::new();
        for i in 0..100 {
            way.now += Duration::from_millis(250);
            way.estimator.update(way.now, &way.stats, f64::from(i % 2));
        }
        assert_eq!(way.estimator.target(), START);
    }

    #[test]
    fn one_slow_listener_of_many_is_left_out_and_of_two_pulls_down_a_quarter_at_most() {
        assert_eq!(for_listeners(vec![]), None);
        assert_eq!(for_listeners(vec![5.0]), Some(5.0));
        assert_eq!(for_listeners(vec![100.0, 4000.0]), Some(1000.0));
        assert_eq!(for_listeners(vec![900.0, 1000.0]), Some(900.0));
        assert_eq!(for_listeners(vec![1000.0, 10.0, 1200.0]), Some(1000.0));
        assert_eq!(for_listeners(vec![9.0, 8.0, 1.0, 7.0, 6.0]), Some(6.0));
        // Two of ten are left out, the third counts.
        let ten = vec![1.0, 2.0, 3.0, 9.0, 9.0, 9.0, 9.0, 9.0, 9.0, 9.0];
        assert_eq!(for_listeners(ten), Some(3.0));
    }
}
