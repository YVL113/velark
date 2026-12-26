//! Two independent LANs. Mappings last for the whole attempt.
use crate::{Candidate, DEADLINE, Mirror, Outcome, Pair, Punch, Side, Transmit};
use std::{net::SocketAddr, time::Duration};

const ZERO: Duration = Duration::ZERO;
const KEY: [u8; 32] = [7; 32];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Depends {
    Neither,
    Address,
    Endpoint,
}
use Depends::*;

impl Depends {
    fn matches(self, a: SocketAddr, b: SocketAddr) -> bool {
        match self {
            Neither => true,
            Address => a.ip() == b.ip(),
            Endpoint => a == b,
        }
    }
}

struct Router {
    mapping: Depends,
    filter: Depends,
    candidate: Candidate,
    public: SocketAddr,
    // Each external port records where this socket has sent from that port.
    ports: Vec<Vec<SocketAddr>>,
}

impl Router {
    fn new(id: u8, mode: (Depends, Depends), open: bool) -> Self {
        let public = ([192, 0, 2, id], 4000).into();
        let private = ([10, id, 0, 1], 3000).into();
        let mut r = Self {
            mapping: mode.0,
            public,
            filter: mode.1,
            candidate: Candidate {
                local: if open { public } else { private },
                public: None,
            },
            ports: vec![],
        };
        let server = ([203, 0, 113, 1], 7000).into();
        let mirror = Mirror::new([3; 32]);
        let observed = r.send(server);
        let query = mirror.issue(ZERO, observed).unwrap();
        let answer = mirror.receive(ZERO, r.send(server), &query).unwrap();
        assert!(r.accepts(observed, server));
        r.candidate.public = Mirror::observed(&query, &answer);
        assert_eq!(r.candidate.public, Some(public));
        r
    }

    fn send(&mut self, to: SocketAddr) -> SocketAddr {
        let index = self
            .ports
            .iter()
            .position(|sent| self.mapping.matches(sent[0], to))
            .unwrap_or(self.ports.len());
        if index == self.ports.len() {
            self.ports.push(vec![]);
        }
        if !self.ports[index].contains(&to) {
            self.ports[index].push(to);
        }
        SocketAddr::new(self.public.ip(), self.public.port() + index as u16)
    }

    fn accepts(&self, to: SocketAddr, from: SocketAddr) -> bool {
        to.ip() == self.public.ip()
            && self
                .ports
                .get(usize::from(to.port().wrapping_sub(self.public.port())))
                .is_some_and(|sent| sent.iter().any(|&a| self.filter.matches(a, from)))
    }
}

#[derive(Default)]
struct Link {
    dice: u64,
    flight: Vec<(u64, usize, SocketAddr, Transmit)>,
}

impl Link {
    fn roll(&mut self) -> u64 {
        self.dice ^= self.dice << 13;
        self.dice ^= self.dice >> 7;
        self.dice ^= self.dice << 17;
        self.dice
    }

    fn post(&mut self, routers: &mut [Router; 2], step: u64, i: usize, tx: Transmit) {
        assert_eq!(tx.local, routers[i].candidate.local);
        // Private addresses on different LANs cannot reach each other.
        if tx.to == routers[1 - i].candidate.local && Some(tx.to) != routers[1 - i].candidate.public
        {
            return;
        }
        let source = routers[i].send(tx.to);
        if self.roll() % 100 >= 20 {
            let at = step + 1 + self.roll() % 24;
            self.flight.push((at, 1 - i, source, tx));
        }
    }
}

fn simulate(mut routers: [Router; 2], seed: u64, works: bool) {
    let [a, b] = routers.each_ref().map(|r| [r.candidate]);
    let mut peers = [
        Punch::new(Side::A, KEY, &a, &b).unwrap(),
        Punch::new(Side::B, KEY, &b, &a).unwrap(),
    ];
    let mut link = Link {
        dice: seed,
        ..Link::default()
    };
    for step in 0..=DEADLINE.as_millis() as u64 / 10 {
        let now = Duration::from_millis(step * 10);
        for (i, p) in peers.iter_mut().enumerate() {
            for tx in p.tick(now) {
                link.post(&mut routers, step, i, tx);
            }
        }
        for (at, i, from, tx) in std::mem::take(&mut link.flight) {
            if at > step {
                link.flight.push((at, i, from, tx));
            } else if routers[i].accepts(tx.to, from) {
                let local = routers[i].candidate.local;
                if let Some(reply) = peers[i].receive(now, local, from, &tx.data) {
                    link.post(&mut routers, step, i, reply);
                }
            }
        }
    }
    let modes = routers.each_ref().map(|r| (r.mapping, r.filter));
    for (i, p) in peers.iter().enumerate() {
        assert_eq!(p.next_tick(), None);
        if !works {
            assert_eq!(p.outcome(), Outcome::Fallback, "{modes:?} {seed}");
            continue;
        }
        let Outcome::Direct(pair) = p.outcome() else {
            panic!("{modes:?} {seed} side {i}")
        };
        assert_eq!(pair.local, routers[i].candidate.local);
        let source = routers[i].send(pair.peer);
        assert!(routers[1 - i].accepts(pair.peer, source));
        assert_eq!(routers[1 - i].send(source), pair.peer);
    }
}

