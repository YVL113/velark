//! Finds the largest datagram a path carries, in the manner of RFC 8899.
//!
//! Probes are padded packets that carry nothing of value and stay outside congestion
//! control, so a path that refuses them costs one small packet's worth of nothing.
use crate::{
    time::{Duration, Instant},
    wire::{Ack, BASE_DATAGRAM},
};

/// Stop searching when the answer is known this closely.
const CLOSE_ENOUGH: usize = 32;
const TRIES: u8 = 3;
/// Paths change, so look again after this long.
const AGAIN: Duration = Duration::from_secs(600);
/// The same after larger datagrams stopped getting through.
const AFTER_TROUBLE: Duration = Duration::from_secs(60);
const LEAST_WAIT: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
struct Probe {
    pn: u64,
    size: usize,
    at: Instant,
}
pub(crate) struct Search {
    /// Never exceed this.
    most: usize,
    /// Works.
    proven: usize,
    /// Does not work, or is not allowed.
    refused: usize,
    tries: u8,
    under_way: Option<Probe>,
    /// Those given up on. A queue that has just filled can delay their answers beyond what
    /// the round trip let us expect, and a late answer proves as much as any.
    given_up: [Option<Probe>; TRIES as usize],
    /// Do not probe before.
    rest_until: Instant,
}
impl Search {
    pub fn new(most: usize, now: Instant) -> Self {
        Self {
            most,
            proven: BASE_DATAGRAM,
            refused: most + 1,
            tries: 0,
            under_way: None,
            given_up: [None; TRIES as usize],
            rest_until: now,
        }
    }
    pub fn allow(&mut self, most: usize) {
        if most > self.most {
            self.most = most;
            self.refused = most + 1;
        }
    }
    pub fn size(&self) -> usize {
        self.proven
    }
    /// The path is another one, or drops what it used to carry.
    pub fn restart(&mut self, now: Instant, trouble: bool) {
        let rest = if trouble {
            AFTER_TROUBLE
        } else {
            Duration::ZERO
        };
        *self = Self::new(self.most, now + rest);
    }
    /// Size of a probe to send now. `heard` is when the last packet arrived.
    #[inline]
    pub fn next(&mut self, now: Instant, rtt: Duration, heard: Instant) -> Option<usize> {
        if self.most == BASE_DATAGRAM || now < self.rest_until {
            return None;
        }
        if let Some(p) = &self.under_way {
            // Silence in general says nothing about size.
            let wait = (rtt * 4).max(LEAST_WAIT);
            if now.saturating_duration_since(p.at) < wait || heard <= p.at + rtt {
                return None;
            }
            let size = p.size;
            self.given_up.rotate_right(1);
            self.given_up[0] = self.under_way.take();
            self.tries += 1;
            if self.tries >= TRIES {
                self.tries = 0;
                self.refused = size;
            }
        }
        // The largest allowed size is the usual answer, so try it first.
        let size = if self.refused > self.most {
            self.most
        } else {
            (self.proven + self.refused) / 2
        };
        if self.proven == self.most || self.refused - self.proven <= CLOSE_ENOUGH {
            self.rest_until = now + AGAIN;
            self.refused = self.most + 1;
            return None;
        }
        Some(size)
    }
    pub fn sent(&mut self, now: Instant, pn: u64, size: usize) {
        self.under_way = Some(Probe { pn, size, at: now });
    }
    #[inline]
    pub fn on_ack(&mut self, ack: &Ack) {
        if let Some(p) = &self.under_way
            && ack.covers(p.pn)
        {
            self.proven = p.size;
            self.tries = 0;
            self.under_way = None;
            self.given_up = Default::default();
        } else if self.given_up[0].is_some() {
            self.on_late_ack(ack);
        }
    }
    #[cold]
    fn on_late_ack(&mut self, ack: &Ack) {
        let answered = |p: &&Probe| ack.covers(p.pn);
        let sizes = self.given_up.iter().flatten().filter(answered);
        let Some(size) = sizes.map(|p| p.size).max().filter(|s| *s > self.proven) else {
            return;
        };
        self.proven = size;
        self.tries = 0;
        if self.refused <= size {
            self.refused = self.most + 1;
        }
        self.given_up = Default::default();
        // The one under way may ask for less than is known now.
        self.under_way.take_if(|p| p.size <= size);
    }
}

/// Tells a path that stopped carrying larger datagrams from one that loses some of all
/// sizes. A burst of loss takes neighbors of any size together. But if the size is the
/// reason, then smaller packets arrive from in between the larger ones that get lost.
#[derive(Default)]
pub(crate) struct Doubt {
    /// A larger packet at or after `from` got lost.
    lost: bool,
    /// Rounds in which larger packets were lost and a smaller one sent after them arrived,
    /// but no larger one. Packets before `from` belong to an earlier round.
    rounds: u8,
    from: u64,
    /// The same for packets that are no longer tracked: a larger one got lost, and then a
    /// smaller one arrived.
    gone: bool,
    passed: bool,
}
impl Doubt {
    const ROUNDS: u8 = 3;

