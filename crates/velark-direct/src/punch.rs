//! Both sides send checks and answer them independently. Side A then picks the path, and
//! tells B on that path until B answers. An older peer ignores this, and both sides run
//! to the deadline as before.
use crate::usable;
use std::{net::SocketAddr, time::Duration};
use velark_sys::Hmac;

const SOCKETS: usize = 2;
// Local, public and at most one new port per advertised public IP.
const PATHS: usize = SOCKETS * SOCKETS * 3;
/// An older peer takes no more: it knows round numbers up to 11 and answers 12 checks a path.
const ROUNDS: usize = 12;
/// When each round of checks goes out, in milliseconds. The early ones are close, so that a
/// lost first check costs little. The late ones reach a peer that started late.
const SCHEDULE: [u64; ROUNDS] = [
    0, 20, 100, 300, 600, 900, 1200, 1400, 1600, 1800, 2000, 2200,
];
/// The longest pause between two picks.
const SLOWEST: Duration = Duration::from_millis(200);
const CHECK: u8 = 0x53;
const REPLY: u8 = 0x54;
/// A to B: use the path that this arrives on.
const PICK: u8 = 0x55;
/// B to A: we will.
const PICKED: u8 = 0x56;
/// A waits this many round trips of the first confirmed path for a faster one.
const PATIENCE: u32 = 3;
const LEAST_PATIENCE: Duration = Duration::from_millis(10);
const LEAST_REPEAT: Duration = Duration::from_millis(5);
/// Picks sent at a steady pace, two round trips or more, before A slows down.
const STEADY: u32 = 8;
/// Answers to picks, however often one is repeated.
const ANSWERS: u32 = 32;

/// Time from the start of an attempt until its result is final at the latest.
pub const DEADLINE: Duration = Duration::from_millis(2400);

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
    /// Carry on with `tick` and `receive`.
    Pending,
    /// The path that A picked. Without word from A, the lowest round trip that this side
    /// measured, breaking ties by local then peer address.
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
    /// Which numbers the peer has used for this path in its checks, one bit each.
    theirs: u16,
}

