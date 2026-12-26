//! Both sides send checks and answer them independently.
use crate::usable;
use std::{net::SocketAddr, time::Duration};
use velark_sys::Hmac;

const SOCKETS: usize = 2;
// Local, public and at most one new port per advertised public IP.
const PATHS: usize = SOCKETS * SOCKETS * 3;
const ROUNDS: usize = 12;
const GAP: Duration = Duration::from_millis(200);
const CHECK: u8 = 0x53;
const REPLY: u8 = 0x54;

/// Time from the start of an attempt until its result is final.
pub const DEADLINE: Duration = Duration::from_millis(GAP.as_millis() as u64 * ROUNDS as u64);

/// One socket and the address the server saw it use.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    /// Concrete local address, including the port.
    pub local: SocketAddr,
    /// Leave absent if discovery failed.
    pub public: Option<SocketAddr>,
}

impl Candidate {
    fn addresses(self) -> impl Iterator<Item = SocketAddr> {
        std::iter::once(self.local).chain(self.public)
    }

    fn valid(self, inside: bool) -> bool {
        self.addresses()
            .all(|a| fits(a, inside) && a.is_ipv4() == self.local.is_ipv4())
    }
}

/// Loopback is only for a socket that reaches nothing else. A peer could aim checks at the
/// services of this device otherwise.
fn fits(addr: SocketAddr, inside: bool) -> bool {
    match addr.ip().is_loopback() {
        true => inside && addr.port() != 0,
        false => usable(addr),
    }
}

/// Agree on opposite sides over the signalling channel. Both start at once.
#[derive(Clone, Copy)]
pub enum Side {
    /// First participant.
    A,
    /// Second participant.
    B,
}

/// One UDP datagram for the application to send.
#[derive(Debug)]
pub struct Transmit {
    /// Bound local socket to use, even when behind a router.
    pub local: SocketAddr,
    /// Destination on the wire.
    pub to: SocketAddr,
    /// Send all bytes in one packet.
    pub data: [u8; 36],
}

/// A path that completed an authenticated round trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pair {
    /// Shortest round trip observed on this path.
    pub rtt: Duration,
    /// Keep using this bound socket.
    pub local: SocketAddr,
    /// Reachable address, possibly with a newly observed port.
    pub peer: SocketAddr,
}

/// Result of one attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Continue answering checks until the deadline.
    Pending,
    /// Lowest round trip, breaking ties by local then peer address.
    Direct(Pair),
    /// Use the server.
    Fallback,
}

struct Path {
    local: SocketAddr,
    peer: SocketAddr,
    learned: bool,
    replies: usize,
    sent: [Option<Duration>; ROUNDS],
}

impl Path {
    fn new(local: SocketAddr, peer: SocketAddr, learned: bool) -> Self {
        Self {
            local,
            peer,
            learned,
            replies: 0,
            sent: [None; ROUNDS],
        }
    }

    fn packet(&self, key: &Hmac, header: [u8; 4]) -> Transmit {
        let mut data = [0; 36];
        data[..4].copy_from_slice(&header);
        data[4..].copy_from_slice(&key.sign(&[&header])[..]);
        Transmit {
            local: self.local,
            to: self.peer,
            data,
        }
    }
}

/// One attempt. All times are elapsed since the local start of this attempt.
pub struct Punch {
    key: Hmac,
    side: u8,
    /// All of our sockets are bound to loopback.
    inside: bool,
    own: Vec<Candidate>,
    peer: Vec<Candidate>,
    paths: Vec<Path>,
    seen: [[bool; PATHS]; ROUNDS],
    round: usize,
    now: Duration,
    due: Duration,
    best: Option<Pair>,
}

impl Punch {
    /// Supply a fresh random shared secret for each attempt. Accept one or two
    /// candidates per side. Reject invalid lists before building any paths.
    pub fn new(
        side: Side,
        secret: [u8; 32],
        own: &[Candidate],
        peer: &[Candidate],
    ) -> Option<Self> {
        let inside = own.iter().all(|c| c.local.ip().is_loopback());
        for list in [own, peer] {
            if !(1..=SOCKETS).contains(&list.len()) || !list.iter().all(|c| c.valid(inside)) {
                return None;
            }
        }
        let mut punch = Self {
            key: Hmac::new(&secret),
            side: side as u8,
            inside,
            own: own.to_vec(),
            peer: peer.to_vec(),
            paths: vec![],
            seen: [[false; PATHS]; ROUNDS],
            round: 0,
            now: Duration::ZERO,
            due: Duration::ZERO,
            best: None,
        };
        for c in own {
            for to in peer.iter().flat_map(|p| p.addresses()) {
                if c.local.is_ipv4() == to.is_ipv4()
                    && !punch.is_ours(to)
                    && !punch
                        .paths
                        .iter()
                        .any(|p| p.local == c.local && p.peer == to)
                {
                    punch.paths.push(Path::new(c.local, to, false));
                }
            }
        }
        Some(punch)
    }

