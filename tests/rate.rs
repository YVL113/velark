use std::time::{Duration, Instant};
use velark::{
    metrics::Path,
    queue::Pacer,
    rate::{Change::*, Controller, INTERVAL, Limits},
};

const LIMITS: Limits = Limits {
    floor: 10_000,
    ceiling: 200_000,
    queue_delay: Duration::from_millis(25),
};

/// Feeds one interval at a time with 1000-byte packets.
struct Feed {
    control: Controller,
    path: Path,
    now: Instant,
}
impl Feed {
    fn new(initial: u64) -> Self {
        let mut feed = Self {
            control: Controller::new(LIMITS, initial).unwrap(),
            path: Path {
                rtt: Duration::from_millis(40),
                ..Path::default()
            },
            now: Instant::now(),
        };
        assert_eq!(feed.control.observe(feed.path, feed.now), Held);
        feed
    }
    fn step(&mut self, rtt_ms: u64, sent: u64, lost: u64) -> velark::rate::Change {
        self.now += INTERVAL;
        self.path.rtt = Duration::from_millis(rtt_ms);
        self.path.sent_packets += sent;
        self.path.lost_packets += lost;
        self.path.udp_sent_bytes += sent * 1000;
        self.control.observe(self.path, self.now)
    }
    fn rate(&self) -> u64 {
        self.control.bytes_per_second()
    }
}

#[test]
fn configuration() {
    assert!(Controller::new(LIMITS, 9_999).is_none());
    assert!(Controller::new(LIMITS, 200_001).is_none());
    assert!(Controller::new(Limits { floor: 0, ..LIMITS }, 10_000).is_none());
    let instant = Limits {
        queue_delay: Duration::ZERO,
        ..LIMITS
    };
    assert!(Controller::new(instant, 10_000).is_none());
}

#[test]
fn a_clear_path_raises_the_rate_to_the_ceiling() {
    let mut f = Feed::new(190_000);
    assert_eq!(f.step(40, 20, 0), Raised);
    for _ in 0..20 {
        f.step(40, 20, 0);
    }
    assert_eq!(f.rate(), LIMITS.ceiling);
    assert_eq!(f.step(40, 20, 0), Held);
}

#[test]
fn an_unused_rate_does_not_grow() {
    let mut f = Feed::new(100_000);
    for _ in 0..50 {
        assert_eq!(f.step(40, 1, 0), Held);
    }
}

#[test]
fn a_growing_queue_cuts_the_rate_once_per_settling_time() {
    let mut f = Feed::new(100_000);
    // Twice the 65 ms that the baseline and the target allow.
    assert_eq!(f.step(130, 20, 0), Lowered);
    assert_eq!(f.rate(), 50_000);
    assert_eq!(f.step(140, 20, 0), Held);
    assert_eq!(f.step(150, 20, 0), Lowered);
    assert!(f.rate() < 50_000);
}

#[test]
fn a_draining_queue_is_left_alone() {
    let mut f = Feed::new(100_000);
    f.step(200, 20, 0);
    let rate = f.rate();
    for rtt in [190, 180, 170, 160, 150] {
        assert_eq!(f.step(rtt, 20, 0), Held);
    }
    assert_eq!(f.rate(), rate);
}

#[test]
fn loss_stops_growth_before_it_cuts() {
    let mut f = Feed::new(100_000);
    assert_eq!(f.step(40, 20, 1), Held);
    assert_eq!(f.step(40, 20, 4), Lowered);
    assert_eq!(f.rate(), 85_000);
}

#[test]
fn a_few_packets_do_not_count_as_loss() {
    let mut f = Feed::new(20_000);
    for _ in 0..19 {
        assert_ne!(f.step(40, 1, 1), Lowered);
    }
    // Twenty are enough, however long they took.
    assert_eq!(f.step(40, 1, 1), Lowered);
}

/// Ten packets a second never make up a full count within one second.
#[test]
fn loss_of_a_slow_stream_counts_too() {
    let mut f = Feed::new(15_000);
    for i in 0..100 {
        let change = f.step(40, 1, u64::from(i % 3 == 2));
        assert!(i < 20 || change != Raised, "step {i}");
    }
    assert_eq!(f.rate(), LIMITS.floor);
}

#[test]
fn the_floor_holds() {
    let mut f = Feed::new(100_000);
    for _ in 0..100 {
        f.step(40, 20, 20);
    }
    assert_eq!(f.rate(), LIMITS.floor);
    assert_eq!(f.step(40, 20, 0), Raised);
}

#[test]
fn a_longer_route_becomes_the_new_baseline() {
    let mut f = Feed::new(100_000);
    for _ in 0..250 {
        f.step(90, 200, 0);
    }
    let settled = f.rate();
    for _ in 0..20 {
        f.step(90, 200, 0);
    }
    assert!(f.rate() > settled);
}

#[test]
fn restarted_counters_and_a_repeated_instant_are_harmless() {
    let mut f = Feed::new(100_000);
    f.step(40, 20, 0);
    let rate = f.rate();
    f.path.sent_packets = 0;
    f.path.udp_sent_bytes = 0;
    assert_eq!(f.step(500, 1, 0), Held);
    let again = f.control.observe(f.path, f.now);
    assert_eq!((again, f.rate()), (Held, rate));
}

#[test]
fn pacer_keeps_earned_credit_when_its_rate_changes() {
    let n = Instant::now();
    let second = Duration::from_secs(1);
    let mut p = Pacer::new(10, 100, n).unwrap();
    assert!(p.allow(100, n));
    // One second at the old rate and one at the new.
    assert!(p.set_rate(20, n + second));
    assert!(!p.allow(31, n + second * 2));
    assert!(p.allow(30, n + second * 2));
    assert!(!p.set_rate(0, n + second * 2));
    assert_eq!(p.wait_for(20, n + second * 2), Some(second));
}