    fn begin(&mut self, from: u64) {
        (self.lost, self.gone, self.passed, self.from) = (false, false, false, from);
    }
    /// A larger packet was acknowledged.
    #[inline]
    pub fn arrived(&mut self, pn: u64) {
        self.begin(self.from.max(pn + 1));
        self.rounds = 0;
    }
    /// A larger packet was lost.
    #[inline]
    pub fn lost(&mut self, pn: u64) {
        self.lost |= pn >= self.from;
    }
    /// Whether anything calls for `examine`.
    #[inline]
    pub fn any(&self) -> bool {
        self.lost
    }
    /// A settled packet will not be tracked any longer. They come in sending order.
    #[inline]
    pub fn forget(&mut self, pn: u64, large: bool, lost: bool) {
        if self.lost && pn >= self.from {
            self.passed |= self.gone && !large && !lost;
            self.gone |= large && lost;
        }
    }
    /// Look at the other settled packets in sending order: number, whether larger, whether lost.
    /// The next round begins with `next_pn`.
    #[cold]
    pub fn examine(&mut self, next_pn: u64, settled: impl Iterator<Item = (u64, bool, bool)>) {
        let mut pending = self.gone;
        // A small one that arrived settles it.
        let passed = self.passed.then_some((next_pn, false, false));
        for (pn, large, lost) in passed.into_iter().chain(settled) {
            if pn < self.from {
                continue;
            }
            if large && lost {
                pending = true;
            } else if pending && !large && !lost {
                self.rounds = self.rounds.saturating_add(1);
                self.begin(next_pn);
                return;
            }
        }
    }
    pub fn certain(&self) -> bool {
        self.rounds >= Self::ROUNDS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ACK_WORDS;

    /// Search until it rests, on a path that carries datagrams up to `limit`.
    fn find(s: &mut Search, now: &mut Instant, limit: usize) -> usize {
        let rtt = Duration::from_millis(20);
        for pn in 0..1000 {
            *now += Duration::from_millis(100);
            if let Some(size) = s.next(*now, rtt, *now) {
                assert!(size > s.size(), "{size} is known to work");
                s.sent(*now, pn, size);
                if size <= limit {
                    s.on_ack(&Ack {
                        largest: pn as u32,
                        short: false,
                        delay_us: 0,
                        arrived: None,
                        words: [1; ACK_WORDS],
                        len: 1,
                    });
                }
            }
        }
        s.size()
    }

    #[test]
    fn finds_what_the_path_carries() {
        for (most, limit) in [(1452, 1500), (1452, 1412), (8952, 1452), (8952, 1200)] {
            let mut now = Instant::now();
            let mut s = Search::new(most, now);
            let best = most.min(limit);
            let found = find(&mut s, &mut now, limit);
            assert!((best.saturating_sub(CLOSE_ENOUGH)..=best).contains(&found));
            // The path carries less all of a sudden, and more a minute later.
            s.restart(now, true);
            assert_eq!(s.size(), BASE_DATAGRAM);
            assert_eq!(s.next(now, Duration::ZERO, now), None);
            now += AFTER_TROUBLE;
            assert_eq!(find(&mut s, &mut now, limit), found);
        }
    }

    /// A download fills a queue, and the answers take ten times as long as they did.
    #[test]
    fn a_late_answer_counts() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let rtt = Duration::from_millis(20);
        let ack = |pn: u32| Ack {
            largest: pn,
            short: false,
            delay_us: 0,
            arrived: None,
            words: [1; ACK_WORDS],
            len: 1,
        };
        for late in 1..=3 {
            let mut s = Search::new(1452, start);
            for n in 0..late {
                let now = at(100 * n);
                assert_eq!(s.next(now, rtt, now), Some(1452));
                s.sent(now, n, 1452);
            }
            // Given up on the last one as well: a smaller one is on its way.
            let now = at(100 * late);
            let size = s.next(now, rtt, now).unwrap();
            s.sent(now, late, size);
            assert_eq!(size < 1452, late == 3);
            s.on_ack(&ack(0));
            assert_eq!(s.size(), 1452, "after {late}");
            // And nothing takes it back.
            s.on_ack(&ack(late as u32));
            assert_eq!(s.size(), 1452);
            assert_eq!(s.next(at(100 * late + 500), rtt, now), None);
        }
    }

    #[test]
    fn silence_is_not_a_verdict() {
        let start = Instant::now();
        let mut s = Search::new(1452, start);
        let (rtt, mut now) = (Duration::from_millis(20), start);
        assert_eq!(s.next(now, rtt, now), Some(1452));
        s.sent(now, 7, 1452);
        for _ in 0..100 {
            now += Duration::from_millis(100);
            assert_eq!(s.next(now, rtt, start), None);
        }
        assert_eq!(s.next(now, rtt, now), Some(1452));
    }
}