    fn is_ours(&self, addr: SocketAddr) -> bool {
        self.own.iter().any(|c| c.addresses().any(|a| a == addr))
    }

    /// Next elapsed time to call tick, including the final deadline.
    pub fn next_tick(&self) -> Option<Duration> {
        (self.now < DEADLINE).then_some(self.due)
    }

    /// Send one round when due. Never catch up with a burst after a pause.
    pub fn tick(&mut self, now: Duration) -> Vec<Transmit> {
        self.now = self.now.max(now);
        if self.now >= DEADLINE || self.now < self.due {
            return vec![];
        }
        let mut out = Vec::with_capacity(self.paths.len());
        for (slot, path) in self.paths.iter_mut().enumerate() {
            path.sent[self.round] = Some(self.now);
            out.push(path.packet(&self.key, [CHECK, self.side, self.round as u8, slot as u8]));
        }
        self.round += 1;
        self.due = (self.now + GAP).min(DEADLINE);
        out
    }

    /// Handle one datagram. Only a fresh, authenticated check can earn a reply.
    pub fn receive(
        &mut self,
        now: Duration,
        local: SocketAddr,
        from: SocketAddr,
        data: &[u8],
    ) -> Option<Transmit> {
        self.now = self.now.max(now);
        if self.now >= DEADLINE || data.len() != 36 || data[1] != (self.side ^ 1) {
            return None;
        }
        if !self.key.verify(&[&data[..4]], &data[4..]) {
            return None;
        }
        let (round, slot) = (usize::from(data[2]), usize::from(data[3]));
        if round >= ROUNDS || slot >= PATHS {
            return None;
        }
        match data[0] {
            CHECK if !self.seen[round][slot] => {
                let i = self.path_for_check(local, from)?;
                self.seen[round][slot] = true;
                let path = &mut self.paths[i];
                if path.replies >= ROUNDS {
                    return None;
                }
                path.replies += 1;
                Some(path.packet(&self.key, [REPLY, self.side, data[2], data[3]]))
            }
            REPLY => {
                // Slots never move. A reply from a different port proves nothing.
                let path = self.paths.get_mut(slot)?;
                if path.local != local || path.peer != from {
                    return None;
                }
                let rtt = self.now.checked_sub(path.sent[round].take()?)?;
                let pair = Pair {
                    rtt,
                    local,
                    peer: from,
                };
                if self.best.is_none_or(|best| pair < best) {
                    self.best = Some(pair);
                }
                None
            }
            _ => None,
        }
    }

    fn path_for_check(&mut self, local: SocketAddr, from: SocketAddr) -> Option<usize> {
        if let Some(i) = self
            .paths
            .iter()
            .position(|p| p.local == local && p.peer == from)
        {
            return Some(i);
        }
        // A router may use a different port for this peer than for the mirror.
        let same_ip = |a: SocketAddr| a.ip() == from.ip();
        if !fits(from, self.inside)
            || self.is_ours(from)
            || local.is_ipv4() != from.is_ipv4()
            || !self.own.iter().any(|c| c.local == local)
            || !self.peer.iter().any(|c| c.public.is_some_and(same_ip))
            || self
                .paths
                .iter()
                .any(|p| p.learned && p.local == local && same_ip(p.peer))
            || self.paths.len() >= PATHS
        {
            return None;
        }
        let slot = self.paths.len();
        self.paths.push(Path::new(local, from, true));
        Some(slot)
    }