impl Path {
    fn new(local: SocketAddr, peer: SocketAddr, learned: bool) -> Self {
        Self {
            local,
            peer,
            learned,
            replies: 0,
            sent: [None; ROUNDS],
            theirs: 0,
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

/// How the two come to the same path before the deadline.
enum End {
    /// Nothing is settled. A picks at `settle`, once a path is confirmed.
    Open { settle: Option<Duration> },
    /// A has picked and repeats it until B answers. The pick does not change any more.
    Picking {
        pair: Pair,
        path: usize,
        word: [u8; 2],
        due: Duration,
        sent: u32,
        answered: bool,
    },
    /// B has heard the pick. It stays a while to answer repeats.
    Picked {
        pair: Pair,
        until: Duration,
        answers: u32,
    },
}

/// A repeats the pick this often: several copies are under way before an answer can be
/// back, so losing one or two costs next to nothing.
fn repeat(rtt: Duration) -> Duration {
    (rtt / 4).max(LEAST_REPEAT)
}

/// B stays this long after the first pick it hears, to answer the copies behind it.
fn linger(rtt: Duration) -> Duration {
    repeat(rtt) * 4
}

/// The number that A gave the path, and its round trip in whole milliseconds, rounded up.
fn word(slot: usize, rtt: Duration) -> [u8; 2] {
    let millis = rtt.as_micros().div_ceil(1000).min(0x0fff) as u16;
    ((slot as u16) << 12 | millis).to_be_bytes()
}

fn read_word(word: [u8; 2]) -> (u16, Duration) {
    let word = u16::from_be_bytes(word);
    (word >> 12, Duration::from_millis(u64::from(word & 0x0fff)))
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
    end: End,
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
            end: End::Open { settle: None },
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

    /// Next elapsed time to call tick, at the deadline at the latest. `None` once the
    /// outcome is final. A call to `receive` can bring it closer.
    pub fn next_tick(&self) -> Option<Duration> {
        if self.finished() {
            return None;
        }
        Some(match self.end {
            End::Open { settle } => settle.map_or(self.due, |at| at.min(self.due)),
            End::Picking { due, .. } => due.min(self.due),
            End::Picked { until, .. } => until.min(DEADLINE),
        })
    }

    fn finished(&self) -> bool {
        self.now >= DEADLINE
            || match self.end {
                End::Open { .. } => false,
                End::Picking { answered, .. } => answered,
                End::Picked { until, .. } => self.now >= until,
            }
    }

    /// Send what is due. Never catch up with a burst after a pause.
    pub fn tick(&mut self, now: Duration) -> Vec<Transmit> {
        self.now = self.now.max(now);
        // Once B knows the path, its own checks are of no use.
        if self.finished() || matches!(self.end, End::Picked { .. }) {
            return vec![];
        }
        let mut out = self.check();
        out.extend(self.pick());
        out
    }

    /// One round of checks on all paths, when it is time for one.
    fn check(&mut self) -> Vec<Transmit> {
        if self.round >= ROUNDS || self.now < self.due {
            return vec![];
        }
        let mut out = Vec::with_capacity(self.paths.len() + 1);
        for (slot, path) in self.paths.iter_mut().enumerate() {
            path.sent[self.round] = Some(self.now);
            out.push(path.packet(&self.key, [CHECK, self.side, self.round as u8, slot as u8]));
        }
        self.round += 1;
        // Counted from now, so that a late tick does not bring the next round closer.
        let next = SCHEDULE.get(self.round).map_or(DEADLINE, |&at| {
            self.now + Duration::from_millis(at - SCHEDULE[self.round - 1])
        });
        self.due = next.min(DEADLINE);
        out
    }

    /// A settles on the best path when it has waited enough, and then repeats the pick.
    fn pick(&mut self) -> Option<Transmit> {
        if let End::Open { settle: Some(at) } = self.end
            && self.now >= at
        {
            let pair = self.best?;
            let same = |p: &Path| p.local == pair.local && p.peer == pair.peer;
            let path = self.paths.iter().position(same)?;
            self.end = End::Picking {
                pair,
                path,
                word: word(path, pair.rtt),
                due: self.now,
                sent: 0,
                answered: false,
            };
        }
        let End::Picking {
            pair,
            path,
            word,
            due,
            sent,
            ..
        } = &mut self.end
        else {
            return None;
        };
        if self.now < *due {
            return None;
        }
        // Slower later, for a peer that is older and will never answer.
        let first = repeat(pair.rtt);
        let slower = first * (1 << sent.saturating_sub(STEADY).min(8));
        *due = self.now + slower.min(SLOWEST.max(first));
        *sent += 1;
        Some(self.paths[*path].packet(&self.key, [PICK, self.side, word[0], word[1]]))
    }

    /// Handle one datagram. Only a fresh, authenticated check or pick can earn a reply.
    /// Give it everything that arrives, also what is not from a `Punch`.
    pub fn receive(
        &mut self,
        now: Duration,
        local: SocketAddr,
        from: SocketAddr,
        data: &[u8],
    ) -> Option<Transmit> {
        self.now = self.now.max(now);
        if self.now >= DEADLINE {
            return None;
        }
        if data.len() != 36 {
            self.moved_on(local, from);
            return None;
        }
        if data[1] != (self.side ^ 1) || !self.key.verify(&[&data[..4]], &data[4..]) {
            return None;
        }
        let tail = [data[2], data[3]];
        let (round, slot) = (usize::from(data[2]), usize::from(data[3]));
        let numbered = round < ROUNDS && slot < PATHS;
        match data[0] {
            CHECK if numbered && !self.seen[round][slot] => {
                let i = self.path_for_check(local, from)?;
                self.seen[round][slot] = true;
                let path = &mut self.paths[i];
                path.theirs |= 1 << slot;
                if path.replies >= ROUNDS {
                    return None;
                }
                path.replies += 1;
                Some(path.packet(&self.key, [REPLY, self.side, data[2], data[3]]))
            }
            REPLY if numbered => {
                self.confirm(local, from, round, slot);
                None
            }
            PICK if self.side == Side::B as u8 => self.picked(local, from, tail),
            PICKED if self.side == Side::A as u8 => {
                self.answered(local, from, tail);
                None
            }
            _ => None,
        }
    }

    /// A reply to one of our checks: the path works both ways.
    fn confirm(&mut self, local: SocketAddr, from: SocketAddr, round: usize, slot: usize) {
        // Slots never move. A reply from a different port proves nothing.
        let Some(path) = self.paths.get_mut(slot) else {
            return;
        };
        if path.local != local || path.peer != from {
            return;
        }
        let Some(rtt) = path.sent[round]
            .take()
            .and_then(|at| self.now.checked_sub(at))
        else {
            return;
        };
        let pair = Pair {
            rtt,
            local,
            peer: from,
        };
        if self.best.is_none_or(|best| pair < best) {
            self.best = Some(pair);
        }
        if self.side == Side::A as u8
            && let End::Open { settle: None } = self.end
        {
            // Not before the second round either: it finds the paths whose first check
            // was lost.
            let from = self.now.max(Duration::from_millis(SCHEDULE[1]));
            let wait = (rtt * PATIENCE).max(LEAST_PATIENCE);
            self.end = End::Open {
                settle: Some(from + wait),
            };
        }
    }

    /// B takes the path that the pick came on, if A has checked it under that number. A
    /// copy sent from somewhere else does not fit.
    fn picked(&mut self, local: SocketAddr, from: SocketAddr, word: [u8; 2]) -> Option<Transmit> {
        let (slot, rtt) = read_word(word);
        let path = self
            .paths
            .iter()
            .find(|p| p.local == local && p.peer == from)?;
        if usize::from(slot) >= PATHS || path.theirs & (1 << slot) == 0 {
            return None;
        }
        let answer = path.packet(&self.key, [PICKED, self.side, word[0], word[1]]);
        match &mut self.end {
            End::Open { .. } => {
                let pair = Pair {
                    rtt,
                    local,
                    peer: from,
                };
                self.end = End::Picked {
                    pair,
                    until: self.now + linger(rtt),
                    answers: 1,
                };
            }
            End::Picked { pair, answers, .. }
                if pair.local == local && pair.peer == from && *answers < ANSWERS =>
            {
                *answers += 1;
            }
            _ => return None,
        }
        Some(answer)
    }

    fn answered(&mut self, local: SocketAddr, from: SocketAddr, tail: [u8; 2]) {
        if let End::Picking {
            pair,
            word,
            answered,
            ..
        } = &mut self.end
            && pair.local == local
            && pair.peer == from
            && *word == tail
        {
            *answered = true;
        }
    }

    /// Other traffic on the picked path: the answer was lost, and B already speaks the
    /// protocol that comes next. This ends only the wait, it cannot change the pick.
    fn moved_on(&mut self, local: SocketAddr, from: SocketAddr) {
        if let End::Picking { pair, answered, .. } = &mut self.end
            && pair.local == local
            && pair.peer == from
        {
            *answered = true;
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

    /// Final once both have the same path, or after tick or receive reaches the deadline,
    /// even on a silent link.
    pub fn outcome(&self) -> Outcome {
        if !self.finished() {
            return Outcome::Pending;
        }
        let pair = match self.end {
            End::Open { .. } => self.best,
            End::Picking { pair, .. } | End::Picked { pair, .. } => Some(pair),
        };
        pair.map_or(Outcome::Fallback, Outcome::Direct)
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
        let second = Duration::from_millis(SCHEDULE[1]);
        a.receive(second, x.local, y.public.unwrap(), &answer.data);
        let next = a.tick(second);
        let fast = b.receive(second, y.local, x.local, &next[0].data).unwrap();
        let rtt = Duration::from_millis(5);
        a.receive(second + rtt, x.local, y.local, &fast.data);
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
    fn only_a_genuine_pick_on_its_own_path_counts() {
        let two = |id: u8, port| Candidate {
            local: ([10, 0, 0, id], port).into(),
            public: None,
        };
        let (mine, theirs) = ([two(1, 4000)], [two(2, 4000), two(2, 4001)]);
        let mut a = Punch::new(Side::A, KEY, &mine, &theirs).unwrap();
        let mut b = Punch::new(Side::B, KEY, &theirs, &mine).unwrap();
        let (x, y, z) = (mine[0].local, theirs[0].local, theirs[1].local);
        let checks = a.tick(ZERO);
        let reply = b.receive(ZERO, y, x, &checks[0].data).unwrap();
        b.receive(ZERO, z, x, &checks[1].data).unwrap();
        a.receive(ZERO, x, y, &reply.data);
        let second = Duration::from_millis(SCHEDULE[1]);
        assert_eq!(a.next_tick(), Some(second));
        a.tick(second);
        let now = second + LEAST_PATIENCE;
        assert_eq!(a.next_tick(), Some(now));
        let pick = a.tick(now).pop().unwrap();
        for i in 0..pick.data.len() {
            let mut bad = pick.data;
            bad[i] ^= 1;
            assert!(b.receive(now, y, x, &bad).is_none());
        }
        let other = Punch::new(Side::A, [8; 32], &mine, &theirs).unwrap();
        let forged = other.paths[0].packet(&other.key, [PICK, 0, 0, 1]);
        assert!(b.receive(now, y, x, &forged.data).is_none());
        // The same pick from another path, from nowhere, and back to its sender.
        assert!(b.receive(now, z, x, &pick.data).is_none());
        assert!(b.receive(now, y, z, &pick.data).is_none());
        assert!(a.receive(now, x, y, &pick.data).is_none());
        let answer = b.receive(now, y, x, &pick.data).unwrap();
        a.receive(now, x, z, &answer.data);
        assert_eq!(a.outcome(), Outcome::Pending);
        a.receive(now, x, y, &answer.data);
        let pair = |local, peer, rtt| Outcome::Direct(Pair { rtt, local, peer });
        assert_eq!(a.outcome(), pair(x, y, ZERO));
        assert_eq!(a.next_tick(), None);
        // Repeats are answered for a while, but not endlessly.
        let answers = (0..99).filter(|_| b.receive(now, y, x, &pick.data).is_some());
        assert_eq!(answers.count() as u32, ANSWERS - 1);
        assert_eq!(b.outcome(), Outcome::Pending);
        assert!(b.tick(now + linger(ZERO)).is_empty());
        assert_eq!(b.outcome(), pair(y, x, ZERO));
    }

    #[test]
    fn an_older_peer_can_take_every_round_until_the_end() {
        let mut p = attempt();
        let mut times = vec![];
        while let Some(now) = p.next_tick() {
            for check in p.tick(now) {
                // It knows the numbers below 12, each of them once.
                assert_eq!(usize::from(check.data[2]), times.len() / 2);
                times.push(now);
            }
        }
        // Two paths, twelve rounds.
        assert_eq!(times.len(), 2 * 12);
        // A peer that starts late still meets checks all the way.
        let pauses = times.windows(2).map(|t| t[1] - t[0]);
        assert!(pauses.max().unwrap() <= Duration::from_millis(300));
        assert!(times[times.len() - 1] >= Duration::from_millis(2200));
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
        for at in SCHEDULE {
            let now = Duration::from_millis(at);
            assert_eq!(p.next_tick(), Some(now));
            assert_eq!(p.tick(now).len(), PATHS);
            assert!(p.tick(now).is_empty());
        }
        assert!(p.tick(DEADLINE).is_empty());
        assert_eq!(p.outcome(), Outcome::Fallback);
    }
}