#[test]
fn router_matrix_with_loss_and_reordering() {
    let modes = [
        (Neither, Neither), // no NAT
        (Neither, Neither),
        (Neither, Address),
        (Neither, Endpoint),
        (Address, Address),
        (Endpoint, Address),
        (Endpoint, Endpoint),
    ];
    for (i, &left) in modes.iter().enumerate() {
        for (j, &right) in modes.iter().enumerate() {
            let works = i.min(j) <= 2 || i.max(j) <= 3;
            for seed in [17, 91, 317, 1201] {
                simulate(
                    [Router::new(1, left, i == 0), Router::new(2, right, j == 0)],
                    seed,
                    works,
                );
            }
        }
    }
}

#[test]
fn mapping_and_filtering_are_independent() {
    for map in [Neither, Address, Endpoint] {
        for filter in [Neither, Address, Endpoint] {
            let mut router = Router::new(1, (map, filter), false);
            let a = ([192, 0, 2, 2], 8000).into();
            let b = ([192, 0, 2, 2], 8001).into();
            let c = ([192, 0, 2, 3], 8000).into();
            let port = router.send(a);
            assert_eq!(router.accepts(port, b), filter != Endpoint);
            assert_eq!(router.accepts(port, c), filter == Neither);
            assert_eq!(router.send(b) == port, map != Endpoint);
            assert_eq!(router.send(c) == port, map == Neither);
        }
    }
}

/// Two hosts without routers. A has one socket, B one for each of the given round trips.
struct Race {
    rtts: &'static [u64],
    /// Percent of datagrams lost in each direction.
    loss: u64,
    /// Lose this one too: sender, time and datagram.
    drop: fn(usize, Duration, &[u8]) -> bool,
    /// Whether B dials once it has a path, as `velark-kit` does.
    dials: bool,
}

/// For each side the path it got, and when.
type Ends = [(Option<Pair>, Duration); 2];

const FAIR: Race = Race {
    rtts: &[20],
    loss: 0,
    drop: |_, _, _| false,
    dials: true,
};

impl Race {
    fn run(&self, seed: u64) -> Ends {
        let host = |id, port| Candidate {
            local: ([10, 0, 0, id], port).into(),
            public: None,
        };
        let a = [host(1, 4000)];
        let b: Vec<_> = (0..self.rtts.len())
            .map(|i| host(2, 4000 + i as u16))
            .collect();
        let mut peers = [
            Punch::new(Side::A, KEY, &a, &b).unwrap(),
            Punch::new(Side::B, KEY, &b, &a).unwrap(),
        ];
        let mut link = Link {
            dice: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            ..Link::default()
        };
        // Arrival in microseconds, receiver, source, destination and bytes.
        let mut flight: Vec<(u64, usize, SocketAddr, SocketAddr, Vec<u8>)> = vec![];
        let mut ends: Ends = [(None, DEADLINE); 2];
        let mut done = [false; 2];
        for step in 0..=DEADLINE.as_millis() as u64 {
            let now = Duration::from_millis(step);
            let mut out = vec![];
            for (i, p) in peers.iter_mut().enumerate() {
                if !done[i] && p.next_tick().is_some_and(|due| due <= now) {
                    out.extend(
                        p.tick(now)
                            .into_iter()
                            .map(|t| (i, t.local, t.to, t.data.to_vec())),
                    );
                }
            }
            for (at, i, from, to, data) in std::mem::take(&mut flight) {
                if at > step * 1000 {
                    flight.push((at, i, from, to, data));
                } else if !done[i]
                    && let Some(t) = peers[i].receive(now, to, from, &data)
                {
                    out.push((i, t.local, t.to, t.data.to_vec()));
                }
            }
            for (i, p) in peers.iter().enumerate() {
                if done[i] || p.outcome() == Outcome::Pending {
                    continue;
                }
                done[i] = true;
                if let Outcome::Direct(pair) = p.outcome() {
                    ends[i] = (Some(pair), now);
                } else {
                    ends[i] = (None, now);
                }
            }
            // The handshake that follows, sent again each second.
            if self.dials
                && done[1]
                && step % 1000 == ends[1].1.as_millis() as u64 % 1000
                && let Some(pair) = ends[1].0
            {
                out.push((1, pair.local, pair.peer, vec![0; 1200]));
            }
            for (i, from, to, data) in out {
                if link.roll() % 100 < self.loss || (self.drop)(i, now, &data) {
                    continue;
                }
                let theirs = if i == 0 { to } else { from };
                let one_way = self.rtts[usize::from(theirs.port() - 4000)] * 500;
                flight.push((step * 1000 + one_way, 1 - i, from, to, data));
            }
        }
        ends
    }
}

