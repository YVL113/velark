//! Deterministic sender behind a link that loses capacity and gets it back.
//! No sockets, threads or wall-clock sleeps.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use velark::{
    metrics::Path,
    profile::Profile,
    queue::Pacer,
    rate::{Controller, Limits},
};

const LENGTH: Duration = Duration::from_secs(60);
const STEP: Duration = Duration::from_millis(5);
const PROPAGATION: Duration = Duration::from_millis(20);
const PACKET: u32 = 1006;
const LINK_QUEUE: u128 = 48_000;
const START: u64 = 300_000;

fn capacity(at: Duration) -> u64 {
    if (15..35).contains(&at.as_secs()) {
        120_000
    } else {
        400_000
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Stats {
    offered: usize,
    link_drop: usize,
    late: usize,
    useful: usize,
    /// At 14, 34 and 59 seconds, the end of each phase.
    rates: Vec<u64>,
}

fn run(adaptive: bool) -> Stats {
    let origin = Instant::now();
    let mut stats = Stats::default();
    let mut path = Path {
        rtt: PROPAGATION * 2,
        ..Path::default()
    };
    let limits = Limits {
        floor: 30_000,
        ceiling: 600_000,
        queue_delay: Duration::from_millis(25),
    };
    let mut control = Controller::new(limits, START).expect("valid limits");
    let mut pacer = Pacer::for_datagrams(START, 4096, origin).expect("valid pacer");
    // When the sender learns the fate of a packet, and its round trip unless lost.
    let mut reports: VecDeque<(Duration, Option<Duration>)> = VecDeque::new();
    let mut link_free = Duration::ZERO;
    let mut at = Duration::ZERO;

    while at < LENGTH {
        while let Some(&(_, rtt)) = reports.front().filter(|(due, _)| *due <= at) {
            match rtt {
                Some(rtt) => path.rtt = (path.rtt * 7 + rtt) / 8,
                None => path.lost_packets += 1,
            }
            reports.pop_front();
        }
        let now = origin + at;
        if adaptive {
            control.observe(path, now);
            pacer.set_rate(control.bytes_per_second(), now);
        }
        while pacer.allow(PACKET, now) {
            stats.offered += 1;
            path.sent_packets += 1;
            path.udp_sent_bytes += u64::from(PACKET);
            let start = link_free.max(at);
            let wait = start - at;
            if wait.as_nanos() * u128::from(capacity(at)) > LINK_QUEUE * 1_000_000_000 {
                stats.link_drop += 1;
                reports.push_back((start + PROPAGATION * 2, None));
                continue;
            }
            let service = u64::from(PACKET) * 1_000_000_000 / capacity(at);
            link_free = start + Duration::from_nanos(service);
            let delay = link_free - at + PROPAGATION;
            if delay < Profile::VIDEO.lifetime {
                stats.useful += 1;
            } else {
                stats.late += 1;
            }
            reports.push_back((link_free + PROPAGATION * 2, Some(delay + PROPAGATION)));
        }
        if [14, 34, 59].map(Duration::from_secs).contains(&at) {
            stats.rates.push(if adaptive {
                control.bytes_per_second()
            } else {
                START
            });
        }
        at += STEP;
    }
    stats
}

fn main() {
    println!("policy,offered,link_drop,late,useful,rate_before,rate_reduced,rate_after");
    for (name, adaptive) in [("fixed", false), ("adaptive", true)] {
        let s = run(adaptive);
        println!(
            "{name},{},{},{},{},{},{},{}",
            s.offered, s.link_drop, s.late, s.useful, s.rates[0], s.rates[1], s.rates[2]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_packet_has_one_outcome() {
        for adaptive in [false, true] {
            let s = run(adaptive);
            assert_eq!(s.link_drop + s.late + s.useful, s.offered);
            assert_eq!(s, run(adaptive));
        }
    }

    /// Update docs/adaptive.md along with these.
    #[test]
    fn documented_results() {
        let fixed = Stats {
            offered: 17895,
            link_drop: 3615,
            late: 2497,
            useful: 11783,
            rates: vec![START; 3],
        };
        let adaptive = Stats {
            offered: 15612,
            link_drop: 18,
            late: 143,
            useful: 15451,
            rates: vec![405_704, 114_366, 373_722],
        };
        assert_eq!((run(false), run(true)), (fixed, adaptive));
    }

    #[test]
    fn adapting_delivers_more_in_time() {
        let (fixed, adaptive) = (run(false), run(true));
        assert!(adaptive.useful > fixed.useful);
        assert!((adaptive.late + adaptive.link_drop) * 10 < fixed.late + fixed.link_drop);
    }

    #[test]
    fn the_rate_follows_the_link_down_and_back_up() {
        let rates = run(true).rates;
        assert!((300_000..480_000).contains(&rates[0]), "{rates:?}");
        assert!((60_000..144_000).contains(&rates[1]), "{rates:?}");
        assert!((300_000..480_000).contains(&rates[2]), "{rates:?}");
    }
}