    /// Final after tick or receive reaches the deadline, even on a silent link.
    pub fn outcome(&self) -> Outcome {
        if self.now < DEADLINE {
            Outcome::Pending
        } else {
            self.best.map_or(Outcome::Fallback, Outcome::Direct)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [11; 32];
    const ZERO: Duration = Duration::ZERO;

    fn candidate(id: u8) -> Candidate {
        Candidate {
            local: ([10, 0, 0, id], 4000).into(),
            public: Some(([192, 0, 2, id], 5000).into()),
        }
    }

    fn attempt() -> Punch {
        Punch::new(Side::A, KEY, &[candidate(1)], &[candidate(2)]).unwrap()
    }

    #[test]
    fn fastest_confirmed_path_wins_even_if_it_answers_later() {
        let mut a = attempt();
        let mut b = Punch::new(Side::B, KEY, &[candidate(2)], &[candidate(1)]).unwrap();
        let (x, y) = (candidate(1), candidate(2));
        let first = a.tick(ZERO);
        let answer = b
            .receive(ZERO, y.local, x.public.unwrap(), &first[1].data)
            .unwrap();
        a.receive(GAP, x.local, y.public.unwrap(), &answer.data);
        let next = a.tick(GAP);
        let fast = b.receive(GAP, y.local, x.local, &next[0].data).unwrap();
        let rtt = Duration::from_millis(5);
        a.receive(GAP + rtt, x.local, y.local, &fast.data);
        assert_eq!(a.outcome(), Outcome::Pending);
        assert!(a.tick(DEADLINE).is_empty());
        assert_eq!(
            a.outcome(),
            Outcome::Direct(Pair {
                local: x.local,
                peer: y.local,
                rtt
            })
        );
    }

    #[test]
    fn a_check_or_a_replayed_or_misdirected_answer_cannot_win() {
        let mut a = attempt();
        let mut b = Punch::new(Side::B, KEY, &[candidate(2)], &[candidate(1)]).unwrap();
        let (x, y) = (candidate(1).local, candidate(2).local);
        let check = &a.tick(ZERO)[0].data;
        assert!(a.receive(ZERO, x, y, check).is_none());
        for i in 0..check.len() {
            let mut bad = *check;
            bad[i] ^= 1;
            assert!(b.receive(ZERO, y, x, &bad).is_none());
            assert!(b.receive(ZERO, y, x, &check[..i]).is_none());
        }
        let reply = b.receive(ZERO, y, x, check).unwrap();
        assert!(b.receive(ZERO, y, x, check).is_none());
        let mut fresh = Punch::new(Side::A, [8; 32], &[candidate(1)], &[candidate(2)]).unwrap();
        fresh.tick(ZERO);
        fresh.receive(ZERO, x, y, &reply.data);
        a.receive(ZERO, x, candidate(2).public.unwrap(), &reply.data);
        a.receive(ZERO, y, y, &reply.data);
        let mut damaged = reply.data;
        damaged[4] ^= 1;
        a.receive(ZERO, x, y, &damaged);
        a.receive(DEADLINE, x, y, &reply.data);
        for mut p in [a, b, fresh] {
            assert!(p.tick(Duration::MAX).is_empty());
            assert!(p.tick(ZERO).is_empty());
            assert_eq!(p.outcome(), Outcome::Fallback);
        }
    }

    #[test]
    fn refuse_invalid_candidates_and_bound_traffic_even_with_a_dishonest_peer() {
        let own = [candidate(1), candidate(2)];
        let peer = [candidate(3), candidate(4)];
        for bad in [
            "0.0.0.0:1",
            "192.0.2.3:0",
            "127.0.0.1:1",
            "169.254.1.1:1",
            "224.0.0.1:1",
            "255.255.255.255:1",
            "10.0.0.255:1",
            "[::]:1",
            "[::1]:1",
            "[ff02::1]:1",
            "[::ffff:127.0.0.1]:1",
            "[fe80::1]:1",
        ] {
            let invalid = Candidate {
                local: bad.parse().unwrap(),
                public: None,
            };
            assert!(
                Punch::new(Side::A, KEY, &own, &[invalid]).is_none(),
                "{bad}"
            );
        }
        assert!(Punch::new(Side::A, KEY, &own, &[peer[0]; 3]).is_none());
        assert!(Punch::new(Side::A, KEY, &own, &[]).is_none());
        let mut p = Punch::new(Side::A, KEY, &own, &peer).unwrap();
        let mut replies = 0;
        for i in 0..256 {
            let local = own[i % 2].local;
            let mut from = peer[(i / 2) % 2].public.unwrap();
            from.set_port(6000 + (i % 8) as u16);
            let data = p.paths[0]
                .packet(&p.key, [CHECK, 1, (i / PATHS) as u8, (i % PATHS) as u8])
                .data;
            replies += usize::from(p.receive(ZERO, local, from, &data).is_some());
        }
        assert_eq!(p.paths.len(), PATHS);
        assert_eq!(replies, 4 * ROUNDS);
        for i in 0..ROUNDS {
            let now = GAP * i as u32;
            assert_eq!(p.next_tick(), Some(now));
            assert_eq!(p.tick(now).len(), PATHS);
            assert!(p.tick(now).is_empty());
        }
        assert!(p.tick(DEADLINE).is_empty());
        assert_eq!(p.outcome(), Outcome::Fallback);
    }
}