fn same_path(ends: Ends) -> bool {
    match (ends[0].0, ends[1].0) {
        (Some(a), Some(b)) => a.local == b.peer && a.peer == b.local,
        (a, b) => a == b,
    }
}

fn both(ends: Ends) -> Duration {
    ends[0].1.max(ends[1].1)
}

#[test]
fn both_end_early_with_the_same_path_despite_loss() {
    for rtts in [&[2], &[20], &[100]] {
        for loss in [0, 10, 30] {
            let race = Race { rtts, loss, ..FAIR };
            let mut times = vec![];
            for seed in 0..1000 {
                let ends = race.run(seed);
                assert!(same_path(ends), "{rtts:?} {loss} {seed} {ends:?}");
                times.push(both(ends));
            }
            times.sort();
            let (median, p99) = (times[500], times[990]);
            println!("rtt {rtts:?} loss {loss}: median {median:?}, p99 {p99:?}");
            let most = Duration::from_millis(rtts[0] * 6 + 50);
            if loss == 0 {
                assert!(times[999] <= most, "{rtts:?} {:?}", times[999]);
            } else if loss == 10 {
                assert!(median <= most, "{rtts:?} {median:?}");
                assert!(p99 < DEADLINE / 2, "{rtts:?} {p99:?}");
            }
        }
    }
}

#[test]
fn a_faster_path_still_wins_when_a_slower_one_is_confirmed_first() {
    // The first check on the fast path is lost.
    let race = Race {
        rtts: &[100, 4],
        drop: |_, now, data| now == ZERO && data[3] == 1,
        ..FAIR
    };
    let ends = race.run(1);
    assert!(same_path(ends), "{ends:?}");
    let pair = ends[0].0.unwrap();
    assert_eq!(pair.rtt, Duration::from_millis(4));
    assert_eq!(pair.peer.port(), 4001);
    assert!(both(ends) < DEADLINE / 4, "{ends:?}");
}

#[test]
fn a_lost_first_round_costs_little() {
    let race = Race {
        drop: |_, now, _| now == ZERO,
        ..FAIR
    };
    let ends = race.run(1);
    assert!(same_path(ends) && ends[0].0.is_some(), "{ends:?}");
    assert!(both(ends) < Duration::from_millis(150), "{ends:?}");
}

#[test]
fn a_faster_path_still_wins_on_a_short_link() {
    // The wait is at its least here, and the first check on the faster path is lost.
    let race = Race {
        rtts: &[4, 2],
        drop: |_, now, data| now == ZERO && data[3] == 1,
        ..FAIR
    };
    let ends = race.run(1);
    assert!(same_path(ends), "{ends:?}");
    assert_eq!(ends[0].0.unwrap().peer.port(), 4001, "{ends:?}");
}

#[test]
fn a_lost_last_message_leaves_nobody_behind() {
    // The answer to the pick is the last message of all. Its type is 0x56.
    let once: fn(usize, Duration, &[u8]) -> bool =
        |_, now, data| data[0] == 0x56 && now < Duration::from_millis(100);
    let always: fn(usize, Duration, &[u8]) -> bool = |_, _, data| data[0] == 0x56;
    for (drop, dials, latest) in [
        // A repeats, and B is still there to answer.
        (once, false, Duration::from_millis(200)),
        // No answer arrives, but the handshake of B does.
        (always, true, Duration::from_millis(200)),
        // Nothing arrives at all: A keeps what it picked until the deadline.
        (always, false, DEADLINE),
    ] {
        let ends = Race {
            drop,
            dials,
            ..FAIR
        }
        .run(1);
        assert!(same_path(ends) && ends[0].0.is_some(), "{ends:?}");
        assert!(both(ends) <= latest, "{dials} {ends:?}");
    }
}

#[test]
fn a_peer_that_does_not_know_picks_is_as_before() {
    // To an older peer, types 0x55 and 0x56 do not exist.
    let ends = Race {
        drop: |_, _, data| matches!(data[0], 0x55 | 0x56),
        ..FAIR
    }
    .run(1);
    assert!(same_path(ends) && ends[0].0.is_some(), "{ends:?}");
    assert_eq!(ends[1].1, DEADLINE);
}
